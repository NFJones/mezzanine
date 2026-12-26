//! Runtime Agent implementation.
//!
//! This module owns the runtime agent boundary for Mezzanine. It keeps related
//! state transitions and helper routines localized so neighboring modules
//! interact through typed APIs instead of duplicating subsystem details.

use super::agent_state::{
    RuntimeAgentLoopCompletion, RuntimeAgentLoopSettlement, RuntimeAgentProviderClaim,
    RuntimeNativeShellDispatch,
};
use super::commands::RuntimeModelCatalog;
use super::config::SubagentNameMode;
#[cfg(test)]
use super::execute_mcp_action_through_runtime;
#[cfg(test)]
use super::runtime_execute_auto_sizing_with_provider;
use super::service_state::{
    RuntimeAgentCommandLifecycle, RuntimeAgentCommandLifecyclePhase, RuntimeAgentPatchRecord,
    RuntimeApplyPatchBatchState, RuntimePendingApplyPatchPhase, RuntimePersistentSubagent,
};
use super::{
    ActionResult, ActionStatus, ActiveTurnSleepInhibition, AgentAction, AgentActionPayload,
    AgentId, AgentScheduler, AgentShellSession, AgentShellVisibility, AgentTurnExecution,
    AgentTurnRecord, AgentTurnState, AuditActor, AuditRecord, BTreeMap, BTreeSet,
    BlockedAgentApprovalRef, BlockedApprovalRequest, ContextBlock, ContextSourceKind,
    DEFAULT_COMMAND_SHELL_CLASSIFICATION, DEFAULT_MAX_ROOT_SUBAGENTS, DEFAULT_MAX_SUBAGENT_DEPTH,
    DEFAULT_MAX_SUBAGENT_PANES_PER_WINDOW, DEFAULT_MAX_SUBAGENTS_PER_SUBAGENT,
    DEFAULT_SUBAGENT_WAIT_POLICY, Envelope, EventKind, HookEvent, JoinedSubagentDependency,
    McpToolCallRequest, MezError, ModelProfile, ModelResponse, PaneId, PaneReadinessState, PathBuf,
    PathScopes, PendingFocusedShellHookContinuation, PermissionPolicy, ReadinessOverrideRevocation,
    Recipient, ReqwestProviderHttpTransport, Result, RuleDecision, RunningShellTransactionKind,
    RunningShellTransactionRef, RuntimeAgentCompactionTask, RuntimeAgentCopyOutput,
    RuntimeAgentLoopContinuation, RuntimeAgentLoopState, RuntimeAgentLoopTurn,
    RuntimeAgentLoopTurnKind, RuntimeAgentModifiedFileSummary, RuntimeAgentPreShellHookCompletion,
    RuntimeAgentProviderDispatch, RuntimeAgentProviderDispatchProvider, RuntimeAgentProviderTask,
    RuntimeAgentRememberTask, RuntimeAgentSessionTitleClaim, RuntimeAgentSessionTitleTask,
    RuntimeApprovedExternalActionDispatch, RuntimeApprovedExternalActionOutcome,
    RuntimeApprovedMcpActionDispatch, RuntimeAutoSizingConfig, RuntimeAutoSizingDispatch,
    RuntimeAutoSizingTargetProfile, RuntimeHookPipelineBlock, RuntimeHookPipelineDecision,
    RuntimeMcpActionExecutor, RuntimeProviderConfig, RuntimeSandboxFailureAssessment,
    RuntimeSandboxFallbackAudit, RuntimeSessionService, RuntimeShellTransactionActionFailure,
    RuntimeSideEffect, RuntimeSubagentLineage, ScheduledWork, SenderIdentity, ShellTransaction,
    ShellTransactionOutputTransport, SubagentScopeDeclaration, SubagentSpawnRequest,
    SubagentWaitPolicy, TaskResultPayload, TaskState, TaskStatusPayload, TranscriptEntry,
    TranscriptRole, assemble_model_request, current_unix_millis, current_unix_seconds,
    decode_shell_output_transport_with_diagnostics, discover_project_root, exact_command_sha256,
    execute_mcp_action_through_runtime_async, json_escape, local_action_plan, network_action_plan,
    next_transcript_sequence, runtime_agent_turn_duration_display,
    runtime_agent_turn_start_hook_payload, runtime_agent_turn_state_from_action_results,
    runtime_agent_turn_state_name, runtime_apply_persisted_config_mutation_batch,
    runtime_blocked_approval_request, runtime_cooperation_mode, runtime_cooperation_mode_name,
    runtime_execution_ready_for_provider_continuation, runtime_hook_event_name,
    runtime_marker_for_action, runtime_mcp_error_code, runtime_message_recipient,
    runtime_message_scope, runtime_mezzanine_error_code, runtime_pane_by_id,
    runtime_pane_readiness_state_name, runtime_permission_preset_name,
    runtime_permission_request_hook_payload, runtime_post_mcp_hook_payload,
    runtime_pre_mcp_hook_payload, runtime_pre_shell_hook_payload, runtime_set_theme_command,
    runtime_subagent_placement_mode, runtime_subagent_spawn_request,
    transcript_entries_for_execution, validate_mmp_payload_metadata,
};
use crate::config::{
    ConfigFormat, ConfigLayer, ConfigMutation, ConfigMutationOperation, ConfigMutationValue,
    ConfigPaths, ConfigScope,
};
#[cfg(test)]
use crate::host::power_inhibition::{
    PowerInhibitionBackendKind, PowerInhibitionController, PowerInhibitionState,
    power_inhibition_service,
};
use crate::host::power_inhibition::{
    PowerInhibitionHandle, PowerInhibitionMode, PowerInhibitionSnapshot,
};
use crate::integrations::agent::provider::{
    deepseek_chat_completions_provider_from_auth_store_with_provider_options,
    openai_compatible_provider_from_auth_store_with_provider_options_and_brand,
    openai_responses_provider_from_auth_store_with_provider_options,
};
use crate::runtime::config::ShellMode;
#[cfg(test)]
use mez_agent::CooperationMode;
use mez_agent::resolve_provider_api;
use mez_agent::routed_workflow::RoutedWorkflowState;
use mez_agent::semantic_patch_planning::{
    ApplyPatchPathBoundary, ApplyPatchTransactionPhase, apply_patch_error_plan,
    apply_patch_read_plan_for_paths_with_boundary, apply_patch_touched_paths,
    apply_patch_transaction_phase, apply_patch_write_plan_from_read_outputs_with_boundary,
};
use mez_agent::{
    ActiveWriteScope, AgentContext, AgentNetworkActionHistory, AgentShellDispatchHistory,
    AgentShellStore, AgentTurnLedger, AutoSizingRoutingPolicy, AutoSizingRoutingSelection,
    DEFAULT_PROVIDER_TIMEOUT_MS, EnvironmentSignature, MaapBatch, MacroManagedSubagent,
    MacroRunState, ModelInteractionKind, ModelTokenUsage, ModelTokenUsageKey, PreparedModelContext,
    ProviderApiCompatibility, ProviderQuotaUsage, SayStatus, ToolDiscoveryCache, ToolInventory,
    assistant_context_content_for_execution, invoked_mcp_tools_for_context_with_configured,
};
use mez_mux::command::CommandInvocation;

/// Exactly-once ownership outcome for one execution-aware terminal settlement.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TerminalResultDisposition {
    /// Ordinary local terminal settlement completed. Its optional bridge may
    /// still be unaccepted or refused; this is not a message delivery receipt.
    Delivered,
    /// A continued loop retained ownership of the logical result.
    RetainedByLoop,
    /// A routed workflow retained ownership until parent presentation.
    RetainedByRoutedWorkflow,
    /// Routed parent presentation delivered the joined result.
    PresentationDelivered,
}

/// One receiver-owned peer-message presentation awaiting its idempotent pane write.
///
/// Receive commits install this receipt before their delivery cursor advances. The
/// identity combines the MMP delivery sequence with the immutable envelope id, so
/// equal payloads from distinct accepted envelopes remain distinct while retries
/// of the same envelope cannot create another pane row. The receipt stays in
/// actor-owned state until the renderer accepts the write, allowing the next
/// delivery or prompt boundary to recover an interrupted receive commit.
/// A live post-context receipt also seals same-runtime commit proof independent
/// of context lifetime. Keep that proof until transport ACK or exact recipient
/// retirement; restored display projections never restore native task authority.
#[derive(Debug, Clone)]
struct RuntimeReceivedPeerMessagePresentation {
    /// Same-runtime proof created only after canonical native context commit.
    /// Restored presentation projections never acquire this authority.
    native_commit_proven: bool,
    /// Original durable receive custody; restored display rows never mint it.
    durable_input: Option<messages::durable::NativeReceipt>,
    /// Actual memory-only receive handoff; never reconstructed from display.
    memory_handoff: Option<messages::durable::MemoryPeerHandoff>,
    /// Transport result at resident rollover, independent of the next cursor.
    retired_resident_ack: Option<bool>,
    /// Authoritative MMP recipient that accepted the delivery.
    ///
    /// A pane name is only a presentation target: group and session fanout can
    /// deliver one envelope to several recipient identities, so it cannot be
    /// part of the receipt's authority boundary.
    recipient_agent_id: AgentId,
    /// Original local receive commit, never persistence/restart time.
    occurrence: mez_core::presentation::PresentationOccurrence,
    /// Destination pane that owns the receiver-only presentation row.
    pane_id: String,
    /// Durable conversation whose presentation log settles this receipt.
    conversation_id: String,
    /// Queued or active turn that owns the canonical context event.
    turn_id: String,
    /// Accepted delivery sequence that must be acknowledged before presentation.
    sequence: mez_agent::messaging::MessageSequence,
    /// Original media type used by the normal-versus-verbose presentation gate.
    content_type: String,
    /// Bounded peer payload retained for receiver-only durable presentation.
    payload: String,
    /// Receiver label captured at commit time for stable recovery presentation.
    peer_label: String,
    /// Whether the committed row uses direct-parent presentation semantics.
    direct_parent: bool,
    /// Whether the receive commit selected this row for pane presentation.
    ///
    /// The configuration may change before a persistence retry or restart, but
    /// a receipt must preserve the eligibility decision made with its canonical
    /// receive commit.
    presentation_eligible: bool,
    /// Whether the live renderer accepted the pane write and persistence is pending.
    presentation_attempted: bool,
}

/// Pacing state and bounded observations of unread mail, not delivery custody.
#[derive(Debug)]
struct PeerOverlayRefusal {
    conversation: String,
    incarnation: mez_agent::messaging::MessageNativeIncarnation,
    retry_at: u64,
    sequences: BTreeSet<u64>,
}

/// Parent handoff retained while an interrupted child awaits user redirection.
#[derive(Debug, Clone, PartialEq, Eq)]
struct RuntimeInterruptedSubagentRedirection {
    /// Terminal turn that was interrupted without settling its parent route.
    interrupted_turn_id: String,
    /// Conversation that the redirected prompt must continue.
    conversation_id: String,
    /// Parent agent that receives the eventual completed result.
    parent_agent_id: Option<String>,
    /// Joined parent action transferred to the redirected turn, when any.
    joined_dependency: Option<JoinedSubagentDependency>,
    /// Managed routed-child ownership transferred to the redirected turn.
    routed_ownership: Option<RuntimeInterruptedRoutedOwnership>,
    /// Routed loop iteration retained across the interruption, when any.
    routed_loop_turn: Option<RuntimeAgentLoopTurn>,
}

/// Canonical context retained while an interrupted agent awaits correction.
#[derive(Debug, Clone, PartialEq, Eq)]
struct RuntimeInterruptedAgentContinuation {
    /// Original history/store owner accompanying the retained chronology.
    history_source: Option<std::sync::Arc<crate::runtime::control::RuntimeAgentHistorySource>>,
    /// Conversation that must still own the next pane-local prompt.
    conversation_id: String,
    /// Exact durable context assembled when the interrupted turn stopped.
    context: AgentContext,
    /// Highest chronology sequence owned by replayed history in this context.
    imported_history_sequence_high_water: u64,
}

/// Turn-keyed routed metadata retained while a managed child awaits guidance.
#[derive(Debug, Clone, PartialEq, Eq)]
struct RuntimeInterruptedRoutedOwnership {
    /// Parent workflow that remains blocked on the managed child.
    parent_turn_id: String,
    /// Effective worker profile pinned by the routing decision.
    model_profile: ModelProfile,
    /// Configured profile identity retained separately from the effective profile.
    configured_model_profile_name: String,
    /// Capability restriction retained for handoff and repair continuations.
    initial_capability: Option<mez_agent::AgentCapability>,
    /// Exceptional handoff interaction retained for handoff and repair turns.
    interaction_kind: Option<ModelInteractionKind>,
}

mod approvals;
mod audit;
mod bookkeeping;
mod child_completions;
mod child_failures;
mod cleanup_ownership;
mod completion;
pub(crate) use completion::{
    NativeFilesystemArchiveAcceptance, NativeFilesystemArchiveObservation,
    NativeFilesystemArchiveSettlement, NativeFilesystemRefusalTransfer, NativeFilesystemTransfer,
};
#[allow(
    dead_code,
    reason = "filesystem attempt ownership is being connected to runtime dispatch"
)]
pub(crate) mod native_filesystem;
pub(crate) use bookkeeping::{
    RuntimeBookkeepingCandidate, RuntimeBookkeepingCandidateWork,
    RuntimeBookkeepingTranscriptReadWork, RuntimeCompletionCheckedSource,
    RuntimeTranscriptPrefixReceipt,
};
pub(crate) use cleanup_ownership::RuntimePreparedCleanupParent;
pub(in crate::runtime) use completion::CompletionScope;
pub(in crate::runtime) use completion::CompletionSettlementDisposition;
mod config_change;
mod context_documents;
pub(crate) use context_documents::RuntimePreparedPromptContextInputs;
mod discovery;
mod failures;
mod frozen_replay;
mod issues;
mod joined_custody;
mod lifecycle;
mod macros;
mod mcp_network;
mod mcp_registry;
mod memory;
mod message_commits;
mod message_outcomes;
mod messages;
#[cfg_attr(
    not(test),
    allow(dead_code, reason = "metadata claim transport remains staged")
)]
mod metadata_effects;
#[cfg(test)]
pub(crate) use metadata_effects::RuntimeMetadataEffectFamily;
mod outcome;
mod presentation;
mod presentation_occurrence;
mod request_waits;
pub(crate) use completion::RuntimeMessageActionAdmission;
pub(crate) use completion::RuntimeMessageActionSource;
pub(crate) use presentation::RuntimeProviderLogInput;
pub(crate) use request_waits::RuntimePreparedTrackedMessage;
mod compaction_delivery;
mod project_accounting;
pub(crate) use compaction_delivery::{
    RuntimeCompactionDeliveryObserver, RuntimeCompactionDispatchDelivery,
};
mod persistence_custody;
mod provider_context;
mod provider_execution;
mod provider_failure;
pub(super) use provider_execution::SearchSuffixWorkspace;
pub(crate) use provider_execution::execute_agent_provider_persistence_work;
pub(crate) use provider_execution::{
    ProviderFailureRecoveryDecision, decide_provider_failure_recovery,
};
mod composer_titles;
mod provider_tasks;
mod routed_workflow;
mod sandbox_assessment;
mod sandbox_effective;
mod scheduler_state;
mod session_titles;

/// Exposes bounded generated-title state for crate-level tests.
#[cfg(test)]
pub(crate) use session_titles::{SessionTitleDenial, session_title_task_id};
mod names;
mod pause;
mod shell_dispatch;
mod shell_state;
mod skills;
mod startup;
mod steering;
pub(crate) mod token_budget;
pub(crate) use steering::Deferred as RuntimeDeferredSteering;
pub(crate) use steering::Receipt as RuntimeSteeringReceipt;
mod subagents;
mod trace;
mod turn_state;

#[cfg(test)]
pub(crate) use shell_state::BudgetPaneWorkloadTransfer;
pub(crate) use shell_state::RuntimePrimaryPathScopeStatus;
#[cfg(test)]
pub(crate) use shell_state::shell_transaction_output_max_raw_bytes;

/// Fresh, stable foreign foreground-process observations retained while one
/// shell action waits for fail-closed dispatch recovery.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RuntimeShellDispatchBlockedRecoveryState {
    /// Unix timestamp when the current stable foreign-observation run began.
    pub(crate) started_at_unix_ms: u64,
    /// Primary process identity that the observations are fenced to.
    pub(crate) primary_process_id: u32,
    /// Shell interaction generation that the observations are fenced to.
    pub(crate) interaction_generation: u64,
    /// Foreign foreground process group observed by the first confirmation.
    pub(crate) foreign_process_group_id: u32,
    /// Consecutive fresh observations of the same foreign process group.
    pub(crate) confirmations: usize,
}

use mez_agent::ProviderRetryScheduler;
use mez_agent::messaging::task_state_name as runtime_task_state_suffix;
use presentation::{
    runtime_agent_execution_prompt_display_lines, runtime_agent_provider_context_usage_display,
};

/// Maximum conversation-scoped provider request chains retained in memory.
pub(super) const AGENT_PROVIDER_REQUEST_CHAIN_LIMIT: usize = 4096;

/// Maximum completed persistent-child closures retained for same-session retries.
const RETIRED_PERSISTENT_SUBAGENT_LIMIT: usize = 256;

/// Inert current compaction presentation derived from exact runtime ownership.
/// Phase/clock metadata never authorize a claim, turn, approval or continuation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct RuntimeCompactionStatus {
    /// Original logical operation start, independent of provider claim deadlines.
    pub(crate) started_at: u64,
    /// Actual preparation/model/publication phase; no phase proves wire delivery.
    pub(crate) phase: &'static str,
    /// Selection captured at source admission, absent only before source exists.
    pub(crate) captured_mode: Option<crate::runtime::config::CompactionMode>,
    /// Current logical operation epoch, retained across chunk/retry generations.
    pub(crate) epoch: u64,
    /// Exact current worker generation, distinct from the logical epoch.
    pub(crate) dispatch_generation: u64,
    /// Calls into the provider port, including failed calls and repairs.
    pub(crate) model_calls: u64,
    /// Longest necessary model dependency chain, excluding transport retries.
    pub(crate) serial_depth: usize,
    /// Existing human-pause presentation, without changing that owner's state.
    pub(crate) pause: Option<&'static str>,
}

/// Ordinary isolated loop exit prepared by the exact terminal work turn.
#[derive(Debug)]
struct DeferredLoopRestore {
    work: RuntimeAgentLoopTurn,
    objective: Option<String>,
    status: Option<String>,
}

/// Owns application-side agent execution state and lifecycle invariants.
///
/// The component begins with visible agent-subshell lifecycle state and grows
/// by coherent turn, provider, scheduling, and subagent slices. Its fields are
/// private so neighboring runtime subsystems use typed agent operations.
#[derive(Debug, Default)]
pub(crate) struct RuntimeAgentComponent {
    /// Immutable accounting ownership retained independently of delegation depth.
    budget_memberships: token_budget::RuntimeBudgetMemberships,
    /// Fair scheduling state for queued, running, and blocked agent turns.
    agent_scheduler: AgentScheduler,
    /// Provider retry attempts and effect-boundary phase owned by `mez-agent`.
    provider_retry_scheduler: ProviderRetryScheduler,
    /// Panes whose visible agent session is scoped to a child shell.
    agent_subshell_panes: BTreeSet<String>,
    /// Visible panes waiting for parent bootstrap before entering a child shell.
    deferred_agent_subshell_entry_panes: BTreeSet<String>,
    /// Live panes with user input that has not reached a shell submission boundary.
    panes_with_unsubmitted_process_input: BTreeSet<String>,
    /// Live non-native shell panes awaiting an interrupt-confirmed prompt before entry.
    pending_agent_subshell_input_clear_panes: BTreeSet<String>,
    /// Panes whose cancelled child-shell entry still awaits the interrupted prompt.
    cancelled_agent_subshell_input_clear_panes: BTreeSet<String>,
    /// Panes whose child entry followed a live non-native input clear.
    completed_agent_subshell_input_clear_panes: BTreeSet<String>,
    /// Interrupted subshells that must exit with a line-oriented command.
    agent_subshell_command_exit_panes: BTreeSet<String>,
    /// Bounded hidden diagnostic lines retained by pane.
    agent_pane_trace_logs: BTreeMap<String, Vec<String>>,
    /// Exact apply-patch attempts retained by agent session id.
    agent_session_patch_records: BTreeMap<String, Vec<RuntimeAgentPatchRecord>>,
    /// Latest model-authored copy output retained by pane.
    agent_copy_outputs: BTreeMap<String, RuntimeAgentCopyOutput>,
    /// Actor-owned deferred slash-command claim generations by pane.
    ///
    /// The dispatcher stamps a generation when it hands store-reading command
    /// work to a worker, the claim materialises work only while that generation
    /// is still current, and the completion drops an outcome whose generation a
    /// resubmitted command has already replaced.
    agent_command_claim_generations: BTreeMap<String, u64>,
    /// Non-terminal deferred command transaction owned by each pane.
    agent_command_lifecycles: BTreeMap<String, RuntimeAgentCommandLifecycle>,
    /// File modification summaries retained by pane and display path.
    agent_modified_files: BTreeMap<String, BTreeMap<String, RuntimeAgentModifiedFileSummary>>,
    /// Panes with explicit planning-mode presentation enabled.
    agent_planning_modes: BTreeSet<String>,
    /// Pane-local response style selections.
    agent_response_styles: BTreeMap<String, String>,
    /// Configured default provider-routing state.
    agent_routing: bool,
    /// Static action set permitted for every ordinary provider request.
    agent_enabled_actions: Box<mez_agent::AllowedActionSet>,
    /// Explicit pane-local provider-routing overrides.
    agent_routing_overrides: BTreeMap<String, bool>,
    /// Configured default shell execution mode for agent actions.
    agent_shell_mode: ShellMode,
    /// Explicit pane-local shell execution mode overrides.
    agent_shell_mode_overrides: BTreeMap<String, ShellMode>,
    /// Retained mode incarnation tokens fence navigation across ABA changes.
    native_directory_mode_epochs: BTreeMap<String, std::sync::Arc<()>>,
    /// Default-mode incarnation independently invalidates captured requests.
    native_directory_default_mode_epoch: std::sync::Arc<()>,
    /// Acceptance-frozen navigation inputs, bounded to one retained entry per pane.
    native_directory_commands: BTreeMap<String, crate::runtime::commands::NativeDirectoryWork>,
    /// Exact accepted loop source work; worker clones retain physical capacity.
    loop_source_commands: BTreeMap<String, crate::runtime::commands::LoopSourceWork>,
    /// Mode-specific startup state for runtime-created agent panes.
    agent_surface_startups: BTreeMap<String, startup::RuntimeAgentSurfaceStartup>,
    /// User-controlled host power policy for active agent turns.
    active_turn_sleep_inhibition: ActiveTurnSleepInhibition,
    /// Nonblocking publisher for the session-owned host power worker.
    active_turn_power_inhibition: Option<PowerInhibitionHandle>,
    /// Percent of raw context retained after compaction.
    agent_compaction_mode: crate::runtime::config::CompactionMode,
    /// Ephemeral live-pane authority; never copied into conversation snapshots.
    agent_compaction_mode_overrides: BTreeMap<String, crate::runtime::config::CompactionMode>,
    /// Exact admitted selection, retained through source I/O and publication.
    compaction_admitted_modes: BTreeMap<String, crate::runtime::config::CompactionMode>,
    agent_compaction_raw_retention_percent: usize,
    /// Default model and reasoning auto-sizing policy.
    agent_auto_sizing: RuntimeAutoSizingConfig,
    /// Pane-local auto-sizing policy overrides.
    agent_auto_sizing_overrides: BTreeMap<String, RuntimeAutoSizingConfig>,
    /// Configured application policy for root-turn routing decisions.
    agent_root_routing_policy: AutoSizingRoutingPolicy,
    /// Explicit pane-local application policies for root-turn routing decisions.
    agent_root_routing_policy_overrides: BTreeMap<String, AutoSizingRoutingPolicy>,
    /// Maximum iterations accepted by one loop controller.
    agent_loop_limit: usize,
    /// Projected total instruction-content budget; absence uses the shared default.
    instruction_context_max_bytes: Option<usize>,
    /// Maximum peer-message-triggered turns started for one agent.
    agent_peer_message_loop_limit: usize,
    /// Configured source used to derive saved-session display titles.
    agent_session_title_policy: crate::session_title::SessionTitlePolicy,
    /// Peer-message-triggered turns started since the last direct user input.
    agent_peer_message_turns: BTreeMap<String, usize>,
    /// Agents already told that the peer-message loop limit was reached.
    ///
    /// The limit is a stable episode state, so the pane status line and the
    /// lifecycle diagnostic are emitted once per episode rather than once per
    /// delivery tick. The marker clears with the counter on direct user input
    /// (see `reset_agent_peer_message_turns`) and whenever a peer turn starts.
    agent_peer_message_limit_reported: std::collections::BTreeSet<String>,
    /// Pacing and nonauthorizing observations of the original refused delivery.
    peer_message_overlay_refusals: BTreeMap<String, PeerOverlayRefusal>,
    /// Active loop controller state keyed by stable logical loop id.
    agent_loops_by_id: BTreeMap<String, RuntimeAgentLoopState>,
    /// Active logical loop id indexed by invoking or execution pane id.
    agent_loop_by_pane: BTreeMap<String, String>,
    /// Loop-owned turn metadata keyed by turn id.
    agent_loop_turns: BTreeMap<String, RuntimeAgentLoopTurn>,
    /// Loop continuations awaiting their predecessor turn's settlement.
    ///
    /// Keyed by the settled predecessor turn id so a duplicate terminal result
    /// cannot schedule the same iteration twice, and so the transition runs
    /// only for the exact turn whose shell completion released the pane's
    /// running-turn slot.
    agent_loop_continuations: BTreeMap<String, super::agent_state::RuntimeDeferredLoopContinuation>,
    /// Ordinary isolated loop exits waiting for the exact terminal shell slot.
    agent_loop_restores: BTreeMap<String, DeferredLoopRestore>,
    /// Per-signature correction retry limit for failed model actions.
    agent_action_failure_retry_limit: usize,
    /// Phase-local MAAP correction allowance for newly dispatched requests.
    agent_maap_repair_attempt_limit: usize,
    /// Total wall-clock budget snapshotted when each new agent turn is created.
    agent_turn_timeout_ms: u64,
    /// Default native shell action deadline applied before dispatch.
    agent_native_shell_timeout_ms: u64,
    /// Native shell deadline snapshots keyed by the turns they govern.
    agent_turn_native_shell_timeout_ms: BTreeMap<String, u64>,
    /// Monotonic timestamps at which MMP peer waits parked their owning turns.
    ///
    /// A parked wait releases provider capacity, so its elapsed duration must
    /// not reduce the turn's active execution deadline when peer mail resumes
    /// that same turn.
    agent_turn_peer_wait_started_at_ms: BTreeMap<String, u64>,
    /// Parked peer waits with committed model mail that still need fair queue
    /// reacquisition after a temporary scheduler-capacity refusal.
    agent_turn_peer_wait_wake_pending: BTreeSet<String>,
    /// Native success custody stays with the active parent, not the child pane.
    owned_child_completions: BTreeMap<String, child_completions::OwnedChildCompletion>,
    /// A committed joined result may release an independently parked plain wait.
    joined_peer_wait_completions: BTreeSet<String>,
    /// Local terminal-child occurrences retained independently of best-effort
    /// bridge delivery until exact parent context and wake admission commit.
    owned_child_failures: BTreeMap<String, child_failures::OwnedChildFailure>,
    /// Original native send owners bounded by canonical pending occurrences,
    /// retained across provider batches but never restored as task authority.
    outbound_delivery_owners: BTreeMap<u64, message_outcomes::OutboundDeliveryOwner>,
    /// One original sender fact retained from context preflight through actual
    /// canonical write and lower consumption, independently of task replacement.
    terminal_handoff: Option<message_outcomes::TerminalHandoffReceipt>,
    /// Trusted test-only finite TTL at actual native action admission. Normal
    /// native sends remain TTL-free until validated retirement is integrated.
    #[cfg(test)]
    native_action_test_ttl_ms: Option<u64>,
    /// Explicit tracked requests and exact same-runtime wait/lifecycle ownership.
    request_waits: request_waits::RuntimeRequestWaits,
    /// Per-failure-signature correction attempts keyed by turn/signature.
    agent_turn_failure_feedback_attempts: BTreeMap<String, usize>,
    /// Last pending-capacity generation offered to each live sender turn.
    message_pressure_decisions: BTreeMap<String, u64>,
    /// Output-limit recovery attempt currently shaping each active request.
    ///
    /// The counter remains controller state. The corresponding safe
    /// continuation material commits to chronology when recovery begins.
    agent_turn_output_limit_recovery_attempts: BTreeMap<String, u32>,
    /// MAAP repair attempts currently shaping each active turn.
    ///
    /// Malformed provider MAAP output is repaired with a bounded immediate
    /// re-request instead of a transport retry; the counter keeps the repair
    /// sequence bounded even when failures repeat.
    agent_turn_maap_repair_attempts: BTreeMap<String, u32>,
    /// Exceptional provider interaction selected for each active turn.
    agent_turn_interaction_kinds: BTreeMap<String, ModelInteractionKind>,
    /// Causal execution group keyed by turn and execution-scoped action id.
    ///
    /// Provider response-local action ordinals receive a stable execution
    /// suffix before registration. Late results use this ownership map instead
    /// of attaching to whichever assistant execution happens to be newest when
    /// they settle.
    agent_execution_groups_by_turn:
        BTreeMap<String, BTreeMap<String, mez_agent::ContextExecutionGroupId>>,
    /// Provider-native tool-call ids keyed by turn and causal execution group.
    ///
    /// Once every action in the group settles, the runtime appends the matching
    /// native tool-result events without replacing provider-neutral chronology.
    agent_provider_tool_calls_by_turn: BTreeMap<
        String,
        BTreeMap<
            mez_agent::ContextExecutionGroupId,
            Vec<(mez_agent::ProviderContinuityOwner, String)>,
        >,
    >,
    /// Successful normalized issue queries keyed by turn and freshness key.
    ///
    /// Values retain the originating action id so a redundant query can point
    /// the model back to the exact committed result without reading SQLite.
    agent_turn_issue_query_freshness: BTreeMap<String, BTreeMap<String, String>>,
    /// Per-turn successful shell dispatch history.
    agent_turn_shell_dispatch_history: BTreeMap<String, AgentShellDispatchHistory>,
    /// Fresh, stable foreign foreground observations of blocked shell actions,
    /// keyed by turn and action identity.
    pending_shell_dispatch_blocked_recovery_attempts:
        BTreeMap<(String, String), RuntimeShellDispatchBlockedRecoveryState>,
    /// Per-turn network action history.
    agent_turn_network_action_history: BTreeMap<String, AgentNetworkActionHistory>,
    /// Successful semantic configuration mutations keyed by turn and signature.
    ///
    /// This controller-owned ledger spans provider continuations within one
    /// logical turn and is cleared with the rest of turn action bookkeeping.
    agent_turn_config_change_successes: BTreeMap<String, BTreeMap<String, ActionResult>>,
    /// Original unissued config-family suffix, at most one per active turn.
    retained_config_continuations: BTreeMap<String, provider_execution::ConfigContinuation>,
    /// Earlier original metadata-family source, sharing the persistence lane,
    /// not a second queue or a cache from which work can be reconstructed.
    retained_metadata_continuations: BTreeMap<String, provider_execution::MetadataContinuation>,
    /// The original post-MCP suffix parked by a mixed search approval.
    retained_search_suffixes: BTreeMap<String, Box<provider_execution::RetainedSearchSuffix>>,
    /// Pre-shell hooks already completed for an action.
    agent_pre_shell_hook_completions: BTreeSet<RuntimeAgentPreShellHookCompletion>,
    /// Effective provider model profile retained for each active turn.
    agent_turn_model_profiles: BTreeMap<String, ModelProfile>,
    /// Last concrete provider request prepared for each active turn.
    ///
    /// OpenAI uses this actor-owned ledger to preserve the exact wire prefix
    /// across worker failures and later action continuations. Other providers
    /// may be retained here without changing their request behavior.
    agent_turn_provider_request_chains: BTreeMap<String, mez_agent::ModelRequest>,
    /// Opaque ChatGPT routing state owned by each active logical turn.
    ///
    /// Provider workers are reconstructed for continuations, so the handle is
    /// retained by the actor and never enters durable chronology or prompts.
    agent_turn_chatgpt_routing_states:
        BTreeMap<String, crate::integrations::agent::provider::OpenAiChatGptTurnState>,
    /// Private OpenAI cache-comparison baselines retained for live conversations.
    ///
    /// Provider workers are rebuilt between continuations, so this state stays
    /// actor-owned and never enters prompts, transcripts, or persistence.
    agent_conversation_openai_cache_comparison_lineages:
        BTreeMap<String, crate::integrations::agent::provider::OpenAiCacheComparisonLineage>,
    /// Last ordinary provider request retained for each active conversation.
    ///
    /// OpenAI uses this bounded ledger to preserve the exact wire prefix when
    /// a completed turn is followed by another turn in the same cache epoch.
    /// Provider preparation still validates the complete epoch identity before
    /// extending a retained request.
    agent_conversation_provider_request_chains: BTreeMap<String, mez_agent::ModelRequest>,
    /// Latest malformed transcript-history identity that started each
    /// conversation's replacement provider-cache epoch.
    ///
    /// Reconstructing unchanged malformed history must retain the replacement
    /// epoch, while a newly excluded group must start another replacement.
    repaired_transcript_history_identities: BTreeMap<String, String>,
    /// Configured profile identities retained separately from display labels.
    agent_turn_configured_model_profiles: BTreeMap<String, String>,
    /// Turns whose latest execution-usage sample has already queued one
    /// observed-input compaction before the next provider response.
    agent_turn_observed_input_compaction_turns: BTreeSet<String>,
    /// Turns whose automatic routing decision has already been applied.
    agent_turn_routing_applied: BTreeSet<String>,
    /// Names reserved by activated roots, including hidden/suspended conversations.
    primary_agent_names: BTreeMap<String, String>,
    /// Current-turn eligible winners selected through successful model discovery.
    skill_discovery_receipts: BTreeMap<String, Vec<skills::SkillSelectionReceipt>>,
    /// Successful model-selected loads, independent of arbitrary context text.
    model_loaded_skills: BTreeMap<String, BTreeSet<String>>,
    /// Exact conversation-owned human inhibition, separate from dependency waits.
    human_pauses: BTreeMap<String, pause::HumanPause>,
    /// Monotonic fence for explicit pause/resume operations.
    next_human_pause_generation: u64,
    /// Provider turns queued for worker dispatch.
    pending_agent_provider_tasks: BTreeSet<String>,
    /// Acceptance-frozen status inputs awaiting exact deferred-command claim.
    pending_status_reports:
        BTreeMap<(String, u64), crate::runtime::commands::RuntimeStatusReportWork>,
    /// Provider turns claimed by workers but not yet settled.
    claimed_agent_provider_tasks: BTreeMap<String, RuntimeAgentProviderClaim>,
    /// One immutable refusal per affected admitted turn. Originals remain
    /// diagnostic custody only; these values cannot authorize replay or ACKs.
    provider_failure_refusals: BTreeMap<String, provider_failure::ProviderFailureRefusal>,
    /// One-shot failure at retained-owner cleanup, with no dispatch authority.
    #[cfg(test)]
    retained_config_cleanup_failure_for_tests: Option<String>,
    #[cfg(test)]
    config_phase_fault_for_tests: Option<(String, &'static str)>,
    /// Pre-reserved original phase evidence, independent of live pane bindings.
    persistence_custody: persistence_custody::PersistenceCustody,
    /// Exact issued requests retained independently of active content claims.
    provider_accounting_owners:
        BTreeMap<(String, u64), project_accounting::ProviderAccountingOwner>,
    /// Provider turns whose actor-validated memory or issue actions are being
    /// settled by the bounded persistence worker.
    pending_agent_provider_persistence: BTreeSet<String>,
    /// Immutable owner and generation of each pending persistence settlement.
    agent_provider_persistence_generations:
        BTreeMap<String, super::agent_state::RuntimeAgentProviderPersistenceOwner>,
    /// Monotonic identity for persistence results across turns and retries.
    next_agent_provider_persistence_generation: u64,
    /// Approved network and MCP actions waiting for external worker dispatch.
    ///
    /// The value binds an MCP approval to the tool-schema generation that
    /// validated the approved arguments, so live dispatch can detect that the
    /// metadata an approval covered has changed. Network actions and approvals
    /// with no recorded plan carry `None`.
    pending_approved_external_actions:
        BTreeMap<(String, String), super::agent_state::RuntimeApprovedExternalOffer>,
    /// Approved external actions currently owned by async workers.
    claimed_approved_external_actions: BTreeMap<(String, String), String>,
    /// Exact admitted-attempt outcomes/phases, never a worker replay queue.
    /// Heap ownership keeps payload and phase growth out of actor stack frames.
    completion_settlements: Box<completion::RuntimeCompletionSettlements>,
    /// Cooperative cancellation shared only with each exact claimed attempt.
    approved_external_cancellations: BTreeMap<
        (String, String),
        crate::runtime::processes::native_cancellation::NativeActionCancellation,
    >,
    /// Exact server configuration whose transport is leased by each MCP attempt.
    approved_mcp_transport_leases: BTreeMap<(String, String), mez_agent::mcp::McpServerConfig>,
    /// Monotonic source for approved external-worker attempt identities.
    next_approved_external_action_attempt: u64,
    /// Authorized native shell actions waiting for external worker dispatch.
    pending_native_shell_dispatches: BTreeMap<(String, String), RuntimeNativeShellDispatch>,
    /// Bounded filesystem attempts and original outcomes, separate from shells.
    native_filesystem_actions: Box<native_filesystem::NativeFilesystemActions>,
    /// Exact native shell marker owned by an external worker per turn/action.
    claimed_native_shell_dispatches: BTreeMap<(String, String), String>,
    /// Ambiguous Bubblewrap failures awaiting one bounded internal model
    /// assessment, keyed by the owning turn.
    sandbox_failure_assessments: BTreeMap<String, RuntimeSandboxFailureAssessment>,
    /// Redacted classification and approval facts retained across one exact
    /// approved unsandboxed fallback retry.
    sandbox_fallback_audits: BTreeMap<(String, String), RuntimeSandboxFallbackAudit>,
    /// Panes currently running model-backed context compaction.
    agent_compacting_panes: BTreeMap<String, u64>,
    /// Last logical start per pane, fenced by conversation and epoch. Retained
    /// across claim retirement for chunk/retry/handoff continuity; this cache
    /// alone never proves active work and a new operation replaces its entry.
    compaction_operation_starts: BTreeMap<String, (String, u64, u64)>,
    /// Finite actor-preparation admission, held until the actual source worker exits.
    agent_source_preparation_slots: Option<std::sync::Arc<tokio::sync::Semaphore>>,
    /// Explicit preparation gate used only by deterministic actor regressions.
    #[cfg(test)]
    manual_compaction_preparation_probe: Option<(
        std::sync::Arc<tokio::sync::Notify>,
        std::sync::Arc<tokio::sync::Notify>,
        std::sync::Arc<tokio::sync::Notify>,
    )>,
    /// Exact source work awaiting actor worker dispatch; cancellation removes only its owner.
    #[cfg(test)]
    /// Explicit request-rendering gate, independent of source preparation.
    manual_compaction_request_probe: Option<(
        std::sync::Arc<tokio::sync::Notify>,
        std::sync::Arc<tokio::sync::Notify>,
        std::sync::Arc<tokio::sync::Notify>,
    )>,
    pending_manual_compaction_preparations:
        BTreeMap<(String, u64), crate::runtime::RuntimeManualCompactionPreparation>,
    /// Immutable request rendering awaiting the same exact preparation owner.
    pending_manual_compaction_requests:
        BTreeMap<(String, u64), crate::runtime::RuntimeManualCompactionRequestWork>,
    /// Monotonic identity source for queued and claimed compaction tasks.
    next_agent_compaction_task_generation: u64,
    /// Current compaction task generation and originating conversation by pane.
    agent_compaction_task_owners: BTreeMap<String, (u64, String)>,
    /// Monotonic compaction epoch used to invalidate prompt history captured
    /// before a compaction operation began.
    agent_compaction_epochs: BTreeMap<String, u64>,
    /// Bounded exact steering receipts retained through terminal settlement.
    steering_receipts: BTreeMap<String, steering::Receipts>,
    /// Monotonic occurrence order, independent of turn IDs and content.
    next_steering_acceptance_order: u64,
    /// Receipt state changed since the latest accepted checkpoint publication.
    steering_recovery_dirty: bool,
    /// Execution-inert receipt evidence hydrated from a previous runtime owner.
    restored_steering_recovery:
        BTreeMap<(String, String), Vec<mez_agent::transcript::SteeringRecoveryReceipt>>,
    /// Terminal pre-turn receipt evidence, fenced by exact history command owner.
    settled_deferred_steering: BTreeMap<(String, String, u64), Vec<steering::Receipt>>,
    /// Exact actor-owned receipts while a history command is queued or claimed.
    pending_deferred_steering: BTreeMap<(String, String, u64), Vec<steering::Receipt>>,
    /// One-shot launch permission revoked by settlement of the exact command.
    retained_hook_launch_permits:
        BTreeMap<(String, String, u64), std::sync::Arc<std::sync::atomic::AtomicBool>>,
    /// Authenticated plain-text prompts accepted during manual compaction.
    agent_compaction_steering: BTreeMap<String, Vec<steering::Deferred>>,
    /// Exact pre-hook continuation index, not a second source of prompt text.
    retained_steering_trust_holds:
        BTreeMap<std::path::PathBuf, BTreeMap<String, steering::TrustHold>>,
    /// Bounded terminal evidence for pre-history compaction occurrences.
    settled_compaction_steering: BTreeMap<(String, String, u64), Vec<steering::Receipt>>,
    /// Model-backed compaction tasks waiting for provider dispatch.
    pending_agent_compaction_tasks: BTreeMap<String, RuntimeAgentCompactionTask>,
    /// In-flight compaction tasks retained by pane and generation until each
    /// worker settles, including tasks superseded by a newer pane generation.
    claimed_agent_compaction_tasks:
        BTreeMap<(String, u64), token_budget::claim_fence::CompactionClaim>,
    /// Exact active publication, or just its budget retirement observation.
    replay_epoch_publications: BTreeMap<(String, u64), ReplayEpochPublicationSlot>,
    /// One immutable current NoStore view per pane; the target CID qualifies
    /// access and replacement drops the prior view rather than growing a log.
    frozen_replay_bindings: BTreeMap<String, crate::runtime::control::RuntimeFrozenReplayHistory>,
    /// Issued compactor expense survives content claim retirement.
    compaction_accounting_owners:
        BTreeMap<(String, u64), project_accounting::CompactionAccountingOwner>,
    /// Panes currently running model-backed durable-memory generation.
    agent_remembering_panes: BTreeMap<String, u64>,
    /// Durable-memory generation tasks waiting for provider dispatch.
    pending_agent_remember_tasks: BTreeMap<String, RuntimeAgentRememberTask>,
    /// Durable-memory generation tasks claimed by provider workers.
    claimed_agent_remember_tasks: BTreeMap<String, token_budget::claim_fence::RememberClaim>,
    /// Exact unconfirmed writes, kept across Stop or pane/conversation replacement.
    uncertain_remember_writes: BTreeMap<String, super::agent_state::RuntimeUncertainRememberWrite>,
    /// Issued memory expense is consumed by exact observation, never pane alone.
    remember_accounting_owners: BTreeMap<String, project_accounting::RememberAccountingOwner>,
    /// Turn-less generated-title tasks waiting for provider dispatch.
    ///
    /// The map is keyed by conversation id, so at most one title request can be
    /// queued per conversation and a title task can never borrow a turn id.
    pending_agent_session_title_tasks: BTreeMap<String, RuntimeAgentSessionTitleTask>,
    /// Turn-less generated-title tasks claimed by provider workers.
    claimed_agent_session_title_tasks: BTreeMap<String, RuntimeAgentSessionTitleClaim>,
    /// Bounded issued-attempt accounting owners retained after content cancellation.
    session_title_accounting_owners: BTreeMap<String, RuntimeAgentSessionTitleTask>,
    /// Small injected boundary for deterministic issued-owner admission tests.
    #[cfg(test)]
    session_title_accounting_limit: Option<usize>,
    /// Bounded per-conversation title attempts, in-flight marker, and retirement.
    session_title_tasks: session_titles::RuntimeSessionTitleTasks,
    /// Live conversation-owned title inputs, never read from storage during rendering.
    composer_titles: BTreeMap<String, composer_titles::ComposerTitleInputs>,
    /// Cumulative provider token usage keyed by conversation and model.
    agent_token_usage_by_conversation:
        BTreeMap<String, BTreeMap<ModelTokenUsageKey, ModelTokenUsage>>,
    /// Immutable native origin partitions beside conversation totals.
    project_usage_by_conversation: BTreeMap<String, Vec<mez_agent::ProjectTokenUsage>>,
    /// Pane-view partitions, independently cleared by reset-status.
    project_usage_by_pane: BTreeMap<String, Vec<mez_agent::ProjectTokenUsage>>,
    /// Incremental provider token usage across all conversations for status display.
    agent_instance_token_usage_by_model: BTreeMap<ModelTokenUsageKey, ModelTokenUsage>,
    /// Cumulative provider token usage keyed by pane and model.
    agent_token_usage_by_pane: BTreeMap<String, BTreeMap<ModelTokenUsageKey, ModelTokenUsage>>,
    /// Latest concrete execution-model request usage keyed by conversation.
    agent_latest_request_usage_by_conversation:
        BTreeMap<String, mez_agent::LatestModelRequestUsage>,
    /// Previous provider-bound context snapshot keyed by conversation.
    agent_context_continuity_snapshot_by_conversation:
        BTreeMap<String, mez_agent::ContextContinuitySnapshot>,
    /// Latest provider-bound context comparison keyed by conversation.
    agent_context_continuity_by_conversation:
        BTreeMap<String, mez_agent::ContextContinuityDiagnostics>,
    /// Latest display-ready context usage keyed by conversation.
    agent_context_usage_by_conversation: BTreeMap<String, String>,
    /// Latest structured context usage keyed by conversation.
    agent_context_usage_snapshot_by_conversation:
        BTreeMap<String, mez_agent::AgentContextUsageSnapshot>,
    /// Latest provider quota usage keyed by conversation.
    agent_quota_usage_by_conversation: BTreeMap<String, Vec<ProviderQuotaUsage>>,
    /// Latest live model catalog keyed by provider id.
    provider_model_catalog_cache: BTreeMap<String, RuntimeModelCatalog>,
    /// Maximum subagent panes assigned to one background window.
    max_subagent_panes_per_window: usize,
    /// Maximum direct subagents available to a root pane agent.
    max_root_subagents: usize,
    /// Maximum direct subagents available to a child agent.
    max_subagents_per_subagent: usize,
    /// Maximum nested subagent delegation depth.
    max_subagent_depth: usize,
    /// Whether parent turns join or detach spawned subagents.
    subagent_wait_policy: SubagentWaitPolicy,
    /// Display-name allocation policy used only for future subagent spawns.
    subagent_name_mode: SubagentNameMode,
    /// Parent agent route keyed by spawned child turn id.
    subagent_task_routes: BTreeMap<String, String>,
    /// Interrupted ordinary children awaiting a follow-up prompt, keyed by agent id.
    pending_interrupted_subagent_redirections:
        BTreeMap<String, RuntimeInterruptedSubagentRedirection>,
    /// Windows reserved for spawned subagent panes.
    subagent_window_ids: BTreeSet<String>,
    /// Subagent panes awaiting close after terminal turn cleanup.
    pending_terminal_subagent_pane_closes: BTreeSet<String>,
    /// Persistent macro-managed child agents keyed by child agent id.
    macro_managed_subagent_agents: BTreeMap<String, MacroManagedSubagent>,
    /// Synchronous approved macro dispatch must publish its parent slot before
    /// the selected child pane may start queued work (including `/loop`).
    approved_macro_start_deferred_pane: Option<String>,
    /// Active macro runs keyed by parent orchestration turn id.
    macro_runs_by_parent_turn: BTreeMap<String, MacroRunState>,
    /// Parent macro run keyed by child step turn id.
    macro_run_by_child_turn: BTreeMap<String, String>,
    /// Active routed-worker workflows keyed by parent presentation turn id.
    routed_workflows_by_parent_turn: BTreeMap<String, RoutedWorkflowState>,
    /// Parent routed workflow keyed by managed child turn id.
    routed_workflow_by_child_turn: BTreeMap<String, String>,
    /// Canonical child context and its original source/boundary, never rebuilt
    /// from a later pane binding. The snapshot also identifies its owning turn.
    routed_child_contexts_by_parent_turn:
        BTreeMap<String, routed_workflow::RuntimeRoutedContextSeed>,
    /// Durable managed-child model profiles keyed by routed parent turn id.
    routed_child_profiles_by_parent_turn: BTreeMap<String, ModelProfile>,
    /// Configured profile identities for durable routed-child profile snapshots.
    routed_child_profile_names_by_parent_turn: BTreeMap<String, String>,
    /// Parent turns whose next provider request is respond-only presentation.
    routed_presentation_turns: BTreeSet<String>,
    /// Macro-loop completions retained until routed parent presentation settles.
    routed_loop_completions_by_parent_turn: BTreeMap<String, RuntimeAgentLoopCompletion>,
    /// Routed parent task results already emitted through terminal presentation.
    settled_routed_parent_result_turns: BTreeSet<String>,
    /// Subagent terminal results already committed through their parent handoff.
    settled_subagent_result_turns: BTreeSet<String>,
    /// Execution-aware terminal settlements claimed before lifecycle cleanup.
    terminal_result_dispositions: BTreeMap<String, TerminalResultDisposition>,
    /// Test-only one-shot failure injected after a routed worker spawn succeeds.
    #[cfg(test)]
    fail_routed_worker_after_spawn: bool,
    /// Test-only one-shot failure injected after a spawn action allocates its child.
    #[cfg(test)]
    fail_subagent_spawn_after_allocation: bool,
    /// Test-only one-shot failure injected after a fork snapshot queues persistence.
    #[cfg(test)]
    fail_subagent_spawn_after_fork_persistence: bool,
    /// Test-only one-shot failure injected after a routed child is enqueued.
    #[cfg(test)]
    fail_routed_child_enqueue_trace: bool,
    /// Test-only one-shot failure injected after a durable `/fork` is created.
    #[cfg(test)]
    fail_agent_fork_after_persistence: bool,
    /// Test-only one-shot failure injected after `/resume` changes authority.
    #[cfg(test)]
    fail_agent_resume_after_authority_restore: bool,
    /// Test-only refusal before resident inbox rollover mutates custody.
    #[cfg(test)]
    fail_next_resident_peer_inbox_rollover: bool,
    /// Test-only one-shot failure injected before a routed loop continuation queues.
    #[cfg(test)]
    fail_routed_loop_continuation_queue: bool,
    /// Test-only one-shot failure injected while tracing a routed parent continuation.
    #[cfg(test)]
    fail_routed_parent_continuation_trace: bool,
    /// Test-only one-shot failure injected before a peer-message turn commits.
    #[cfg(test)]
    fail_next_peer_message_turn_commit: bool,
    /// Test-only bridge acceptance fault after local failure receipt retention.
    #[cfg(test)]
    fail_next_subagent_result_accept: bool,
    /// Test-only local failure-reference commit fault before wake admission.
    #[cfg(test)]
    fail_next_owned_child_failure_context_commit: bool,
    /// Test-only one-shot failure injected after receive context storage.
    #[cfg(test)]
    fail_next_peer_message_receive_after_context_storage: bool,
    /// Test-only one-shot failure injected after receive cursor advancement.
    #[cfg(test)]
    fail_next_peer_message_receive_after_cursor_advance: bool,
    /// Lets a test interleave conversation replacement before handoff settlement.
    #[cfg(test)]
    defer_next_memory_peer_handoff_settlement: bool,
    /// Test-only one-shot approval publication failure after accepted send paint.
    #[cfg(test)]
    fail_next_approved_message_late_publication: bool,
    /// Test-only refusal of the first publication attempt after an accepted denial.
    #[cfg(test)]
    fail_next_search_pane_denial_publication: bool,
    /// Holds the fixture's external publication until its pane denial is accepted.
    #[cfg(test)]
    defer_external_publication_until_pane_denial_for_tests: Option<String>,
    /// Test-only one-shot failure injected before receiver presentation work.
    #[cfg(test)]
    fail_next_received_peer_message_presentation: bool,
    /// Test-only refusal of the macro judge completion trace.
    #[cfg(test)]
    fail_next_macro_judge_completion_trace: bool,
    /// Test-only one-shot failure injected after idle-turn scheduler admission.
    #[cfg(test)]
    fail_next_peer_message_turn_post_admission: bool,
    /// Test-only one-shot failure injected after scheduler work enters running state.
    #[cfg(test)]
    fail_next_scheduler_start_post_admission: bool,
    /// Approval continuation metadata keyed by blocked approval id.
    blocked_agent_approval_refs: BTreeMap<String, BlockedAgentApprovalRef>,
    /// Controller-authorized pane commands keyed by their individual approval IDs.
    budget_pane_approvals: BTreeMap<String, approvals::BudgetPaneApproval>,
    /// Exact turn/action identities granted one unsandboxed retry after a
    /// Bubblewrap fallback approval. Dispatch consumes each identity once.
    sandbox_bypass_after_approval: BTreeSet<(String, String)>,
    /// Approved bypasses that have started dispatch and remain active across
    /// every internal transaction phase of that exact action.
    active_sandbox_bypasses: BTreeSet<(String, String)>,
    /// Spawned child turns currently joined by parent agent actions.
    joined_subagent_dependencies: BTreeMap<String, JoinedSubagentDependency>,
    /// Immutable original execution custody, bounded by live joined dependencies.
    joined_parent_executions: BTreeMap<String, joined_custody::JoinedActionCustody>,
    /// Committed child mail and the serialized coordination response owner.
    joined_coordination: BTreeMap<String, joined_custody::JoinedCoordination>,
    /// Declared scope and permission inheritance keyed by child agent id.
    subagent_scope_declarations: BTreeMap<String, SubagentScopeDeclaration>,
    /// Runtime delegation lineage keyed by child agent id.
    subagent_lineage: BTreeMap<String, RuntimeSubagentLineage>,
    /// Runtime-only cleanup proofs and restore qualification owned by this service.
    /// Heap ownership keeps this cohesive capability boundary from expanding
    /// every by-value runtime/actor transition with inline map storage.
    subagent_cleanup: Box<cleanup_ownership::RuntimeSubagentCleanupState>,
    /// Reusable child ownership keyed by MMP agent id.
    persistent_subagents: BTreeMap<String, RuntimePersistentSubagent>,
    /// Bounded, non-authorizing ownership evidence for children fully retired this session.
    retired_persistent_subagents: BTreeMap<String, RuntimePersistentSubagent>,
    /// Resumed durable lineage whose historical parent is not live authority.
    restored_subagent_lineage: BTreeSet<String>,
    /// Live descendants fenced when their parent pane binds a different conversation.
    ///
    /// A fence preserves the child pane long enough for ordinary terminal cleanup,
    /// but prevents it from inheriting authority or routing status/results into the
    /// parent's newly bound conversation.
    fenced_subagent_descendants: BTreeMap<String, String>,
    /// Canonical active write-scope ownership registry.
    subagent_scopes: mez_agent::ScopeRegistry,
    /// Tool inventory cache keyed by pane environment signature.
    tool_discovery_cache: ToolDiscoveryCache,
    /// Project instruction files discovered for each pane.
    pane_instruction_files:
        BTreeMap<String, Vec<mez_agent::instructions::DiscoveredInstructionFile>>,
    /// Batched semantic apply-patch read state keyed by turn/action.
    apply_patch_batch_states: BTreeMap<String, RuntimeApplyPatchBatchState>,
    /// Generated apply-patch phases retained while their pre-shell hooks run.
    pending_apply_patch_phases: BTreeMap<String, RuntimePendingApplyPatchPhase>,
    /// Pane-scoped agent shell sessions and conversation bindings.
    agent_shell_store: AgentShellStore,
    /// Canonical queued, running, blocked, and terminal agent turns.
    agent_turn_ledger: AgentTurnLedger,
    /// Assembled provider context keyed by turn id.
    agent_turn_contexts: BTreeMap<String, AgentContext>,
    /// Original replay read/store ownership for each actual admitted context.
    agent_turn_history_sources:
        BTreeMap<String, std::sync::Arc<crate::runtime::control::RuntimeAgentHistorySource>>,
    /// Receiver-owned peer presentation receipts awaiting durable pane settlement.
    received_peer_message_presentations: BTreeMap<String, RuntimeReceivedPeerMessagePresentation>,
    /// One real original-root absence result awaiting a canonical receive.
    native_input_permit: Option<messages::durable::NativeInputPermit>,
    /// Pauses fresh native ownership while the actor drains a validated live layout restore.
    message_restore_pending: bool,
    /// Exact actor-owned terminal sequence, independent of native receive proofs.
    pub(in crate::runtime) terminal_layout: crate::runtime::RuntimeTerminalLayoutState,
    /// One-shot fault after real native ACK, before its scheduler handoff.
    #[cfg(test)]
    fail_next_native_ack_continuation: bool,
    /// Highest chronology sequence owned by replayed history in each active turn.
    ///
    /// Compaction refresh replaces exactly this prefix so prompt-boundary
    /// environment transitions and other task-local events remain immutable.
    agent_turn_imported_history_sequence_high_water: BTreeMap<String, u64>,
    /// Newly appended environment snapshot content keyed by owning turn id.
    ///
    /// Historical snapshots already present in replay are deliberately absent;
    /// only prompt-boundary transitions need a new durable transcript record.
    agent_turn_environment_snapshots: BTreeMap<String, String>,
    /// Frozen current environment projection keyed by owning turn id.
    ///
    /// Compaction refresh uses this prompt-boundary value rather than probing
    /// live pane state when the retained raw transcript no longer has a
    /// snapshot baseline.
    agent_turn_current_environment_snapshots: BTreeMap<String, String>,
    /// Interrupted canonical contexts awaiting one pane-local continuation.
    interrupted_agent_continuations: BTreeMap<String, RuntimeInterruptedAgentContinuation>,
    /// Terminal execution transcript groups already accepted for persistence.
    agent_persisted_execution_transcripts: BTreeSet<(String, String)>,
    /// Action execution state keyed by turn id.
    agent_turn_executions: BTreeMap<String, AgentTurnExecution>,
}

/// Immutable, bounded host status for one runtime's power-inhibition policy.
///
/// The configured policy remains distinct from the worker's desired and
/// confirmed snapshot so administration callers can distinguish user intent
/// from current turn demand and native backend reconciliation. The projection
/// contains only fixed enums and counters; opaque leases and native errors
/// remain inside the power-inhibition subsystem.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct RuntimePowerInhibitionStatus {
    /// Effective user policy applied by this runtime.
    pub(crate) configured_policy: ActiveTurnSleepInhibition,
    /// Latest desired and confirmed state published by the session worker.
    pub(crate) snapshot: PowerInhibitionSnapshot,
}

/// Test-only backend that records no host-side power state while preserving
/// controller transition semantics for runtime lifecycle regressions.
#[cfg(test)]
#[derive(Debug, Default)]
struct TestPowerInhibitionBackend;

/// No-op owned lease used by runtime lifecycle tests without host effects.
#[cfg(test)]
#[derive(Debug)]
struct TestPowerInhibitionLease;

#[cfg(test)]
impl crate::host::power_inhibition::PowerInhibitionLease for TestPowerInhibitionLease {
    fn release(&mut self) -> std::result::Result<(), String> {
        Ok(())
    }
}

#[cfg(test)]
impl crate::host::power_inhibition::PowerInhibitionBackend for TestPowerInhibitionBackend {
    fn kind(&self) -> PowerInhibitionBackendKind {
        PowerInhibitionBackendKind::Test
    }

    fn acquire(
        &mut self,
        _: crate::host::power_inhibition::PowerInhibitionResource,
    ) -> std::result::Result<Box<dyn crate::host::power_inhibition::PowerInhibitionLease>, String>
    {
        Ok(Box::new(TestPowerInhibitionLease))
    }
}

// Budgeted publications reserve their retirement slot before handing off a
// writer. Unbudgeted publications do not consume this descriptive capacity.
const MAX_BUDGET_REPLAY_PUBLICATIONS: usize = 4096;

#[derive(Debug)]
enum ReplayEpochPublicationSlot {
    Active(crate::runtime::RuntimeReplayEpochPublication),
    Retiring {
        root: (String, String),
        busy: std::sync::Arc<std::sync::atomic::AtomicBool>,
    },
}

impl ReplayEpochPublicationSlot {
    fn budget_root(&self) -> Option<&(String, String)> {
        match self {
            Self::Active(work) => work.budget_root(),
            Self::Retiring { root, busy } => busy
                .load(std::sync::atomic::Ordering::Acquire)
                .then_some(root),
        }
    }
}

/// Exact logical retirement summary, without physical producer-exit authority.
#[derive(Debug, Default)]
pub(crate) struct RuntimeAgentCompactionFailureState {
    /// Whether pending, claimed, or active compaction state existed.
    had_task: bool,
}

impl RuntimeAgentCompactionFailureState {
    /// Reports whether any compaction state was removed.
    pub(crate) fn had_task(&self) -> bool {
        self.had_task
    }
}

impl RuntimeAgentComponent {
    /// Returns the current deferred slash-command claim generation for a pane.
    pub(crate) fn agent_command_claim_generation(&self, pane_id: &str) -> u64 {
        self.agent_command_claim_generations
            .get(pane_id)
            .copied()
            .unwrap_or_default()
    }

    /// Captures pane/default mode lifetimes; retained Arc identity cannot ABA
    /// while an outstanding worker still owns its original tokens.
    pub(crate) fn native_directory_mode_epoch(
        &mut self,
        pane: &str,
    ) -> (std::sync::Arc<()>, std::sync::Arc<()>) {
        (
            self.native_directory_mode_epochs
                .entry(pane.to_string())
                .or_default()
                .clone(),
            self.native_directory_default_mode_epoch.clone(),
        )
    }

    /// Compares mode lifetimes without a saturating numeric epoch or authority
    /// from configuration text, saved labels or worker-reported mode values.
    pub(crate) fn native_directory_mode_is_current(
        &self,
        pane: &str,
        local: &std::sync::Arc<()>,
        default: &std::sync::Arc<()>,
    ) -> bool {
        self.native_directory_mode_epochs
            .get(pane)
            .is_some_and(|current| std::sync::Arc::ptr_eq(current, local))
            && std::sync::Arc::ptr_eq(&self.native_directory_default_mode_epoch, default)
    }

    pub(crate) fn retain_loop_source_work(
        &mut self,
        pane: &str,
        generation: u64,
        mut work: crate::runtime::commands::LoopSourceWork,
    ) {
        work.operation = generation;
        self.loop_source_commands.insert(pane.into(), work);
    }

    pub(crate) fn loop_source_work(
        &self,
        pane: &str,
        generation: u64,
    ) -> Option<crate::runtime::commands::LoopSourceWork> {
        self.loop_source_commands
            .get(pane)
            .filter(|work| work.operation == generation)
            .cloned()
    }

    /// Pending source admission owns a command even before a loop exists.
    pub(crate) fn loop_source_command_is_pending(&self, pane: &str) -> bool {
        self.loop_source_commands.get(pane).is_some_and(|work| {
            self.agent_command_lifecycles
                .get(pane)
                .is_some_and(|life| life.command_id == work.operation && !life.phase.is_terminal())
        })
    }

    pub(crate) fn pending_loop_source_work(
        &self,
        pane: &str,
    ) -> Option<crate::runtime::commands::LoopSourceWork> {
        self.loop_source_command_is_pending(pane)
            .then(|| self.loop_source_commands.get(pane).cloned())
            .flatten()
    }

    /// Retains acceptance inputs under the exact newly allocated command claim.
    pub(crate) fn retain_native_directory_work(
        &mut self,
        pane: &str,
        generation: u64,
        mut work: crate::runtime::commands::NativeDirectoryWork,
    ) {
        work.operation = generation;
        self.native_directory_commands
            .insert(pane.to_string(), work);
    }

    /// Returns only the requested acceptance generation, never rebasing a path.
    pub(crate) fn native_directory_work(
        &self,
        pane: &str,
        generation: u64,
    ) -> Option<crate::runtime::commands::NativeDirectoryWork> {
        self.native_directory_commands
            .get(pane)
            .filter(|work| work.operation == generation)
            .cloned()
    }

    /// Reports active navigation using the existing lifecycle's current claim.
    pub(crate) fn native_directory_command_is_pending(&self, pane: &str) -> bool {
        self.native_directory_commands
            .get(pane)
            .is_some_and(|work| {
                self.agent_command_lifecycles.get(pane).is_some_and(|life| {
                    life.command_id == work.operation
                        && life.conversation_id == work.conversation
                        && !life.phase.is_terminal()
                })
            })
    }

    /// Refuses navigation while turns or retained native/provider dependencies
    /// still use this pane, including workers whose ledger turn already settled.
    pub(crate) fn native_directory_dependencies_active(&self, pane: &str) -> bool {
        let turns = self
            .agent_turn_ledger
            .turns()
            .iter()
            .filter(|turn| turn.pane_id == pane)
            .collect::<Vec<_>>();
        let owns = |id: &String| turns.iter().any(|turn| turn.turn_id == *id);
        turns.iter().any(|turn| {
            matches!(
                turn.state,
                AgentTurnState::Queued | AgentTurnState::Running | AgentTurnState::Blocked
            )
        }) || self.native_filesystem_actions.pending_for_pane(pane)
            || self.agent_compacting_panes.contains_key(pane)
            || self.agent_remembering_panes.contains_key(pane)
            || self.pending_agent_compaction_tasks.contains_key(pane)
            || self
                .claimed_agent_compaction_tasks
                .keys()
                .any(|(owner, _)| owner == pane)
            || self
                .pending_manual_compaction_preparations
                .keys()
                .any(|(owner, _)| owner == pane)
            || self
                .pending_manual_compaction_requests
                .keys()
                .any(|(owner, _)| owner == pane)
            || self.pending_agent_provider_tasks.iter().any(owns)
            || self.claimed_agent_provider_tasks.keys().any(owns)
            || self
                .pending_native_shell_dispatches
                .keys()
                .any(|(turn, _)| owns(turn))
            || self
                .claimed_native_shell_dispatches
                .keys()
                .any(|(turn, _)| owns(turn))
            || self
                .pending_approved_external_actions
                .keys()
                .any(|(turn, _)| owns(turn))
            || self
                .claimed_approved_external_actions
                .keys()
                .any(|(turn, _)| owns(turn))
            || self.pending_agent_provider_persistence.iter().any(owns)
    }

    /// Starts one deferred slash-command claim and returns its generation.
    ///
    /// Generations only move forward, so a stale worker outcome can never be
    /// confused with a live claim for the same pane and command.
    pub(crate) fn begin_agent_command_claim(
        &mut self,
        pane_id: &str,
        conversation_id: &str,
    ) -> Result<u64> {
        self.begin_agent_command(pane_id, conversation_id, false)
    }

    /// Reserves the overlay owner from source capture through worker issuance.
    pub(in crate::runtime) fn begin_agent_prompt_overlay_claim(
        &mut self,
        pane_id: &str,
        conversation_id: &str,
    ) -> Result<u64> {
        self.begin_agent_command(pane_id, conversation_id, true)
    }

    fn begin_agent_command(
        &mut self,
        pane_id: &str,
        conversation_id: &str,
        prompt_overlay: bool,
    ) -> Result<u64> {
        if self
            .agent_command_lifecycles
            .get(pane_id)
            .is_some_and(|lifecycle| !lifecycle.phase.is_terminal())
        {
            return Err(MezError::conflict(
                "an interactive command is already active for this pane",
            ));
        }
        let generation = self
            .agent_command_claim_generation(pane_id)
            .checked_add(1)
            .ok_or_else(|| MezError::invalid_state("interactive command generation exhausted"))?;
        self.agent_command_claim_generations
            .insert(pane_id.to_string(), generation);
        self.agent_command_lifecycles.insert(
            pane_id.to_string(),
            RuntimeAgentCommandLifecycle {
                command_id: generation,
                conversation_id: conversation_id.to_string(),
                phase: RuntimeAgentCommandLifecyclePhase::Queued,
                prompt_overlay,
                prompt_claim: None,
            },
        );
        Ok(generation)
    }

    /// Claims the current queued deferred command for exactly one worker.
    pub(crate) fn claim_agent_command(
        &mut self,
        pane_id: &str,
        conversation_id: &str,
        command_id: u64,
    ) -> bool {
        let Some(lifecycle) = self.agent_command_lifecycles.get_mut(pane_id) else {
            return false;
        };
        if lifecycle.command_id != command_id
            || lifecycle.conversation_id != conversation_id
            || lifecycle.phase != RuntimeAgentCommandLifecyclePhase::Queued
        {
            return false;
        }
        lifecycle.phase = RuntimeAgentCommandLifecyclePhase::Claimed;
        true
    }

    /// Issues a decision only to the first worker of this exact prompt stage.
    pub(crate) fn issue_prompt_worker_claim(
        &mut self,
        pane: &str,
        conversation: &str,
        generation: u64,
        client: &mez_core::ids::ClientId,
        policy: crate::runtime::service_state::RuntimePromptWorkerEpoch,
        history: Option<crate::runtime::service_state::RuntimePromptWorkerEpoch>,
    ) -> Option<crate::runtime::service_state::RuntimePromptWorkerClaim> {
        let lifecycle = self.agent_command_lifecycles.get_mut(pane)?;
        if lifecycle.command_id != generation
            || lifecycle.conversation_id != conversation
            || lifecycle.phase != RuntimeAgentCommandLifecyclePhase::Claimed
            || lifecycle.prompt_claim.is_some()
        {
            return None;
        }
        let claim = crate::runtime::service_state::RuntimePromptWorkerClaim::new(policy, history);
        lifecycle.prompt_claim = Some((client.clone(), claim.clone()));
        Some(claim)
    }

    /// The actor can return a live service without a supervisor transition.
    /// Its issued callbacks can no longer reach that service after ingress closes.
    pub(in crate::runtime) fn cancel_issued_prompt_workers(&mut self) {
        let owners = self
            .agent_command_lifecycles
            .iter()
            .filter_map(|(pane, owner)| {
                owner.prompt_claim.as_ref().map(|_| {
                    (
                        pane.clone(),
                        owner.conversation_id.clone(),
                        owner.command_id,
                    )
                })
            })
            .collect::<Vec<_>>();
        for (pane, conversation, generation) in owners {
            self.cancel_matching_agent_command(&pane, &conversation, generation);
        }
    }

    /// Revokes in-flight decisions before the submitting client detaches.
    pub(crate) fn revoke_prompt_workers_for_client(&self, client: &mez_core::ids::ClientId) {
        for owner in self.agent_command_lifecycles.values() {
            if let Some((submitter, claim)) = owner.prompt_claim.as_ref()
                && submitter == client
            {
                claim.revoke();
            }
        }
    }

    /// A queued overlay still owns its captured source even before it has a
    /// worker claim. Cancel only if the changed binding affects that owner.
    fn cancel_queued_prompt_overlay_for_frozen_replay_change(
        &mut self,
        pane: &str,
        replacement: Option<&crate::runtime::control::RuntimeFrozenReplayHistory>,
    ) -> bool {
        let Some(owner) = self.agent_command_lifecycles.get(pane) else {
            return false;
        };
        let affects_owner = |source: &crate::runtime::control::RuntimeFrozenReplayHistory| {
            source.conversation().as_str() == owner.conversation_id
        };
        if !owner.prompt_overlay
            || owner.phase != RuntimeAgentCommandLifecyclePhase::Queued
            || !(self
                .frozen_replay_bindings
                .get(pane)
                .is_some_and(affects_owner)
                || replacement.is_some_and(affects_owner))
        {
            return false;
        }
        let conversation = owner.conversation_id.clone();
        self.cancel_matching_agent_command(pane, &conversation, owner.command_id)
    }

    /// Prevents an issued preparation from authorizing effects for an old pane
    /// source. The original command still owns its terminal callback.
    pub(crate) fn revoke_prompt_worker_for_pane(&self, pane: &str) {
        if let Some((_, claim)) = self
            .agent_command_lifecycles
            .get(pane)
            .and_then(|owner| owner.prompt_claim.as_ref())
        {
            claim.revoke();
        }
    }

    /// Direct service fixtures have no issued worker; production callbacks
    /// must consume a decision made by the original worker.
    pub(crate) fn consume_prompt_worker_decision(
        &self,
        pane: &str,
        receipt: Option<&crate::runtime::service_state::RuntimePromptWorkerReceipt>,
    ) -> bool {
        self.agent_command_lifecycles
            .get(pane)
            .is_some_and(|owner| match (owner.prompt_claim.as_ref(), receipt) {
                (Some((_, claim)), Some(receipt)) => claim.consume(receipt),
                (None, None) => cfg!(test),
                _ => false,
            })
    }

    /// Reports whether an exact unissued command still owns its queue entry.
    pub(crate) fn agent_command_is_queued(
        &self,
        pane_id: &str,
        conversation_id: &str,
        command_id: u64,
    ) -> bool {
        self.agent_command_lifecycles
            .get(pane_id)
            .is_some_and(|lifecycle| {
                lifecycle.command_id == command_id
                    && lifecycle.conversation_id == conversation_id
                    && lifecycle.phase == RuntimeAgentCommandLifecyclePhase::Queued
            })
    }

    /// Reports whether one exact deferred command is currently worker-owned.
    pub(crate) fn agent_command_is_claimed(
        &self,
        pane_id: &str,
        conversation_id: &str,
        command_id: u64,
    ) -> bool {
        self.agent_command_lifecycles
            .get(pane_id)
            .is_some_and(|lifecycle| {
                lifecycle.command_id == command_id
                    && lifecycle.conversation_id == conversation_id
                    && lifecycle.phase == RuntimeAgentCommandLifecyclePhase::Claimed
            })
    }

    pub(crate) fn agent_command_is_cancelled(
        &self,
        pane: &str,
        conversation: &str,
        command: u64,
    ) -> bool {
        self.agent_command_lifecycles
            .get(pane)
            .is_some_and(|lifecycle| {
                lifecycle.command_id == command
                    && lifecycle.conversation_id == conversation
                    && lifecycle.phase == RuntimeAgentCommandLifecyclePhase::Cancelled
            })
    }

    /// Reports whether one pane currently owns a non-terminal deferred command.
    pub(crate) fn agent_command_is_active(&self, pane_id: &str) -> bool {
        self.agent_command_lifecycles
            .get(pane_id)
            .is_some_and(|lifecycle| !lifecycle.phase.is_terminal())
    }

    /// Records one terminal phase for the current claimed command.
    pub(crate) fn settle_agent_command(
        &mut self,
        pane_id: &str,
        conversation_id: &str,
        command_id: u64,
        phase: RuntimeAgentCommandLifecyclePhase,
    ) -> bool {
        if !phase.is_terminal() {
            return false;
        }
        let Some(lifecycle) = self.agent_command_lifecycles.get_mut(pane_id) else {
            return false;
        };
        if lifecycle.command_id != command_id
            || lifecycle.conversation_id != conversation_id
            || lifecycle.phase != RuntimeAgentCommandLifecyclePhase::Claimed
        {
            return false;
        }
        lifecycle.phase = phase;
        if let Some((_, claim)) = lifecycle.prompt_claim.take() {
            claim.revoke();
        }
        self.native_directory_commands.remove(pane_id);
        self.loop_source_commands.remove(pane_id);
        self.finish_deferred_steering_command(pane_id, conversation_id, command_id, phase);
        true
    }

    /// Retains one acceptance snapshot, replacing obsolete inputs for that pane.
    pub(crate) fn retain_status_report(
        &mut self,
        pane: &str,
        generation: u64,
        report: crate::runtime::commands::RuntimeStatusReportWork,
    ) {
        self.pending_status_reports
            .retain(|(owner, _), _| owner != pane);
        self.pending_status_reports
            .insert((pane.to_string(), generation), report);
    }

    /// Discards earlier queued terminal snapshots superseded inside a sequence.
    /// Claimed workers and other clients' reports are never cancelled here.
    pub(crate) fn cancel_pending_terminal_status_for_client(
        &mut self,
        client: &mez_core::ids::ClientId,
    ) {
        let pending = self
            .pending_status_reports
            .iter()
            .filter(|(_, report)| report.terminal && report.client == *client)
            .map(|((pane, generation), report)| (pane.clone(), *generation, report.command_owner()))
            .collect::<Vec<_>>();
        for (pane, generation, conversation) in pending {
            self.cancel_matching_agent_command(&pane, &conversation, generation);
            self.pending_status_reports.remove(&(pane, generation));
        }
    }

    /// Binds queued snapshots to their caller's exact waiting pager identity.
    pub(crate) fn bind_terminal_status_overlay(
        &mut self,
        client: &mez_core::ids::ClientId,
        pane: &str,
        overlay_generation: u32,
    ) {
        for report in self.pending_status_reports.values_mut() {
            if report.terminal && report.client == *client && report.pane == pane {
                report.terminal_overlay_generation = Some(overlay_generation);
            }
        }
    }

    /// Consumes the exact snapshot associated with a deferred status claim.
    pub(crate) fn take_status_report(
        &mut self,
        pane: &str,
        generation: u64,
    ) -> Option<crate::runtime::commands::RuntimeStatusReportWork> {
        self.pending_status_reports
            .remove(&(pane.to_string(), generation))
    }

    /// Cancels any non-terminal command whose pane has been removed.
    pub(crate) fn cancel_agent_command(&mut self, pane_id: &str) -> bool {
        self.native_directory_commands.remove(pane_id);
        self.loop_source_commands.remove(pane_id);
        self.pending_status_reports
            .retain(|(pane, _), _| pane != pane_id);
        let Some(lifecycle) = self.agent_command_lifecycles.get_mut(pane_id) else {
            return false;
        };
        if lifecycle.phase.is_terminal() {
            return false;
        }
        if let Some((_, claim)) = lifecycle.prompt_claim.take() {
            claim.revoke();
        }
        lifecycle.phase = RuntimeAgentCommandLifecyclePhase::Cancelled;
        let conversation = lifecycle.conversation_id.clone();
        let command = lifecycle.command_id;
        self.finish_deferred_steering_command(
            pane_id,
            &conversation,
            command,
            RuntimeAgentCommandLifecyclePhase::Cancelled,
        );
        true
    }

    /// Cancels one exact deferred command without disturbing a newer owner.
    pub(crate) fn cancel_matching_agent_command(
        &mut self,
        pane_id: &str,
        conversation_id: &str,
        command_id: u64,
    ) -> bool {
        let matches = self
            .agent_command_lifecycles
            .get(pane_id)
            .is_some_and(|lifecycle| {
                lifecycle.command_id == command_id && lifecycle.conversation_id == conversation_id
            });
        if matches
            && let Some(lifecycle) = self.agent_command_lifecycles.get_mut(pane_id)
            && !lifecycle.phase.is_terminal()
        {
            self.pending_status_reports
                .remove(&(pane_id.to_string(), command_id));
            if let Some((_, claim)) = lifecycle.prompt_claim.take() {
                claim.revoke();
            }
            lifecycle.phase = RuntimeAgentCommandLifecyclePhase::Cancelled;
            self.native_directory_commands.remove(pane_id);
            self.loop_source_commands.remove(pane_id);
            self.finish_deferred_steering_command(
                pane_id,
                conversation_id,
                command_id,
                RuntimeAgentCommandLifecyclePhase::Cancelled,
            );
            return true;
        }
        false
    }

    /// Cancels every deferred command during terminal runtime shutdown.
    pub(crate) fn cancel_all_agent_commands(&mut self) -> usize {
        self.native_directory_commands.clear();
        self.loop_source_commands.clear();
        self.pending_status_reports.clear();
        let mut count = 0usize;
        for lifecycle in self.agent_command_lifecycles.values_mut() {
            if !lifecycle.phase.is_terminal() {
                if let Some((_, claim)) = lifecycle.prompt_claim.take() {
                    claim.revoke();
                }
                lifecycle.phase = RuntimeAgentCommandLifecyclePhase::Cancelled;
                count = count.saturating_add(1);
            }
        }
        let owners = self
            .pending_deferred_steering
            .keys()
            .cloned()
            .collect::<Vec<_>>();
        for (pane, conversation, command) in owners {
            self.finish_deferred_steering_command(
                &pane,
                &conversation,
                command,
                RuntimeAgentCommandLifecyclePhase::Cancelled,
            );
        }
        let queued = std::mem::take(&mut self.agent_compaction_steering);
        for (pane, entries) in queued {
            self.settle_compaction_steering_entries(&pane, entries);
        }
        count
    }

    /// Returns one pane's retained deferred-command phase for focused tests.
    #[cfg(test)]
    pub(crate) fn agent_command_lifecycle_phase_for_tests(
        &self,
        pane_id: &str,
    ) -> Option<RuntimeAgentCommandLifecyclePhase> {
        self.agent_command_lifecycles
            .get(pane_id)
            .map(|lifecycle| lifecycle.phase)
    }

    /// Builds agent ownership with configured provider-selection defaults.
    pub(crate) fn with_settings(
        agent_routing: bool,
        agent_auto_sizing: RuntimeAutoSizingConfig,
        agent_compaction_raw_retention_percent: usize,
        agent_loop_limit: usize,
        agent_peer_message_loop_limit: usize,
        agent_action_failure_retry_limit: usize,
        agent_turn_timeout_ms: u64,
    ) -> Self {
        Self {
            agent_routing,
            agent_enabled_actions: Box::new(mez_agent::AllowedActionSet::all_enabled()),
            agent_auto_sizing,
            agent_compaction_raw_retention_percent,
            agent_loop_limit,
            agent_peer_message_loop_limit,
            agent_action_failure_retry_limit,
            agent_maap_repair_attempt_limit: mez_agent::DEFAULT_MAAP_REPAIR_ATTEMPT_LIMIT,
            agent_turn_timeout_ms,
            agent_native_shell_timeout_ms: mez_agent::DEFAULT_NATIVE_SHELL_TIMEOUT_MS,
            max_subagent_panes_per_window: DEFAULT_MAX_SUBAGENT_PANES_PER_WINDOW,
            max_root_subagents: DEFAULT_MAX_ROOT_SUBAGENTS,
            max_subagents_per_subagent: DEFAULT_MAX_SUBAGENTS_PER_SUBAGENT,
            max_subagent_depth: DEFAULT_MAX_SUBAGENT_DEPTH,
            subagent_wait_policy: DEFAULT_SUBAGENT_WAIT_POLICY,
            ..Self::default()
        }
    }
}

/// Captures all authority state that `/resume` may replace for one agent.
#[derive(Clone)]
pub(crate) struct RuntimeSubagentAuthoritySnapshot {
    lineage: Option<RuntimeSubagentLineage>,
    persistent: BTreeMap<String, RuntimePersistentSubagent>,
    retired_persistent: BTreeMap<String, RuntimePersistentSubagent>,
    cleanup_ownership: Option<cleanup_ownership::RuntimeSubagentCleanupOwnership>,
    pending_cleanup_restore: BTreeMap<String, cleanup_ownership::PendingCleanupRestore>,
    descendant_fence: Option<String>,
    restored_lineage: bool,
    scope_declaration: Option<SubagentScopeDeclaration>,
    scope_registry: mez_agent::ScopeRegistry,
    interrupted_redirection: Option<RuntimeInterruptedSubagentRedirection>,
}

impl RuntimeSessionService {
    /// Returns the discovered tool inventory for one environment signature.
    pub(crate) fn agent_tool_inventory(
        &self,
        signature: &EnvironmentSignature,
    ) -> Option<&ToolInventory> {
        self.agent.tool_discovery_cache.get(signature)
    }

    /// Records a discovered tool inventory for one environment signature.
    pub(crate) fn record_agent_tool_inventory(
        &mut self,
        signature: EnvironmentSignature,
        inventory: ToolInventory,
    ) {
        self.agent.tool_discovery_cache.record(signature, inventory);
    }

    /// Returns cwd-qualified native discovery or the observed pane-root cache.
    /// A native adoption and its loop work retain their immutable snapshot;
    /// later root bootstrap publication/teardown cannot overwrite that source.
    pub(crate) fn pane_agent_instruction_files(
        &self,
        pane_id: &str,
    ) -> Option<&[mez_agent::instructions::DiscoveredInstructionFile]> {
        if let Some(snapshot) = self.native_agent_directory_snapshot(pane_id) {
            // A native adoption owns its discovery, even an explicit empty
            // result. Unknown discovery never borrows pane-root cache data.
            return snapshot.instruction_files();
        }
        self.agent
            .pane_instruction_files
            .get(pane_id)
            .map(Vec::as_slice)
    }

    /// Replaces observed pane-root discovery. Native adoption snapshots are
    /// separate immutable data and cannot be changed by this publication.
    pub(crate) fn set_pane_agent_instruction_files(
        &mut self,
        pane_id: impl Into<String>,
        files: Vec<mez_agent::instructions::DiscoveredInstructionFile>,
    ) {
        self.agent
            .pane_instruction_files
            .insert(pane_id.into(), files);
    }

    /// Clears pane-scoped instruction discovery during pane teardown.
    pub(crate) fn clear_pane_agent_instruction_files(&mut self, pane_id: &str) {
        self.agent.pane_instruction_files.remove(pane_id);
    }

    /// Returns runtime lineage metadata for one child agent.
    pub(crate) fn subagent_lineage(&self, agent_id: &str) -> Option<&RuntimeSubagentLineage> {
        self.agent.subagent_lineage.get(agent_id)
    }

    /// Returns reusable-agent ownership for one child.
    pub(crate) fn persistent_subagent(&self, agent_id: &str) -> Option<&RuntimePersistentSubagent> {
        self.agent.persistent_subagents.get(agent_id)
    }

    /// Records one reusable child after its durable and MMP setup succeeds.
    pub(crate) fn set_persistent_subagent(
        &mut self,
        agent_id: impl Into<String>,
        persistent: RuntimePersistentSubagent,
    ) {
        let agent_id = agent_id.into();
        // A new child generation must never inherit a prior generation's
        // completed-close evidence, even if a runtime identity is reused.
        self.agent.retired_persistent_subagents.remove(&agent_id);
        self.agent.persistent_subagents.insert(agent_id, persistent);
    }

    /// Returns same-session ownership evidence for a fully retired persistent child.
    pub(crate) fn retired_persistent_subagent(
        &self,
        agent_id: &str,
    ) -> Option<&RuntimePersistentSubagent> {
        self.agent.retired_persistent_subagents.get(agent_id)
    }

    /// Forgets completed-close evidence when a pane identity is live again.
    pub(crate) fn clear_retired_persistent_subagent(&mut self, agent_id: &str) {
        self.agent.retired_persistent_subagents.remove(agent_id);
    }

    /// Revokes this occupant's persistent metadata after an independent child
    /// conversation replacement. Outgoing original-parent cleanup obligations
    /// are fenced separately; neither history nor a later matching CID can
    /// restore this incoming lifecycle ownership.
    pub(crate) fn retire_persistent_subagent_binding(&mut self, agent_id: &str) {
        self.agent.persistent_subagents.remove(agent_id);
        self.agent.retired_persistent_subagents.remove(agent_id);
    }

    /// Revokes bounded completed-close evidence when its original parent's
    /// runtime binding is independently replaced. Returning to the same saved
    /// conversation id must not resurrect an earlier incarnation's evidence.
    pub(crate) fn retire_persistent_close_evidence_for_parent(&mut self, agent_id: &str) {
        self.agent
            .retired_persistent_subagents
            .retain(|_, retired| retired.parent_agent_id != agent_id);
    }

    /// Revokes explicit close authority, not original cleanup metadata, after
    /// independent parent replacement. The negative-only marker survives owned
    /// native/loop migrations and is rolled back with the existing record. It
    /// cannot mint a capability or erase the original fenced cleanup obligation.
    pub(crate) fn revoke_persistent_close_for_parent(&mut self, agent_id: &str) {
        self.retire_persistent_close_evidence_for_parent(agent_id);
        for persistent in self.agent.persistent_subagents.values_mut() {
            if persistent.parent_agent_id == agent_id {
                persistent.close_authority_revoked = true;
            }
        }
    }

    /// Retains bounded ownership evidence after a persistent child's teardown completes.
    pub(crate) fn remember_retired_persistent_subagent(
        &mut self,
        agent_id: &str,
        persistent: RuntimePersistentSubagent,
    ) {
        // Teardown clears runtime fences before publication. Retain this
        // negative witness in the cloned original metadata so cleanup cannot
        // launder revoked ownership into a completed-close no-op.
        if persistent.close_authority_revoked {
            return;
        }
        self.agent
            .retired_persistent_subagents
            .insert(agent_id.to_string(), persistent);
        while self.agent.retired_persistent_subagents.len() > RETIRED_PERSISTENT_SUBAGENT_LIMIT {
            let _ = self.agent.retired_persistent_subagents.pop_first();
        }
    }

    /// Records runtime lineage metadata for one child agent.
    pub(crate) fn set_subagent_lineage(
        &mut self,
        agent_id: impl Into<String>,
        lineage: RuntimeSubagentLineage,
    ) {
        let agent_id = agent_id.into();
        // A newly established child lineage supersedes any retired generation
        // that happened to use the same pane-derived runtime identity.
        self.agent.retired_persistent_subagents.remove(&agent_id);
        self.agent.restored_subagent_lineage.remove(&agent_id);
        self.agent.subagent_cleanup.ownership.remove(&agent_id);
        self.retire_pending_cleanup_restore_for_agent(&agent_id);
        self.agent.fenced_subagent_descendants.remove(&agent_id);
        self.agent.subagent_lineage.insert(agent_id, lineage);
    }

    /// Restores durable delegation structure without reviving historical parent authority.
    pub(crate) fn set_restored_subagent_lineage(
        &mut self,
        agent_id: impl Into<String>,
        lineage: RuntimeSubagentLineage,
    ) {
        let agent_id = agent_id.into();
        // Restored lineage represents a current identity, not a completed
        // closure from an earlier generation that reused this agent id.
        self.retire_persistent_subagent_binding(&agent_id);
        self.agent.subagent_cleanup.ownership.remove(&agent_id);
        self.retire_pending_cleanup_restore_for_agent(&agent_id);
        self.agent.fenced_subagent_descendants.remove(&agent_id);
        self.agent.subagent_scope_declarations.remove(&agent_id);
        self.agent.subagent_scopes.unregister(&agent_id);
        self.agent
            .restored_subagent_lineage
            .insert(agent_id.clone());
        self.agent.subagent_lineage.insert(agent_id, lineage);
    }

    /// Reports whether an agent's lineage parent is a live authority edge.
    pub(crate) fn subagent_lineage_has_live_parent_authority(&self, agent_id: &str) -> bool {
        self.agent.subagent_lineage.contains_key(agent_id)
            && !self.agent.restored_subagent_lineage.contains(agent_id)
            && !self
                .agent
                .fenced_subagent_descendants
                .contains_key(agent_id)
    }

    /// Fences every live descendant of a parent before its pane conversation is replaced.
    ///
    /// The returned snapshot is sufficient to restore all prior descendant relationships
    /// if the surrounding `/resume` transaction fails after this point.
    pub(crate) fn fence_subagent_descendants_for_parent_conversation(
        &mut self,
        parent_agent_id: &str,
        parent_conversation_id: &str,
    ) -> BTreeMap<String, Option<String>> {
        let descendants = self
            .subagent_cleanup_descendant_agent_ids(parent_agent_id, Some(parent_conversation_id));
        let mut previous = BTreeMap::new();
        for agent_id in descendants {
            previous.insert(
                agent_id.clone(),
                self.agent
                    .fenced_subagent_descendants
                    .get(&agent_id)
                    .cloned(),
            );
            self.agent
                .fenced_subagent_descendants
                .entry(agent_id)
                .or_insert_with(|| parent_conversation_id.to_string());
        }
        previous
    }

    /// Restores descendant fences captured before a failed parent conversation replacement.
    pub(crate) fn restore_subagent_descendant_fences(
        &mut self,
        snapshot: BTreeMap<String, Option<String>>,
    ) {
        for (agent_id, previous) in snapshot {
            if let Some(conversation_id) = previous {
                self.agent
                    .fenced_subagent_descendants
                    .insert(agent_id, conversation_id);
            } else {
                self.agent.fenced_subagent_descendants.remove(&agent_id);
            }
        }
    }

    /// Reports whether a child was fenced when its parent replaced a conversation.
    pub(crate) fn subagent_descendant_is_fenced(&self, agent_id: &str) -> bool {
        self.agent
            .fenced_subagent_descendants
            .contains_key(agent_id)
    }

    /// Counts direct active children of one parent agent.
    pub(crate) fn active_direct_subagent_count_for(&self, parent_agent_id: &str) -> usize {
        self.agent
            .subagent_lineage
            .iter()
            .filter(|(agent_id, lineage)| {
                lineage.parent_agent_id == parent_agent_id
                    && !self.agent.restored_subagent_lineage.contains(*agent_id)
                    && !self
                        .agent
                        .fenced_subagent_descendants
                        .contains_key(*agent_id)
            })
            .count()
    }

    /// Returns non-empty active subagent display names.
    pub(crate) fn active_subagent_display_names(&self) -> Vec<String> {
        self.agent
            .subagent_lineage
            .values()
            .filter(|lineage| !lineage.display_name.trim().is_empty())
            .map(|lineage| lineage.display_name.clone())
            .chain(self.agent.primary_agent_names.values().cloned())
            .collect()
    }

    /// Returns one inherited subagent scope declaration.
    pub(crate) fn subagent_scope_declaration(
        &self,
        agent_id: &str,
    ) -> Option<SubagentScopeDeclaration> {
        if self.subagent_descendant_is_fenced(agent_id) {
            return None;
        }
        self.agent
            .subagent_scope_declarations
            .get(agent_id)
            .cloned()
    }

    /// Records one inherited subagent scope declaration.
    pub(crate) fn set_subagent_scope_declaration(
        &mut self,
        agent_id: impl Into<String>,
        declaration: SubagentScopeDeclaration,
    ) {
        self.agent
            .subagent_scope_declarations
            .insert(agent_id.into(), declaration);
    }

    /// Restores one live persistent child's narrowed scope ownership.
    pub(crate) fn restore_persistent_subagent_scope(
        &mut self,
        agent_id: &str,
        declaration: SubagentScopeDeclaration,
    ) -> Result<()> {
        self.agent.subagent_scopes.register(
            agent_id,
            declaration.cooperation_mode,
            &declaration.write_scopes,
            None,
        )?;
        self.set_subagent_scope_declaration(agent_id.to_string(), declaration);
        Ok(())
    }

    /// Reports whether an agent has lineage, declarations, or active scopes.
    pub(crate) fn has_subagent_authority_state(&self, agent_id: &str) -> bool {
        self.agent.subagent_lineage.contains_key(agent_id)
            || self
                .agent
                .subagent_scope_declarations
                .contains_key(agent_id)
            || !self
                .agent
                .subagent_scopes
                .active_write_scopes_for(agent_id)
                .is_empty()
    }

    /// Removes lineage, declarations, and active scopes for one agent.
    pub(crate) fn remove_subagent_authority_state(&mut self, agent_id: &str) {
        self.agent
            .pending_interrupted_subagent_redirections
            .remove(agent_id);
        self.agent.subagent_lineage.remove(agent_id);
        self.agent.persistent_subagents.remove(agent_id);
        self.agent.subagent_cleanup.ownership.remove(agent_id);
        self.retire_pending_cleanup_restore_for_agent(agent_id);
        self.agent.restored_subagent_lineage.remove(agent_id);
        self.agent.fenced_subagent_descendants.remove(agent_id);
        self.agent.subagent_scope_declarations.remove(agent_id);
        self.agent.subagent_scopes.unregister(agent_id);
    }

    /// Captures all authority state that `/resume` may replace for one agent.
    pub(crate) fn snapshot_subagent_authority_state(
        &self,
        agent_id: &str,
    ) -> RuntimeSubagentAuthoritySnapshot {
        RuntimeSubagentAuthoritySnapshot {
            lineage: self.subagent_lineage(agent_id).cloned(),
            persistent: self.agent.persistent_subagents.clone(),
            retired_persistent: self.agent.retired_persistent_subagents.clone(),
            cleanup_ownership: self.agent.subagent_cleanup.ownership.get(agent_id).cloned(),
            pending_cleanup_restore: self.agent.subagent_cleanup.pending_restore.clone(),
            descendant_fence: self
                .agent
                .fenced_subagent_descendants
                .get(agent_id)
                .cloned(),
            restored_lineage: self.agent.restored_subagent_lineage.contains(agent_id),
            scope_declaration: self.subagent_scope_declaration(agent_id),
            scope_registry: self.agent.subagent_scopes.clone(),
            interrupted_redirection: self
                .agent
                .pending_interrupted_subagent_redirections
                .get(agent_id)
                .cloned(),
        }
    }

    /// Restores all authority state captured before a failed `/resume` attempt.
    pub(crate) fn restore_subagent_authority_state(
        &mut self,
        agent_id: &str,
        snapshot: RuntimeSubagentAuthoritySnapshot,
    ) {
        self.remove_subagent_authority_state(agent_id);
        self.agent.persistent_subagents = snapshot.persistent;
        self.agent.retired_persistent_subagents = snapshot.retired_persistent;
        self.agent.subagent_scopes = snapshot.scope_registry;
        self.agent.subagent_cleanup.pending_restore = snapshot.pending_cleanup_restore;
        if let Some(ownership) = snapshot.cleanup_ownership {
            self.agent
                .subagent_cleanup
                .ownership
                .insert(agent_id.to_string(), ownership);
        }
        if let Some(fence) = snapshot.descendant_fence {
            self.agent
                .fenced_subagent_descendants
                .insert(agent_id.to_string(), fence);
        }
        if let Some(lineage) = snapshot.lineage {
            self.agent
                .subagent_lineage
                .insert(agent_id.to_string(), lineage);
        }
        if snapshot.restored_lineage {
            self.agent
                .restored_subagent_lineage
                .insert(agent_id.to_string());
        }
        if let Some(scope_declaration) = snapshot.scope_declaration {
            self.agent
                .subagent_scope_declarations
                .insert(agent_id.to_string(), scope_declaration);
        }
        if let Some(redirection) = snapshot.interrupted_redirection {
            self.agent
                .pending_interrupted_subagent_redirections
                .insert(agent_id.to_string(), redirection);
        }
    }

    /// Returns active write scopes for one agent.
    pub(crate) fn active_subagent_write_scopes_for(&self, agent_id: &str) -> Vec<ActiveWriteScope> {
        if self.subagent_descendant_is_fenced(agent_id) {
            return Vec::new();
        }
        self.agent.subagent_scopes.active_write_scopes_for(agent_id)
    }

    /// Returns the number of active subagent write scopes.
    pub(crate) fn active_subagent_write_scope_count(&self) -> usize {
        self.agent.subagent_scopes.active_write_scope_count()
    }

    /// Clears all runtime subagent authority state on session replacement.
    pub(crate) fn clear_all_subagent_authority_state(&mut self) {
        self.agent.pending_interrupted_subagent_redirections.clear();
        self.agent.subagent_lineage.clear();
        self.agent.subagent_cleanup.ownership.clear();
        self.agent.subagent_cleanup.pending_restore.clear();
        self.agent.subagent_cleanup.local_parents.clear();
        self.agent.subagent_cleanup.owned_loops.clear();
        self.agent.persistent_subagents.clear();
        self.agent.retired_persistent_subagents.clear();
        self.agent.restored_subagent_lineage.clear();
        self.agent.fenced_subagent_descendants.clear();
        self.agent.subagent_scope_declarations.clear();
        self.agent.subagent_scopes = mez_agent::ScopeRegistry::default();
    }

    /// Registers active write scopes in crate-local regression tests.
    #[cfg(test)]
    pub(crate) fn register_subagent_write_scopes_for_tests(
        &mut self,
        agent_id: &str,
        mode: CooperationMode,
        write_scopes: &[String],
        serial_lock: Option<String>,
    ) -> Result<()> {
        self.agent
            .subagent_scopes
            .register(agent_id, mode, write_scopes, serial_lock)?;
        Ok(())
    }

    /// Reports whether one child agent retains lineage in regression tests.
    #[cfg(test)]
    pub(crate) fn has_subagent_lineage(&self, agent_id: &str) -> bool {
        self.agent.subagent_lineage.contains_key(agent_id)
    }

    /// Reports whether one child agent retains a scope declaration in tests.
    #[cfg(test)]
    pub(crate) fn has_subagent_scope_declaration(&self, agent_id: &str) -> bool {
        self.agent
            .subagent_scope_declarations
            .contains_key(agent_id)
    }

    /// Returns the joined dependency for one child turn.
    pub(crate) fn joined_subagent_dependency(
        &self,
        child_turn_id: &str,
    ) -> Option<&JoinedSubagentDependency> {
        self.agent.joined_subagent_dependencies.get(child_turn_id)
    }

    /// Reports whether one child turn is joined to a parent action.
    #[cfg(test)]
    pub(crate) fn has_joined_subagent_dependency(&self, child_turn_id: &str) -> bool {
        self.agent
            .joined_subagent_dependencies
            .contains_key(child_turn_id)
    }

    /// Records one child-to-parent join dependency.
    #[cfg(test)]
    pub(crate) fn insert_joined_subagent_dependency(
        &mut self,
        child_turn_id: impl Into<String>,
        dependency: JoinedSubagentDependency,
    ) {
        self.agent
            .joined_subagent_dependencies
            .insert(child_turn_id.into(), dependency);
    }

    /// Removes joined dependencies owned by one child agent.
    pub(crate) fn remove_joined_subagent_dependencies_for_agent(&mut self, child_agent_id: &str) {
        self.agent
            .joined_subagent_dependencies
            .retain(|_, dependency| dependency.child_agent_id != child_agent_id);
        self.prune_joined_parent_execution_custody();
    }

    /// Clears all joined child dependencies on session replacement.
    pub(crate) fn clear_all_joined_subagent_dependencies(&mut self) {
        self.agent.joined_subagent_dependencies.clear();
        self.prune_joined_parent_execution_custody();
    }

    /// Returns the joined child count to crate-local regression tests.
    #[cfg(test)]
    pub(crate) fn joined_subagent_dependency_count(&self) -> usize {
        self.agent.joined_subagent_dependencies.len()
    }

    /// Marks a terminal child as already claimed by execution-aware settlement.
    #[cfg(test)]
    pub(crate) fn mark_terminal_result_claimed_for_tests(&mut self, turn_id: &str) {
        self.agent.terminal_result_dispositions.insert(
            turn_id.to_string(),
            TerminalResultDisposition::RetainedByLoop,
        );
    }

    /// Reports whether one turn is waiting for an approval decision.
    pub(crate) fn agent_turn_has_blocked_approval(&self, turn_id: &str) -> bool {
        self.agent
            .blocked_agent_approval_refs
            .values()
            .any(|approval_ref| approval_ref.turn_id == turn_id)
    }

    /// Returns pending approval ids grouped by their owning turn.
    pub(crate) fn blocked_agent_approval_ids_by_turn(&self) -> BTreeMap<String, Vec<String>> {
        let mut approval_ids_by_turn = BTreeMap::<String, Vec<String>>::new();
        for (approval_id, approval_ref) in &self.agent.blocked_agent_approval_refs {
            approval_ids_by_turn
                .entry(approval_ref.turn_id.clone())
                .or_default()
                .push(approval_id.clone());
        }
        approval_ids_by_turn
    }

    /// Reports whether one blocked approval grants an exact sandbox bypass.
    #[cfg(test)]
    pub(crate) fn blocked_approval_grants_sandbox_bypass_for_tests(
        &self,
        approval_id: &str,
    ) -> bool {
        self.agent
            .blocked_agent_approval_refs
            .get(approval_id)
            .is_some_and(|approval_ref| approval_ref.sandbox_bypass_after_approval)
    }

    /// Removes every blocked approval continuation owned by one turn.
    pub(crate) fn clear_blocked_agent_approvals_for_turn(&mut self, turn_id: &str) {
        self.agent
            .blocked_agent_approval_refs
            .retain(|_, approval_ref| approval_ref.turn_id != turn_id);
        self.agent
            .budget_pane_approvals
            .retain(|_, approval| approval.turn_id != turn_id);
    }

    /// Clears all blocked approval continuations on session replacement.
    pub(crate) fn clear_all_blocked_agent_approval_refs(&mut self) {
        self.agent.blocked_agent_approval_refs.clear();
        self.agent.budget_pane_approvals.clear();
    }

    /// Grants one exact action a single unsandboxed dispatch after approval.
    pub(crate) fn grant_sandbox_bypass_after_approval(
        &mut self,
        turn_id: impl Into<String>,
        action_id: impl Into<String>,
    ) {
        self.agent
            .sandbox_bypass_after_approval
            .insert((turn_id.into(), action_id.into()));
    }

    /// Consumes an approved sandbox bypass so it cannot authorize a replay.
    pub(crate) fn take_sandbox_bypass_after_approval(
        &mut self,
        turn_id: &str,
        action_id: &str,
    ) -> bool {
        self.agent
            .sandbox_bypass_after_approval
            .remove(&(turn_id.to_string(), action_id.to_string()))
    }

    /// Activates or reuses the exact approved bypass for one action.
    pub(crate) fn activate_sandbox_bypass_after_approval(
        &mut self,
        turn_id: &str,
        action_id: &str,
    ) -> bool {
        let identity = (turn_id.to_string(), action_id.to_string());
        if self.agent.active_sandbox_bypasses.contains(&identity) {
            return true;
        }
        if !self.take_sandbox_bypass_after_approval(turn_id, action_id) {
            return false;
        }
        self.agent.active_sandbox_bypasses.insert(identity);
        true
    }

    /// Reports whether one exact approved bypass is active during dispatch.
    pub(crate) fn sandbox_bypass_active_for_action(&self, turn_id: &str, action_id: &str) -> bool {
        self.agent
            .active_sandbox_bypasses
            .contains(&(turn_id.to_string(), action_id.to_string()))
    }

    /// Checks the exact approved fallback without moving its dispatch ownership.
    fn sandbox_bypass_approved_for_action(&self, turn_id: &str, action_id: &str) -> bool {
        self.sandbox_bypass_active_for_action(turn_id, action_id)
            || self
                .agent
                .sandbox_bypass_after_approval
                .contains(&(turn_id.to_string(), action_id.to_string()))
    }

    /// Clears any pending or active bypass for one settled action.
    pub(crate) fn clear_sandbox_bypass_for_action(&mut self, turn_id: &str, action_id: &str) {
        let identity = (turn_id.to_string(), action_id.to_string());
        self.agent.sandbox_bypass_after_approval.remove(&identity);
        self.agent.active_sandbox_bypasses.remove(&identity);
    }

    /// Returns macro and bridge child agent ids owned by one parent turn.
    ///
    /// Runtime macro and bridge sends stay ungated: only model-planned message
    /// actions are subject to message-recipient approval.
    pub(crate) fn macro_bridge_message_recipient_ids(&self, turn_id: &str) -> Vec<String> {
        self.agent
            .macro_managed_subagent_agents
            .iter()
            .filter(|(_, owner)| owner.parent_turn_id == turn_id)
            .map(|(agent_id, _)| agent_id.clone())
            .collect()
    }

    /// Reports whether one managed macro child is registered.
    #[cfg(test)]
    pub(crate) fn has_macro_managed_subagent(&self, agent_id: &str) -> bool {
        self.agent
            .macro_managed_subagent_agents
            .contains_key(agent_id)
    }

    /// Returns managed macro child ids to crate-local regression tests.
    #[cfg(test)]
    pub(crate) fn macro_managed_subagent_ids(&self) -> Vec<String> {
        self.agent
            .macro_managed_subagent_agents
            .keys()
            .cloned()
            .collect()
    }

    /// Returns one active macro run to crate-local regression tests.
    #[cfg(test)]
    pub(crate) fn macro_run_for_tests(&self, parent_turn_id: &str) -> Option<&MacroRunState> {
        self.agent.macro_runs_by_parent_turn.get(parent_turn_id)
    }

    /// Reports whether one parent macro run remains active.
    #[cfg(test)]
    pub(crate) fn has_macro_run(&self, parent_turn_id: &str) -> bool {
        self.agent
            .macro_runs_by_parent_turn
            .contains_key(parent_turn_id)
    }

    /// Reports whether one parent turn owns an active routed workflow.
    pub(crate) fn has_active_routed_workflow(&self, parent_turn_id: &str) -> bool {
        self.agent
            .routed_workflows_by_parent_turn
            .get(parent_turn_id)
            .is_some_and(|workflow| !workflow.phase.is_terminal())
    }

    /// Reports whether one routed parent is still waiting for its worker result.
    pub(crate) fn routed_workflow_waits_for_worker_result(&self, parent_turn_id: &str) -> bool {
        self.agent
            .routed_workflows_by_parent_turn
            .get(parent_turn_id)
            .is_some_and(|workflow| {
                workflow.phase
                    == mez_agent::routed_workflow::RoutedWorkflowPhase::WaitingForWorkerResult
            })
    }

    /// Returns one active routed workflow to crate-local regression tests.
    #[cfg(test)]
    pub(crate) fn routed_workflow_for_tests(
        &self,
        parent_turn_id: &str,
    ) -> Option<&RoutedWorkflowState> {
        self.agent
            .routed_workflows_by_parent_turn
            .get(parent_turn_id)
    }

    /// Injects one routed setup failure immediately after worker spawn.
    #[cfg(test)]
    pub(crate) fn fail_next_routed_worker_after_spawn_for_tests(&mut self) {
        self.agent.fail_routed_worker_after_spawn = true;
    }

    /// Injects one spawn-action failure after the child pane is allocated.
    #[cfg(test)]
    pub(crate) fn fail_next_subagent_spawn_after_allocation_for_tests(&mut self) {
        self.agent.fail_subagent_spawn_after_allocation = true;
    }

    /// Injects one spawn failure after a fork snapshot queues deferred persistence.
    #[cfg(test)]
    pub(crate) fn fail_next_subagent_spawn_after_fork_persistence_for_tests(&mut self) {
        self.agent.fail_subagent_spawn_after_fork_persistence = true;
    }

    /// Consumes the test-only post-fork-persistence spawn failure injection.
    #[cfg(test)]
    pub(crate) fn take_subagent_spawn_after_fork_persistence_failure_for_tests(&mut self) -> bool {
        std::mem::take(&mut self.agent.fail_subagent_spawn_after_fork_persistence)
    }

    /// Injects one routed child trace failure after scheduler publication.
    #[cfg(test)]
    pub(crate) fn fail_next_routed_child_enqueue_trace_for_tests(&mut self) {
        self.agent.fail_routed_child_enqueue_trace = true;
    }

    /// Injects one `/fork` setup failure after durable persistence succeeds.
    #[cfg(test)]
    pub(crate) fn fail_next_agent_fork_after_persistence_for_tests(&mut self) {
        self.agent.fail_agent_fork_after_persistence = true;
    }

    /// Consumes the test-only post-persistence `/fork` failure injection.
    #[cfg(test)]
    pub(crate) fn take_agent_fork_after_persistence_failure_for_tests(&mut self) -> bool {
        std::mem::take(&mut self.agent.fail_agent_fork_after_persistence)
    }

    /// Injects one `/resume` failure after target authority replacement.
    #[cfg(test)]
    pub(crate) fn fail_next_agent_resume_after_authority_restore_for_tests(&mut self) {
        self.agent.fail_agent_resume_after_authority_restore = true;
    }

    /// Consumes the test-only post-authority `/resume` failure injection.
    #[cfg(test)]
    pub(crate) fn take_agent_resume_after_authority_restore_failure_for_tests(&mut self) -> bool {
        std::mem::take(&mut self.agent.fail_agent_resume_after_authority_restore)
    }

    /// Injects one routed loop continuation queue failure.
    #[cfg(test)]
    pub(crate) fn fail_next_routed_loop_continuation_queue_for_tests(&mut self) {
        self.agent.fail_routed_loop_continuation_queue = true;
    }

    /// Consumes the test-only routed continuation queue failure injection.
    #[cfg(test)]
    pub(crate) fn take_routed_loop_continuation_queue_failure_for_tests(&mut self) -> bool {
        std::mem::take(&mut self.agent.fail_routed_loop_continuation_queue)
    }

    /// Injects one routed parent continuation trace failure.
    #[cfg(test)]
    pub(crate) fn fail_next_routed_parent_continuation_trace_for_tests(&mut self) {
        self.agent.fail_routed_parent_continuation_trace = true;
    }

    /// Injects one pre-commit failure for a turn carrying pending peer mail.
    #[cfg(test)]
    pub(crate) fn fail_next_peer_message_turn_commit_for_tests(&mut self) {
        self.agent.fail_next_peer_message_turn_commit = true;
    }

    /// Consumes the test-only pre-commit peer-message turn failure.
    #[cfg(test)]
    pub(crate) fn take_peer_message_turn_commit_failure_for_tests(&mut self) -> bool {
        std::mem::take(&mut self.agent.fail_next_peer_message_turn_commit)
    }

    /// Injects one recoverable receive failure immediately after context storage.
    #[cfg(test)]
    pub(crate) fn fail_next_peer_message_receive_after_context_storage_for_tests(&mut self) {
        self.agent
            .fail_next_peer_message_receive_after_context_storage = true;
    }

    /// Consumes the test-only post-context receive failure.
    #[cfg(test)]
    pub(crate) fn take_peer_message_receive_after_context_storage_failure_for_tests(
        &mut self,
    ) -> bool {
        std::mem::take(
            &mut self
                .agent
                .fail_next_peer_message_receive_after_context_storage,
        )
    }

    /// Injects one recoverable receive failure immediately after cursor advancement.
    #[cfg(test)]
    pub(crate) fn fail_next_peer_message_receive_after_cursor_advance_for_tests(&mut self) {
        self.agent
            .fail_next_peer_message_receive_after_cursor_advance = true;
    }

    /// Consumes the test-only post-cursor receive failure.
    #[cfg(test)]
    pub(crate) fn take_peer_message_receive_after_cursor_advance_failure_for_tests(
        &mut self,
    ) -> bool {
        std::mem::take(
            &mut self
                .agent
                .fail_next_peer_message_receive_after_cursor_advance,
        )
    }

    /// Injects one receiver presentation failure after a delivery is acknowledged.
    #[cfg(test)]
    pub(crate) fn fail_next_received_peer_message_presentation_for_tests(&mut self) {
        self.agent.fail_next_received_peer_message_presentation = true;
    }

    /// Leaves the real handoff receipt with its owner for one delivery sweep.
    #[cfg(test)]
    pub(crate) fn defer_next_memory_peer_handoff_settlement_for_tests(&mut self) {
        self.agent.defer_next_memory_peer_handoff_settlement = true;
    }

    /// Consumes the test-only receiver presentation failure.
    #[cfg(test)]
    pub(crate) fn take_received_peer_message_presentation_failure_for_tests(&mut self) -> bool {
        std::mem::take(&mut self.agent.fail_next_received_peer_message_presentation)
    }

    /// Injects one idle-turn failure after scheduler admission and before tracing.
    #[cfg(test)]
    pub(crate) fn fail_next_peer_message_turn_post_admission_for_tests(&mut self) {
        self.agent.fail_next_peer_message_turn_post_admission = true;
    }

    /// Consumes the test-only post-admission peer-message turn failure.
    #[cfg(test)]
    pub(crate) fn take_peer_message_turn_post_admission_failure_for_tests(&mut self) -> bool {
        std::mem::take(&mut self.agent.fail_next_peer_message_turn_post_admission)
    }

    /// Injects one scheduler-start failure after scheduler admission.
    #[cfg(test)]
    pub(crate) fn fail_next_scheduler_start_post_admission_for_tests(&mut self) {
        self.agent.fail_next_scheduler_start_post_admission = true;
    }

    /// Consumes the test-only post-admission scheduler-start failure.
    #[cfg(test)]
    pub(crate) fn take_scheduler_start_post_admission_failure_for_tests(&mut self) -> bool {
        std::mem::take(&mut self.agent.fail_next_scheduler_start_post_admission)
    }

    /// Returns the parent macro turn for one child step turn.
    #[cfg(test)]
    pub(crate) fn macro_parent_turn_for_child(&self, child_turn_id: &str) -> Option<&String> {
        self.agent.macro_run_by_child_turn.get(child_turn_id)
    }

    /// Returns the parent-agent route for one spawned child turn.
    pub(crate) fn subagent_task_parent(&self, turn_id: &str) -> Option<String> {
        self.agent.subagent_task_routes.get(turn_id).cloned()
    }

    /// Retains the exact durable context before interrupted-turn cleanup.
    pub(crate) fn retain_interrupted_agent_continuation(&mut self, turn: &AgentTurnRecord) {
        // History keeps the canonical events, not the old turn's handoff
        // obligations. Retire those pins before cloning the stopped context.
        self.retire_owned_child_completions(&turn.turn_id);
        self.retire_stopped_request_wait_sources(&turn.turn_id);
        let Some(context) = self.agent.agent_turn_contexts.get(&turn.turn_id).cloned() else {
            return;
        };
        let imported_history_sequence_high_water =
            self.agent_turn_imported_history_sequence_high_water(&turn.turn_id);
        self.agent.interrupted_agent_continuations.insert(
            turn.agent_id.clone(),
            RuntimeInterruptedAgentContinuation {
                history_source: self
                    .agent
                    .agent_turn_history_sources
                    .get(&turn.turn_id)
                    .cloned(),
                conversation_id: turn.conversation_id.clone(),
                context,
                imported_history_sequence_high_water,
            },
        );
    }

    /// Replaces fresh transcript replay with an exact interrupted chronology.
    ///
    /// `imported_history_sequence_high_water` identifies the historical prefix
    /// in the fresh context. Only task-local events assembled for the correcting
    /// prompt are appended after the retained assistant/tool chronology.
    pub(crate) fn prepare_interrupted_agent_continuation_context(
        &self,
        agent_id: &str,
        conversation_id: &str,
        fresh: AgentContext,
        imported_history_sequence_high_water: u64,
        prompt_sequence: mez_agent::ContextEventSequence,
    ) -> Result<(AgentContext, bool, u64, mez_agent::ContextEventSequence)> {
        let Some(continuation) = self
            .agent
            .interrupted_agent_continuations
            .get(agent_id)
            .filter(|continuation| continuation.conversation_id == conversation_id)
        else {
            return Ok((
                fresh,
                false,
                imported_history_sequence_high_water,
                prompt_sequence,
            ));
        };

        let mut resumed = continuation.context.clone();
        // The stopped turn may have published more source since its original
        // import. Only occurrences actually present in this checked fresh
        // history belong to the continued turn's imported prefix. Pending
        // admitted rows qualify here too; this is not a durability receipt.
        let imported = fresh
            .chronology()
            .iter()
            .filter(|event| event.sequence().get() <= imported_history_sequence_high_water)
            .map(|event| (event.record().occurrence_id(), event))
            .collect::<BTreeMap<_, _>>();
        let continued_history_high_water = resumed
            .chronology()
            .iter()
            .filter(|event| {
                event.sequence().get() > continuation.imported_history_sequence_high_water
            })
            .take_while(|event| {
                imported
                    .get(&event.record().occurrence_id())
                    .is_some_and(|source| {
                        source.block() == event.block()
                            && source.execution_group_id() == event.execution_group_id()
                            && source.provider_owner() == event.provider_owner()
                    })
            })
            .map(|event| event.sequence().get())
            .last()
            .unwrap_or(continuation.imported_history_sequence_high_water);
        if resumed.has_replay_owner() {
            // A correcting user prompt explicitly supersedes the task. Keep
            // the original prompt's bytes/record/framing instead of rewriting
            // sealed history through the legacy archival adapter.
            let suffix = fresh
                .chronology()
                .iter()
                .filter(|event| event.sequence().get() > imported_history_sequence_high_water)
                .collect::<Vec<_>>();
            let prompt = suffix
                .iter()
                .position(|event| event.sequence() == prompt_sequence)
                .ok_or_else(|| {
                    MezError::invalid_state("continued prompt event identity unavailable")
                })?;
            if suffix.iter().any(|event| {
                !matches!(
                    event.semantic_kind(),
                    mez_agent::ContextSemanticKind::TaskPrelude
                        | mez_agent::ContextSemanticKind::ReferenceEvent
                        | mez_agent::ContextSemanticKind::UserEvent
                )
            }) {
                return Err(MezError::invalid_state(
                    "fresh interrupted continuation contains unsupported task source",
                ));
            }
            let start = resumed.chronology().len();
            let records = suffix
                .iter()
                .enumerate()
                .map(|(index, event)| (index, event.record()))
                .collect::<Vec<_>>();
            let blocks = suffix.iter().map(|event| event.block().clone()).collect();
            resumed.update_replay_owner(|owner| {
                owner.replace_stable_slots(fresh.stable_slots().to_vec())?;
                owner.admit_instruction_task(blocks, &records, &[], prompt)
            })?;
            resumed.set_metadata(fresh.metadata().clone());
            let remapped_prompt = resumed.chronology()[start + prompt].sequence();
            resumed.validate_durable()?;
            return Ok((resumed, true, continued_history_high_water, remapped_prompt));
        }
        resumed.archive_active_user_prompt()?;
        resumed.replace_stable_slots(fresh.stable_slots().to_vec())?;
        resumed.set_metadata(fresh.metadata().clone());
        let mut remapped_prompt = None;
        for event in fresh
            .chronology()
            .iter()
            .filter(|event| event.sequence().get() > imported_history_sequence_high_water)
        {
            let block = event.block();
            match event.semantic_kind() {
                mez_agent::ContextSemanticKind::TaskPrelude => {
                    resumed.append_task_prelude(
                        block.source,
                        block.label.clone(),
                        block.content.clone(),
                        event.retention(),
                    )?;
                }
                mez_agent::ContextSemanticKind::ReferenceEvent => {
                    resumed.append_reference_event(
                        block.source,
                        block.label.clone(),
                        block.content.clone(),
                    )?;
                }
                mez_agent::ContextSemanticKind::UserEvent
                    if block.source == ContextSourceKind::UserInstruction
                        && block.label == "user prompt" =>
                {
                    let sequence =
                        resumed.append_user_event(block.label.clone(), block.content.clone())?;
                    if event.sequence() == prompt_sequence {
                        remapped_prompt = Some(sequence);
                    }
                }
                semantic => {
                    return Err(MezError::invalid_state(format!(
                        "fresh interrupted continuation contains unsupported {semantic:?} event `{}`",
                        block.label
                    )));
                }
            }
        }
        resumed.validate_durable()?;
        Ok((
            resumed,
            true,
            continued_history_high_water,
            remapped_prompt.ok_or_else(|| {
                MezError::invalid_state("continued prompt event identity unavailable")
            })?,
        ))
    }

    /// Consumes any prior interruption handoff after a new turn is enqueued.
    pub(crate) fn consume_interrupted_agent_continuation(&mut self, agent_id: &str) {
        self.agent.interrupted_agent_continuations.remove(agent_id);
    }

    /// Retains a child route across a user interruption boundary.
    pub(crate) fn retain_subagent_interruption_for_redirection(
        &mut self,
        turn: &AgentTurnRecord,
    ) -> bool {
        let routed_parent_turn_id = self.routed_parent_turn_id_for_child(&turn.turn_id);
        if !self.has_subagent_authority_state(&turn.agent_id)
            || self
                .agent
                .macro_managed_subagent_agents
                .contains_key(&turn.agent_id)
            || (routed_parent_turn_id.is_none()
                && self.agent.agent_loop_turns.contains_key(&turn.turn_id))
        {
            return false;
        }
        let parent_agent_id = self.subagent_task_parent(&turn.turn_id).or_else(|| {
            self.agent
                .subagent_lineage
                .get(&turn.agent_id)
                .map(|lineage| lineage.parent_agent_id.clone())
                .filter(|parent_agent_id| !parent_agent_id.is_empty())
        });
        let joined_dependency = self
            .agent
            .joined_subagent_dependencies
            .get(&turn.turn_id)
            .cloned();
        if parent_agent_id.is_none() && joined_dependency.is_none() {
            return false;
        }
        let routed_ownership = if let Some(parent_turn_id) = routed_parent_turn_id {
            let Some(model_profile) = self
                .agent
                .agent_turn_model_profiles
                .get(&turn.turn_id)
                .cloned()
            else {
                return false;
            };
            let Some(configured_model_profile_name) = self
                .agent
                .agent_turn_configured_model_profiles
                .get(&turn.turn_id)
                .cloned()
            else {
                return false;
            };
            Some(RuntimeInterruptedRoutedOwnership {
                parent_turn_id,
                model_profile,
                configured_model_profile_name,
                initial_capability: turn.initial_capability,
                interaction_kind: self
                    .agent
                    .agent_turn_interaction_kinds
                    .get(&turn.turn_id)
                    .copied(),
            })
        } else {
            None
        };
        let routed_loop_turn = routed_ownership
            .as_ref()
            .and_then(|_| self.agent.agent_loop_turns.get(&turn.turn_id).cloned());
        self.agent.pending_interrupted_subagent_redirections.insert(
            turn.agent_id.clone(),
            RuntimeInterruptedSubagentRedirection {
                interrupted_turn_id: turn.turn_id.clone(),
                conversation_id: turn.conversation_id.clone(),
                parent_agent_id,
                joined_dependency,
                routed_ownership,
                routed_loop_turn,
            },
        );
        true
    }

    /// Applies retained routed identity to a pane-local continuation before
    /// that turn is queued, preserving stale-result and capability semantics.
    pub(crate) fn prepare_interrupted_subagent_redirected_turn(
        &self,
        turn: &mut AgentTurnRecord,
    ) -> Result<Option<(String, ModelProfile)>> {
        let Some(redirection) = self
            .agent
            .pending_interrupted_subagent_redirections
            .get(&turn.agent_id)
            .filter(|redirection| redirection.conversation_id == turn.conversation_id)
        else {
            return Ok(None);
        };
        if self.joined_task_result_preparation_pending(&redirection.interrupted_turn_id) {
            return Err(MezError::conflict(
                "received joined result must settle before child redirection",
            ));
        }
        let Some(routed) = redirection.routed_ownership.as_ref() else {
            return Ok(None);
        };
        if self.routed_parent_turn_id_for_child(&redirection.interrupted_turn_id)
            != Some(routed.parent_turn_id.clone())
        {
            return Err(MezError::invalid_state(
                "interrupted routed child ownership is no longer active",
            ));
        }
        turn.parent_turn_id = Some(routed.parent_turn_id.clone());
        turn.cooperation_mode = Some("routed-worker".to_string());
        turn.model_profile = format!("routed:{}", routed.model_profile.model);
        turn.initial_capability = routed.initial_capability;
        Ok(Some((
            routed.configured_model_profile_name.clone(),
            routed.model_profile.clone(),
        )))
    }

    /// Reports whether one interrupted turn is waiting for a redirected prompt.
    pub(crate) fn interrupted_subagent_awaits_redirection(&self, turn_id: &str) -> bool {
        self.agent
            .pending_interrupted_subagent_redirections
            .values()
            .any(|redirection| redirection.interrupted_turn_id == turn_id)
    }

    /// Transfers one interrupted child route to its next pane-local user turn.
    pub(crate) fn transfer_interrupted_subagent_redirection(
        &mut self,
        agent_id: &str,
        conversation_id: &str,
        redirected_turn_id: &str,
    ) -> bool {
        let Some(redirection) = self
            .agent
            .pending_interrupted_subagent_redirections
            .get(agent_id)
            .filter(|redirection| redirection.conversation_id == conversation_id)
            .cloned()
        else {
            return false;
        };
        if self.joined_task_result_preparation_pending(&redirection.interrupted_turn_id) {
            return false;
        }
        if let Some(routed) = redirection.routed_ownership.as_ref()
            && !self.transfer_interrupted_routed_child_ownership(
                &redirection.interrupted_turn_id,
                redirected_turn_id,
                routed,
            )
        {
            return false;
        }
        self.agent
            .pending_interrupted_subagent_redirections
            .remove(agent_id);
        self.agent
            .subagent_task_routes
            .remove(&redirection.interrupted_turn_id);
        if let Some(parent_agent_id) = redirection.parent_agent_id {
            self.agent
                .subagent_task_routes
                .insert(redirected_turn_id.to_string(), parent_agent_id);
        }
        if let Some(mut dependency) = redirection.joined_dependency {
            self.transfer_joined_parent_execution_custody(
                &redirection.interrupted_turn_id,
                redirected_turn_id,
            );
            self.agent
                .joined_subagent_dependencies
                .remove(&redirection.interrupted_turn_id);
            dependency.child_turn_id = redirected_turn_id.to_string();
            self.agent
                .joined_subagent_dependencies
                .insert(redirected_turn_id.to_string(), dependency);
            // The replacement owns a new attempt, never the old question's
            // committed coordination receipt. Prune only after atomic transfer.
            self.prune_joined_parent_execution_custody();
        }
        if let Some(loop_turn) = redirection.routed_loop_turn {
            self.agent
                .agent_loop_turns
                .remove(&redirection.interrupted_turn_id);
            self.agent
                .agent_loop_turns
                .insert(redirected_turn_id.to_string(), loop_turn);
        }
        true
    }

    /// Records the parent-agent route for one spawned child turn.
    pub(crate) fn set_subagent_task_parent(
        &mut self,
        turn_id: impl Into<String>,
        parent_agent_id: impl Into<String>,
    ) {
        self.agent
            .subagent_task_routes
            .insert(turn_id.into(), parent_agent_id.into());
    }

    /// Removes the parent-agent route for one spawned child turn.
    pub(crate) fn remove_subagent_task_parent(&mut self, turn_id: &str) {
        self.agent.subagent_task_routes.remove(turn_id);
    }

    /// Removes every child-turn route owned by one parent agent.
    pub(crate) fn remove_subagent_task_routes_for_parent(&mut self, parent_agent_id: &str) {
        self.agent
            .subagent_task_routes
            .retain(|_, parent| parent != parent_agent_id);
    }

    /// Records a window as reserved for subagent panes.
    pub(crate) fn mark_subagent_window(&mut self, window_id: impl Into<String>) {
        self.agent.subagent_window_ids.insert(window_id.into());
    }

    /// Reports whether a window is reserved for subagent panes.
    pub(crate) fn is_subagent_window(&self, window_id: &str) -> bool {
        self.agent.subagent_window_ids.contains(window_id)
    }

    /// Returns all currently reserved subagent window ids.
    pub(crate) fn subagent_window_ids(&self) -> Vec<String> {
        self.agent.subagent_window_ids.iter().cloned().collect()
    }

    /// Retains only subagent windows still present in the mux session.
    pub(crate) fn retain_live_subagent_windows(&mut self, live_window_ids: &BTreeSet<String>) {
        self.agent
            .subagent_window_ids
            .retain(|window_id| live_window_ids.contains(window_id));
    }

    /// Removes one deferred terminal-pane close marker.
    pub(crate) fn clear_terminal_subagent_pane_close(&mut self, pane_id: &str) -> bool {
        self.agent
            .pending_terminal_subagent_pane_closes
            .remove(pane_id)
    }

    /// Marks one terminal subagent pane for deferred close in focused tests.
    #[cfg(test)]
    pub(crate) fn mark_terminal_subagent_pane_close_for_tests(&mut self, pane_id: &str) {
        self.agent
            .pending_terminal_subagent_pane_closes
            .insert(pane_id.to_string());
    }

    /// Reports whether one terminal subagent pane is awaiting deferred close.
    #[cfg(test)]
    pub(crate) fn has_pending_terminal_subagent_pane_close(&self, pane_id: &str) -> bool {
        self.agent
            .pending_terminal_subagent_pane_closes
            .contains(pane_id)
    }

    /// Clears all subagent routing and placement state on session replacement.
    pub(crate) fn clear_subagent_placement_state(&mut self) {
        self.agent.subagent_task_routes.clear();
        self.agent.subagent_window_ids.clear();
        self.agent.pending_terminal_subagent_pane_closes.clear();
    }

    /// Replaces all configured subagent placement and delegation limits.
    pub(crate) fn configure_subagent_policy(
        &mut self,
        max_subagent_panes_per_window: usize,
        max_root_subagents: usize,
        max_subagents_per_subagent: usize,
        max_subagent_depth: usize,
        subagent_wait_policy: SubagentWaitPolicy,
    ) {
        self.agent.max_subagent_panes_per_window = max_subagent_panes_per_window;
        self.agent.max_root_subagents = max_root_subagents;
        self.agent.max_subagents_per_subagent = max_subagents_per_subagent;
        self.agent.max_subagent_depth = max_subagent_depth;
        self.agent.subagent_wait_policy = subagent_wait_policy;
    }

    /// Returns the configured subagent pane capacity per window.
    pub(crate) fn max_subagent_panes_per_window(&self) -> usize {
        self.agent.max_subagent_panes_per_window
    }

    /// Returns the direct-subagent limit for root agents.
    pub(crate) fn max_root_subagents(&self) -> usize {
        self.agent.max_root_subagents
    }

    /// Returns the direct-subagent limit for child agents.
    pub(crate) fn max_subagents_per_subagent(&self) -> usize {
        self.agent.max_subagents_per_subagent
    }

    /// Returns the maximum nested subagent depth.
    pub(crate) fn max_subagent_depth(&self) -> usize {
        self.agent.max_subagent_depth
    }

    /// Returns whether parent turns join or detach spawned subagents.
    #[cfg(test)]
    pub(crate) fn subagent_wait_policy(&self) -> SubagentWaitPolicy {
        self.agent.subagent_wait_policy
    }

    /// Replaces the display-name allocation policy for future subagent spawns.
    pub(crate) fn set_subagent_name_mode(&mut self, mode: SubagentNameMode) {
        self.agent.subagent_name_mode = mode;
    }

    /// Returns the effective display-name allocation policy.
    pub(crate) fn subagent_name_mode(&self) -> SubagentNameMode {
        self.agent.subagent_name_mode
    }

    /// Returns a cached live model catalog for one provider.
    pub(crate) fn cached_provider_model_catalog(
        &self,
        provider_id: &str,
    ) -> Option<RuntimeModelCatalog> {
        self.agent
            .provider_model_catalog_cache
            .get(provider_id)
            .cloned()
    }

    /// Replaces the cached live model catalog for one provider.
    pub(crate) fn cache_provider_model_catalog(
        &mut self,
        provider_id: impl Into<String>,
        catalog: RuntimeModelCatalog,
    ) -> Result<()> {
        let provider_id = provider_id.into();
        self.integration
            .provider_registry_mut()
            .rematerialize_profiles_for_provider(&provider_id, Some(catalog.catalog()))
            .map_err(|error| MezError::config(error.to_string()))?;
        self.agent
            .provider_model_catalog_cache
            .insert(provider_id, catalog);
        Ok(())
    }

    /// Invalidates one provider's cached live model catalog.
    pub(crate) fn remove_cached_provider_model_catalog(&mut self, provider_id: &str) -> Result<()> {
        self.agent.provider_model_catalog_cache.remove(provider_id);
        self.integration
            .provider_registry_mut()
            .rematerialize_profiles_for_provider(provider_id, None)
            .map_err(|error| MezError::config(error.to_string()))
    }

    /// Invalidates all live model catalogs after configuration changes.
    pub(crate) fn clear_provider_model_catalog_cache(&mut self) {
        self.agent.provider_model_catalog_cache.clear();
    }

    /// Reports whether a catalog is cached in crate-local regression tests.
    #[cfg(test)]
    pub(crate) fn has_cached_provider_model_catalog(&self, provider_id: &str) -> bool {
        self.agent
            .provider_model_catalog_cache
            .contains_key(provider_id)
    }

    /// Returns cumulative token usage for one pane.
    pub(crate) fn agent_token_usage_for_pane(
        &self,
        pane_id: &str,
    ) -> BTreeMap<ModelTokenUsageKey, ModelTokenUsage> {
        self.agent
            .agent_token_usage_by_pane
            .get(pane_id)
            .cloned()
            .unwrap_or_default()
    }

    /// Clears cumulative token usage for one pane without changing conversation totals.
    pub(crate) fn reset_agent_token_usage_for_pane(&mut self, pane_id: &str) -> bool {
        let external = self.reset_external_token_usage(pane_id);
        self.reset_native_token_usage_for_pane(pane_id) || external
    }

    /// Clears only native pane counters after a durable external reset adopts.
    /// External checkpoints must keep their independently captured reset point.
    pub(crate) fn reset_native_token_usage_for_pane(&mut self, pane_id: &str) -> bool {
        self.agent.project_usage_by_pane.remove(pane_id);
        self.agent
            .agent_token_usage_by_pane
            .remove(pane_id)
            .is_some()
    }

    /// Returns cumulative token usage for one conversation.
    pub(crate) fn agent_token_usage_for_conversation(
        &self,
        conversation_id: &str,
    ) -> BTreeMap<ModelTokenUsageKey, ModelTokenUsage> {
        self.agent
            .agent_token_usage_by_conversation
            .get(conversation_id)
            .cloned()
            .unwrap_or_default()
    }

    /// Returns the latest provider quota usage for one conversation.
    #[cfg(test)]
    pub(crate) fn agent_quota_usage_for_conversation(
        &self,
        conversation_id: &str,
    ) -> &[ProviderQuotaUsage] {
        self.agent
            .agent_quota_usage_by_conversation
            .get(conversation_id)
            .map(Vec::as_slice)
            .unwrap_or_default()
    }

    /// Returns the latest concrete execution-model request sample.
    pub(crate) fn agent_latest_request_usage(
        &self,
        conversation_id: &str,
    ) -> Option<&mez_agent::LatestModelRequestUsage> {
        self.agent
            .agent_latest_request_usage_by_conversation
            .get(conversation_id)
    }

    /// Replaces the latest concrete execution-model request sample on restore.
    pub(crate) fn restore_agent_latest_request_usage(
        &mut self,
        conversation_id: &str,
        usage: Option<mez_agent::LatestModelRequestUsage>,
    ) {
        if let Some(usage) = usage {
            self.agent
                .agent_latest_request_usage_by_conversation
                .insert(conversation_id.to_string(), usage);
        } else {
            self.agent
                .agent_latest_request_usage_by_conversation
                .remove(conversation_id);
        }
    }

    /// Returns the latest immutable-context continuity comparison.
    pub(crate) fn agent_context_continuity(
        &self,
        conversation_id: &str,
    ) -> Option<&mez_agent::ContextContinuityDiagnostics> {
        self.agent
            .agent_context_continuity_by_conversation
            .get(conversation_id)
    }

    /// Records one finalized provider-bound context comparison.
    pub(crate) fn record_agent_context_continuity(
        &mut self,
        conversation_id: &str,
        diagnostics: mez_agent::ContextContinuityDiagnostics,
    ) {
        self.agent
            .agent_context_continuity_snapshot_by_conversation
            .insert(conversation_id.to_string(), diagnostics.snapshot.clone());
        self.agent
            .agent_context_continuity_by_conversation
            .insert(conversation_id.to_string(), diagnostics);
    }

    /// Aggregates non-zero token usage across all agent conversations.
    #[cfg(test)]
    pub(crate) fn total_agent_token_usage_by_model(
        &self,
    ) -> BTreeMap<ModelTokenUsageKey, ModelTokenUsage> {
        self.agent.agent_instance_token_usage_by_model.clone()
    }

    /// Rebuilds the instance aggregate after replacing restored conversation state.
    fn refresh_agent_instance_token_usage_by_model(&mut self) {
        let mut total: BTreeMap<ModelTokenUsageKey, ModelTokenUsage> = BTreeMap::new();
        for usage_by_model in self.agent.agent_token_usage_by_conversation.values() {
            for (key, usage) in usage_by_model {
                if !usage.is_zero() {
                    total.entry(key.clone()).or_default().add_assign(*usage);
                }
            }
        }
        self.agent.agent_instance_token_usage_by_model = total;
    }

    /// Replaces restored token usage for one conversation and its pane.
    pub(crate) fn replace_restored_agent_token_usage(
        &mut self,
        conversation_id: &str,
        pane_id: &str,
        usage: BTreeMap<ModelTokenUsageKey, ModelTokenUsage>,
    ) {
        if usage.is_empty() {
            self.agent
                .agent_token_usage_by_conversation
                .remove(conversation_id);
            self.agent.agent_token_usage_by_pane.remove(pane_id);
        } else {
            self.agent
                .agent_token_usage_by_conversation
                .insert(conversation_id.to_string(), usage.clone());
            self.agent
                .agent_token_usage_by_pane
                .insert(pane_id.to_string(), usage);
        }
        self.refresh_agent_instance_token_usage_by_model();
    }

    /// Replaces the token aggregate displayed for one pane without changing
    /// conversation-owned cumulative usage.
    pub(crate) fn restore_agent_token_usage_for_pane(
        &mut self,
        pane_id: &str,
        usage: BTreeMap<ModelTokenUsageKey, ModelTokenUsage>,
    ) {
        if usage.is_empty() {
            self.agent.agent_token_usage_by_pane.remove(pane_id);
        } else {
            self.agent
                .agent_token_usage_by_pane
                .insert(pane_id.to_string(), usage);
        }
    }

    /// Merges conversation metadata usage into the pane aggregate.
    pub(crate) fn merge_restored_agent_token_usage(
        &mut self,
        conversation_id: &str,
        pane_id: &str,
        usage: BTreeMap<ModelTokenUsageKey, ModelTokenUsage>,
    ) {
        if usage.is_empty() {
            self.agent
                .agent_token_usage_by_conversation
                .remove(conversation_id);
            self.refresh_agent_instance_token_usage_by_model();
            return;
        }
        self.agent
            .agent_token_usage_by_conversation
            .insert(conversation_id.to_string(), usage.clone());
        let pane_usage = self
            .agent
            .agent_token_usage_by_pane
            .entry(pane_id.to_string())
            .or_default();
        for (key, value) in usage {
            pane_usage.entry(key).or_default().add_assign(value);
        }
        self.refresh_agent_instance_token_usage_by_model();
    }

    /// Restores legacy and structured provider context usage together.
    pub(crate) fn restore_agent_context_usage(
        &mut self,
        conversation_id: &str,
        display: Option<String>,
        snapshot: Option<mez_agent::AgentContextUsageSnapshot>,
    ) {
        if let Some(display) = display {
            self.agent
                .agent_context_usage_by_conversation
                .insert(conversation_id.to_string(), display);
        } else {
            self.agent
                .agent_context_usage_by_conversation
                .remove(conversation_id);
        }
        if let Some(snapshot) = snapshot {
            self.agent
                .agent_context_usage_snapshot_by_conversation
                .insert(conversation_id.to_string(), snapshot);
            if let Some(display) = runtime_agent_provider_context_usage_display(snapshot) {
                self.agent
                    .agent_context_usage_by_conversation
                    .insert(conversation_id.to_string(), display);
            }
        } else {
            self.agent
                .agent_context_usage_snapshot_by_conversation
                .remove(conversation_id);
        }
    }

    /// Returns the display-ready context usage for one conversation.
    pub(crate) fn agent_context_usage_display(&self, conversation_id: &str) -> Option<String> {
        self.agent
            .agent_context_usage_by_conversation
            .get(conversation_id)
            .cloned()
    }

    /// Returns the structured context usage for one conversation.
    pub(crate) fn agent_context_usage_snapshot(
        &self,
        conversation_id: &str,
    ) -> Option<mez_agent::AgentContextUsageSnapshot> {
        self.agent
            .agent_context_usage_snapshot_by_conversation
            .get(conversation_id)
            .copied()
    }

    /// Reports when model-backed compaction started for one pane.
    pub(crate) fn agent_compaction_started_at(&self, pane_id: &str) -> Option<u64> {
        self.agent.agent_compacting_panes.get(pane_id).copied()
    }

    /// Reads the original exact operation clock for terminal diagnostics after
    /// logical retirement. An inactive cached clock cannot imply active work.
    pub(crate) fn agent_compaction_operation_started_at(
        &self,
        task: &RuntimeAgentCompactionTask,
    ) -> Option<u64> {
        self.agent
            .compaction_operation_starts
            .get(&task.pane_id)
            .filter(|(conversation, epoch, _)| {
                conversation == &task.conversation_id && *epoch == task.compaction_epoch
            })
            .map(|(_, _, started)| *started)
    }

    /// Reports when durable-memory generation started for one pane.
    pub(crate) fn agent_remember_started_at(&self, pane_id: &str) -> Option<u64> {
        self.agent.agent_remembering_panes.get(pane_id).copied()
    }

    /// Reports whether one pane is compacting its model context.
    pub(crate) fn agent_is_compacting(&self, pane_id: &str) -> bool {
        self.agent.agent_compacting_panes.contains_key(pane_id)
    }

    /// Returns the pane's latest compaction epoch, including settled operations.
    pub(crate) fn agent_compaction_epoch(&self, pane_id: &str) -> u64 {
        self.agent
            .agent_compaction_epochs
            .get(pane_id)
            .copied()
            .unwrap_or_default()
    }

    /// Retains one accepted user prompt until manual compaction settles.
    pub(crate) fn queue_agent_compaction_steering(
        &mut self,
        pane_id: &str,
        primary_client_id: mez_core::ids::ClientId,
        conversation_id: String,
        compaction_epoch: u64,
        prompt: String,
        display: String,
    ) -> Result<()> {
        let process = self.steering_process_binding(pane_id)?;
        let entries = self.agent.agent_compaction_steering.get(pane_id);
        let bytes = entries.map_or(0, |entries| {
            entries.iter().fold(0usize, |bytes, entry| {
                bytes
                    .saturating_add(entry.receipt.input.len())
                    .saturating_add(entry.receipt.display.len())
            })
        });
        if entries.is_some_and(|entries| entries.len() >= 128)
            || bytes
                .saturating_add(prompt.len())
                .saturating_add(display.len())
                > 1024 * 1024
        {
            return Err(MezError::invalid_state(
                "deferred steering receipt budget exhausted",
            ));
        }
        let acceptance_order = self.next_steering_acceptance_order()?;
        let occurrence = self.capture_presentation_occurrence(
            mez_core::presentation::PresentationOccurrenceBasis::LocalAcceptance,
        );
        self.agent
            .agent_compaction_steering
            .entry(pane_id.to_string())
            .or_default()
            .push(steering::Deferred {
                client: primary_client_id,
                conversation: conversation_id,
                epoch: compaction_epoch,
                receipt: steering::Receipt::deferred(
                    prompt,
                    display,
                    process,
                    acceptance_order,
                    occurrence,
                ),
            });
        self.publish_steering_recovery_checkpoint();
        self.request_steering_presentation(pane_id);
        Ok(())
    }

    /// Restores the same occurrences after a failed pre-history admission.
    pub(crate) fn restore_agent_compaction_steering(
        &mut self,
        pane_id: &str,
        entries: Vec<steering::Deferred>,
    ) {
        self.agent
            .agent_compaction_steering
            .entry(pane_id.to_string())
            .or_default()
            .extend(entries);
    }

    /// Takes prompts retained during compaction in their accepted order.
    pub(crate) fn take_agent_compaction_steering(
        &mut self,
        pane_id: &str,
    ) -> Vec<steering::Deferred> {
        self.agent.retained_steering_trust_holds.retain(|_, holds| {
            holds.remove(pane_id);
            !holds.is_empty()
        });
        self.agent
            .agent_compaction_steering
            .remove(pane_id)
            .unwrap_or_default()
    }

    /// Copies steering still owned by one conversation and compaction epoch.
    #[cfg(test)]
    pub(crate) fn agent_compaction_steering_for_candidate(
        &self,
        pane_id: &str,
        conversation_id: &str,
        compaction_epoch: u64,
    ) -> Vec<String> {
        self.agent
            .agent_compaction_steering
            .get(pane_id)
            .into_iter()
            .flatten()
            .filter(|entry| {
                entry.conversation == conversation_id && entry.epoch == compaction_epoch
            })
            .map(|entry| entry.receipt.input.clone())
            .collect()
    }

    /// Reports whether one pane is generating durable memories.
    pub(crate) fn agent_is_remembering(&self, pane_id: &str) -> bool {
        self.agent.agent_remembering_panes.contains_key(pane_id)
    }

    /// Projects only compaction owners matching the pane's current conversation.
    /// Display status does not invent an ordinary turn or authorize execution.
    pub(crate) fn runtime_compacting_pane_ids(&self) -> BTreeSet<String> {
        self.agent
            .agent_compacting_panes
            .keys()
            .filter(|pane| self.runtime_compaction_status(pane).is_some())
            .cloned()
            .collect()
    }

    /// Derives current phase from exact existing operation/task ownership. A
    /// claimed phase is a runtime lease, not proof of provider wire execution;
    /// pause details stay owned by the existing human-pause lifecycle.
    pub(crate) fn runtime_compaction_status(&self, pane: &str) -> Option<RuntimeCompactionStatus> {
        let started_at = self.agent_compaction_started_at(pane)?;
        let (generation, conversation) = self.agent.agent_compaction_task_owners.get(pane)?;
        if self.agent_shell_store().get(pane)?.session_id != *conversation {
            return None;
        }
        let claimed = self
            .agent
            .claimed_agent_compaction_tasks
            .get(&(pane.to_string(), *generation))
            .map(|claim| &claim.task);
        let pending = self
            .agent
            .pending_agent_compaction_tasks
            .get(pane)
            .filter(|task| task.task_generation == *generation);
        let progress = claimed
            .or(pending)
            .and_then(|task| task.replay_source.as_ref())
            .map(|source| source.model_progress());
        let phase = if claimed.is_some() {
            progress.map_or("claimed", |progress| progress.phase)
        } else if pending.is_some() {
            "queued"
        } else {
            "preparing"
        };
        Some(RuntimeCompactionStatus {
            started_at,
            phase,
            captured_mode: self.agent.compaction_admitted_modes.get(pane).copied(),
            epoch: self.agent_compaction_epoch(pane),
            dispatch_generation: *generation,
            model_calls: progress.map_or(0, |progress| progress.model_calls),
            serial_depth: progress.map_or(0, |progress| progress.serial_depth),
            pause: self.agent_human_pause_status(pane),
        })
    }

    /// Retains one logical-operation clock independently of per-request leases.
    /// Inactive cached clocks cannot appear without current matching ownership.
    fn retain_compaction_operation_start(
        &mut self,
        pane: &str,
        conversation: &str,
        epoch: u64,
    ) -> u64 {
        let started = self
            .agent
            .compaction_operation_starts
            .get(pane)
            .filter(|(owner, recorded_epoch, _)| owner == conversation && *recorded_epoch == epoch)
            .map(|(_, _, started)| *started)
            .unwrap_or_else(|| current_unix_seconds().max(1));
        self.agent
            .compaction_operation_starts
            .insert(pane.to_string(), (conversation.to_string(), epoch, started));
        started
    }

    /// Seeds the existing logical and presentation clocks for deterministic
    /// elapsed-time tests; no production clock or mutable busy flag is added.
    #[cfg(test)]
    pub(crate) fn set_compaction_operation_start_for_tests(&mut self, pane: &str, started: u64) {
        if let Some((_, _, clock)) = self.agent.compaction_operation_starts.get_mut(pane) {
            *clock = started;
        }
        if let Some(clock) = self.agent.agent_compacting_panes.get_mut(pane) {
            *clock = started;
        }
    }

    /// Counts background model operations attached to the provided panes.
    pub(crate) fn active_agent_background_work_count(&self, pane_ids: &[String]) -> usize {
        self.agent
            .agent_compacting_panes
            .keys()
            .filter(|pane_id| pane_ids.contains(pane_id))
            .count()
            .saturating_add(
                self.agent
                    .agent_remembering_panes
                    .keys()
                    .filter(|pane_id| pane_ids.contains(pane_id))
                    .count(),
            )
    }

    /// Queues one compaction task and marks its pane active.
    pub(crate) fn queue_agent_compaction_task(&mut self, mut task: RuntimeAgentCompactionTask) {
        if task.budget_capture.is_none() {
            task.budget_capture =
                self.capture_runtime_budget_auxiliary(&task.pane_id, &task.conversation_id);
        }
        if task.source_owner.is_none() {
            let turn_id = task.resume_turn_id.as_deref();
            let history = turn_id
                .and_then(|turn_id| self.agent.agent_turn_history_sources.get(turn_id))
                .cloned();
            let store = match &history {
                Some(source) => source.store(),
                None => self.persistence.cloned_transcript_store(),
            };
            task.source_owner = Some(std::sync::Arc::new(
                crate::runtime::agent_state::RuntimeCompactionSourceOwner { store, history },
            ));
        }
        self.agent.next_agent_compaction_task_generation = self
            .agent
            .next_agent_compaction_task_generation
            .saturating_add(1)
            .max(1);
        task.task_generation = self.agent.next_agent_compaction_task_generation;
        let pane_id = task.pane_id.clone();
        self.agent.revoke_prompt_worker_for_pane(&pane_id);
        let current_epoch = self
            .agent
            .agent_compaction_epochs
            .entry(pane_id.clone())
            .or_default();
        if task.compaction_epoch == 0 {
            *current_epoch = current_epoch.saturating_add(1);
            task.compaction_epoch = *current_epoch;
        } else {
            *current_epoch = (*current_epoch).max(task.compaction_epoch);
        }
        self.revoke_compaction_claim_sends(&pane_id, task.task_generation);
        self.agent.agent_compaction_task_owners.insert(
            pane_id.clone(),
            (task.task_generation, task.conversation_id.clone()),
        );
        let started = self.retain_compaction_operation_start(
            &pane_id,
            &task.conversation_id,
            task.compaction_epoch,
        );
        self.agent
            .agent_compacting_panes
            .insert(pane_id.clone(), started);
        if let Some(source) = &task.replay_source {
            self.agent
                .compaction_admitted_modes
                .insert(pane_id.clone(), source.mode);
        }
        self.agent
            .pending_agent_compaction_tasks
            .insert(pane_id, task);
    }

    /// Enables the shared finite pool for prompt, manual compaction and loop
    /// source preparation. Registration preserves permits retained by physical reads;
    /// a replacement adapter cannot erase their occupancy. Direct synchronous
    /// callers retain their contract; this is not a user configuration.
    pub(crate) fn use_agent_source_preparation_adapter(&mut self) {
        self.agent
            .agent_source_preparation_slots
            .get_or_insert_with(|| std::sync::Arc::new(tokio::sync::Semaphore::new(8)));
    }

    /// Reports whether this service assigns source preparation to workers.
    pub(crate) fn agent_source_preparation_uses_adapter(&self) -> bool {
        self.agent.agent_source_preparation_slots.is_some()
    }

    /// The actor may wait for a slot alongside ingress, never inside a request.
    pub(crate) fn agent_source_preparation_slots(
        &self,
    ) -> Option<std::sync::Arc<tokio::sync::Semaphore>> {
        self.agent.agent_source_preparation_slots.clone()
    }

    /// Installs an explicit pre-source worker gate without changing production
    /// source decoding or introducing process-global test state.
    #[cfg(test)]
    pub(crate) fn set_manual_compaction_preparation_probe_for_tests(
        &mut self,
        started: std::sync::Arc<tokio::sync::Notify>,
        release: std::sync::Arc<tokio::sync::Notify>,
        completed: std::sync::Arc<tokio::sync::Notify>,
    ) {
        self.agent.manual_compaction_preparation_probe = Some((started, release, completed));
    }

    /// Captures the current test gate into one exact immutable work owner.
    #[cfg(test)]
    pub(crate) fn manual_compaction_preparation_probe_for_tests(
        &self,
    ) -> Option<(
        std::sync::Arc<tokio::sync::Notify>,
        std::sync::Arc<tokio::sync::Notify>,
        std::sync::Arc<tokio::sync::Notify>,
    )> {
        self.agent.manual_compaction_preparation_probe.clone()
    }

    /// Installs a deterministic immutable-request worker gate for actor tests.
    #[cfg(test)]
    pub(crate) fn set_manual_compaction_request_probe_for_tests(
        &mut self,
        started: std::sync::Arc<tokio::sync::Notify>,
        release: std::sync::Arc<tokio::sync::Notify>,
        completed: std::sync::Arc<tokio::sync::Notify>,
    ) {
        self.agent.manual_compaction_request_probe = Some((started, release, completed));
    }

    /// Captures the request gate for one exact work item without global state.
    #[cfg(test)]
    pub(crate) fn manual_compaction_request_probe_for_tests(
        &self,
    ) -> Option<(
        std::sync::Arc<tokio::sync::Notify>,
        std::sync::Arc<tokio::sync::Notify>,
        std::sync::Arc<tokio::sync::Notify>,
    )> {
        self.agent.manual_compaction_request_probe.clone()
    }

    /// Reserves finite source-worker capacity without waiting on the actor. The
    /// permit must remain with the owned work until its actual I/O ends, including
    /// after logical cancellation. Missing adapter or saturation rejects admission.
    pub(crate) fn reserve_agent_source_preparation(
        &self,
    ) -> Result<std::sync::Arc<tokio::sync::OwnedSemaphorePermit>> {
        let slots = self
            .agent
            .agent_source_preparation_slots
            .as_ref()
            .ok_or_else(|| {
                MezError::invalid_state("agent source preparation adapter unavailable")
            })?;
        slots
            .clone()
            .try_acquire_owned()
            .map(std::sync::Arc::new)
            .map_err(|_| MezError::conflict("agent source preparation capacity unavailable"))
    }

    /// Admits a logical compaction before source decoding. Generation and epoch
    /// allocation are checked before mutation; duplicate work cannot own a pane.
    pub(crate) fn queue_manual_compaction_preparation(
        &mut self,
        mut work: crate::runtime::RuntimeManualCompactionPreparation,
    ) -> Result<()> {
        if self.agent_is_compacting(&work.pane_id) {
            return Err(MezError::conflict("pane is already compacting"));
        }
        let generation = self
            .agent
            .next_agent_compaction_task_generation
            .checked_add(1)
            .ok_or_else(|| MezError::invalid_state("compaction generation exhausted"))?;
        let epoch = self
            .agent_compaction_epoch(&work.pane_id)
            .checked_add(1)
            .ok_or_else(|| MezError::invalid_state("compaction epoch exhausted"))?;
        work.task_generation = generation;
        work.compaction_epoch = epoch;
        self.agent.revoke_prompt_worker_for_pane(&work.pane_id);
        self.agent.next_agent_compaction_task_generation = generation;
        self.agent
            .agent_compaction_epochs
            .insert(work.pane_id.clone(), epoch);
        self.revoke_compaction_claim_sends(&work.pane_id, generation);
        self.agent.agent_compaction_task_owners.insert(
            work.pane_id.clone(),
            (generation, work.conversation_id.clone()),
        );
        let started =
            self.retain_compaction_operation_start(&work.pane_id, &work.conversation_id, epoch);
        self.agent
            .agent_compacting_panes
            .insert(work.pane_id.clone(), started);
        self.agent
            .compaction_admitted_modes
            .insert(work.pane_id.clone(), work.mode);
        self.agent
            .pending_manual_compaction_preparations
            .insert((work.pane_id.clone(), generation), work);
        Ok(())
    }

    /// Transfers queued preparation to exact worker ownership, never recreating
    /// it from mutable pane state. Current-generation checks fence later adoption.
    pub(crate) fn take_manual_compaction_preparations(
        &mut self,
    ) -> Vec<crate::runtime::RuntimeManualCompactionPreparation> {
        std::mem::take(&mut self.agent.pending_manual_compaction_preparations)
            .into_values()
            .collect()
    }

    /// Transfers request rendering under the existing exact owner and capacity.
    /// A cancelled source callback cannot enqueue construction for newer work.
    pub(crate) fn queue_manual_compaction_request(
        &mut self,
        work: crate::runtime::RuntimeManualCompactionRequestWork,
    ) -> Result<()> {
        if !self.agent_compaction_task_is_current(&work.owner.pane_id, work.owner.task_generation) {
            return Err(MezError::conflict(
                "manual request preparation owner became stale",
            ));
        }
        self.agent.pending_manual_compaction_requests.insert(
            (work.owner.pane_id.clone(), work.owner.task_generation),
            work,
        );
        Ok(())
    }

    /// Consumes immutable request work once without rebuilding current state.
    pub(crate) fn take_manual_compaction_requests(
        &mut self,
    ) -> Vec<crate::runtime::RuntimeManualCompactionRequestWork> {
        std::mem::take(&mut self.agent.pending_manual_compaction_requests)
            .into_values()
            .collect()
    }

    /// Returns pane ids with queued model-backed compaction work.
    pub(crate) fn pending_agent_compaction_task_ids(&self) -> Vec<String> {
        self.agent
            .pending_agent_compaction_tasks
            .iter()
            .filter(|(_, task)| task.transport_retry_delay_ms.is_none())
            .map(|(pane, _)| pane.clone())
            .collect()
    }

    /// Returns backoff only for an exact current pending auxiliary owner.
    pub(crate) fn agent_compaction_retry_delay(&self, pane: &str, generation: u64) -> Option<u64> {
        if !self.agent_compaction_task_is_current(pane, generation) {
            return None;
        }
        self.agent
            .pending_agent_compaction_tasks
            .get(pane)
            .filter(|task| task.task_generation == generation)
            .and_then(|task| task.transport_retry_delay_ms)
    }

    /// Releases one exact backoff owner. Duplicate, stopped and replaced timers
    /// cannot admit work; human pause remains enforced at worker claim time.
    pub(crate) fn release_agent_compaction_retry(&mut self, pane: &str, generation: u64) -> bool {
        if self
            .agent_compaction_retry_delay(pane, generation)
            .is_none()
        {
            return false;
        }
        if let Some(task) = self.agent.pending_agent_compaction_tasks.get_mut(pane) {
            task.transport_retry_delay_ms = None;
            return true;
        }
        false
    }

    /// Returns turns waiting for output-limit recovery compaction.
    pub(crate) fn agent_compaction_resume_ids(&self) -> Vec<String> {
        self.agent
            .pending_agent_compaction_tasks
            .values()
            .chain(
                self.agent
                    .claimed_agent_compaction_tasks
                    .values()
                    .map(|claim| &claim.task),
            )
            .filter_map(|task| task.resume_turn_id.clone())
            .collect()
    }

    /// Removes one pending compaction task for provider construction.
    pub(crate) fn take_pending_agent_compaction_task(
        &mut self,
        pane_id: &str,
    ) -> Option<RuntimeAgentCompactionTask> {
        self.agent.pending_agent_compaction_tasks.remove(pane_id)
    }

    /// Returns the generation of one pending compaction task.
    pub(crate) fn pending_agent_compaction_task_generation(&self, pane_id: &str) -> Option<u64> {
        self.agent
            .pending_agent_compaction_tasks
            .get(pane_id)
            .map(|task| task.task_generation)
    }

    /// Reports whether this exact compactor still owns the pane's slot, even
    /// when its conversation binding has changed. Used only to retire its old
    /// waiting turn; an older callback cannot retire a replacement compactor.
    pub(crate) fn agent_compaction_generation_is_current(
        &self,
        pane: &str,
        generation: u64,
    ) -> bool {
        self.agent
            .agent_compaction_task_owners
            .get(pane)
            .is_some_and(|(current, _)| *current == generation)
    }

    /// Reports whether a generation still owns the pane’s current conversation.
    pub(crate) fn agent_compaction_task_is_current(
        &self,
        pane_id: &str,
        task_generation: u64,
    ) -> bool {
        let Some((generation, conversation_id)) =
            self.agent.agent_compaction_task_owners.get(pane_id)
        else {
            return false;
        };
        *generation == task_generation
            && self
                .agent_shell_store()
                .get(pane_id)
                .is_none_or(|session| session.session_id == *conversation_id)
    }

    /// Reports whether an exact compaction generation is still claimed.
    pub(crate) fn agent_compaction_task_is_claimed(
        &self,
        pane_id: &str,
        task_generation: u64,
    ) -> bool {
        self.agent
            .claimed_agent_compaction_tasks
            .contains_key(&(pane_id.to_string(), task_generation))
    }

    /// Borrows the exact retained task during pending/backoff or claimed work.
    /// Canonical source checks need this actual allocation, not only matching
    /// generation/conversation counters. This creates no new task or authority.
    pub(crate) fn retained_agent_compaction_task(
        &self,
        pane: &str,
        generation: u64,
    ) -> Option<&RuntimeAgentCompactionTask> {
        self.agent
            .pending_agent_compaction_tasks
            .get(pane)
            .filter(|task| task.task_generation == generation)
            .or_else(|| self.claimed_agent_compaction_task(pane, generation))
    }

    pub(crate) fn claimed_agent_compaction_task(
        &self,
        pane: &str,
        generation: u64,
    ) -> Option<&RuntimeAgentCompactionTask> {
        self.agent
            .claimed_agent_compaction_tasks
            .get(&(pane.to_owned(), generation))
            .map(|claim| &claim.task)
    }

    /// Retains the original opaque publication, never a replacement from a reply.
    pub(crate) fn install_replay_epoch_publication(
        &mut self,
        work: crate::runtime::RuntimeReplayEpochPublication,
    ) -> Result<()> {
        self.reclaim_retired_replay_writers();
        let slots = &mut self.agent.replay_epoch_publications;
        if work.budget_root().is_some()
            && slots
                .values()
                .filter_map(ReplayEpochPublicationSlot::budget_root)
                .count()
                >= MAX_BUDGET_REPLAY_PUBLICATIONS
        {
            return Err(MezError::invalid_state(
                "budget replay writer capacity unavailable",
            ));
        }
        let key = (work.pane().to_owned(), work.generation());
        let std::collections::btree_map::Entry::Vacant(slot) = slots.entry(key) else {
            return Err(MezError::conflict(
                "canonical publication slot already owned",
            ));
        };
        slot.insert(ReplayEpochPublicationSlot::Active(work));
        Ok(())
    }

    pub(crate) fn replay_epoch_publication(
        &self,
        pane: &str,
        generation: u64,
    ) -> Option<crate::runtime::RuntimeReplayEpochPublication> {
        match self
            .agent
            .replay_epoch_publications
            .get(&(pane.to_owned(), generation))?
        {
            ReplayEpochPublicationSlot::Active(work) => Some(work.clone()),
            ReplayEpochPublicationSlot::Retiring { .. } => None,
        }
    }

    fn cancel_replay_epoch_publication(&mut self, pane: &str, generation: u64) {
        let key = (pane.to_owned(), generation);
        let slots = &mut self.agent.replay_epoch_publications;
        if let std::collections::btree_map::Entry::Occupied(mut slot) = slots.entry(key)
            && let ReplayEpochPublicationSlot::Active(work) = slot.get()
        {
            if let Some((root, busy)) = work.cancelled_budget_writer() {
                slot.insert(ReplayEpochPublicationSlot::Retiring { root, busy });
            } else {
                slot.remove();
            }
        }
    }

    fn reclaim_retired_replay_writers(&mut self) {
        self.agent.replay_epoch_publications.retain(|_, slot| {
            !matches!(slot, ReplayEpochPublicationSlot::Retiring { .. })
                || slot.budget_root().is_some()
        });
    }

    /// Returns the generation currently claimed by a provider worker.
    #[cfg(test)]
    pub(crate) fn claimed_agent_compaction_task_generation(&self, pane_id: &str) -> Option<u64> {
        self.agent
            .claimed_agent_compaction_tasks
            .keys()
            .filter(|(claimed_pane_id, _)| claimed_pane_id == pane_id)
            .map(|(_, generation)| *generation)
            .max()
    }

    /// Logical owner publication precedes asynchronous dispatch. Revoke older
    /// send authority without deleting its independent late-result custody.
    fn revoke_compaction_claim_sends(&self, pane: &str, generation: u64) {
        for ((claimed_pane, claimed_generation), claim) in
            &self.agent.claimed_agent_compaction_tasks
        {
            if claimed_pane == pane && *claimed_generation <= generation {
                claim.budget_fence.retire();
            }
        }
    }

    /// Records the actual claimed task and a new claim-local send fence. A
    /// delayed older claim retains only accounting, never current authority.
    pub(crate) fn claim_agent_compaction_task_state(
        &mut self,
        pane_id: impl Into<String>,
        mut task: RuntimeAgentCompactionTask,
    ) {
        if task.task_generation == 0 {
            self.agent.next_agent_compaction_task_generation = self
                .agent
                .next_agent_compaction_task_generation
                .saturating_add(1)
                .max(1);
            task.task_generation = self.agent.next_agent_compaction_task_generation;
        }
        let pane_id = pane_id.into();
        let owner_is_not_newer = self
            .agent
            .agent_compaction_task_owners
            .get(&pane_id)
            .is_none_or(|(generation, _)| *generation <= task.task_generation);
        if owner_is_not_newer {
            // Superseding logical ownership revokes send authority before the
            // old claim is eventually removed. Its late expense stays owned.
            self.revoke_compaction_claim_sends(&pane_id, task.task_generation);
            self.agent.agent_compaction_task_owners.insert(
                pane_id.clone(),
                (task.task_generation, task.conversation_id.clone()),
            );
        }
        if let Some(request) = task.request.as_ref() {
            let process = self.pane_process_identity(&task.pane_id).ok();
            self.agent
                .compaction_accounting_owners
                .entry((task.pane_id.clone(), task.task_generation))
                .or_insert_with(|| project_accounting::CompactionAccountingOwner {
                    provenance: project_accounting::AuxiliaryAccountingOwner {
                        pane: task.pane_id.clone(),
                        conversation: task.conversation_id.clone(),
                        origin: task.accounting_origin.clone(),
                        model: ModelTokenUsageKey::new(
                            &task.model_profile.provider,
                            &task.model_profile.model,
                        ),
                        process,
                        observation: crate::storage::token_usage::new_token_usage_event_id(),
                    },
                    request_agent_id: request.agent_id.clone(),
                    request_turn_id: request.turn_id.clone(),
                    checkpoint_ids: Default::default(),
                    checkpoint_usage: Default::default(),
                    delivery: None,
                    budget_root: None,
                });
        }
        let key = (task.pane_id.clone(), task.task_generation);
        if let Some(previous) = self.agent.claimed_agent_compaction_tasks.get(&key) {
            previous.budget_fence.retire();
        }
        let budget_fence = token_budget::claim_fence::AuxiliaryClaimFence::new();
        if !owner_is_not_newer {
            // A delayed older task may retain accounting, not autonomous work.
            budget_fence.retire();
        }
        self.agent.claimed_agent_compaction_tasks.insert(
            key,
            token_budget::claim_fence::CompactionClaim {
                task,
                budget_fence,
                budget_lease: None,
            },
        );
    }

    /// Revoke before removing this exact claim. Dispatch and receipt clones
    /// cannot keep send authority alive after logical retirement.
    fn take_agent_compaction_claim(
        &mut self,
        pane: &str,
        generation: u64,
    ) -> Option<RuntimeAgentCompactionTask> {
        let key = (pane.to_owned(), generation);
        if let Some(claim) = self.agent.claimed_agent_compaction_tasks.get(&key) {
            claim.budget_fence.retire();
        }
        self.agent
            .claimed_agent_compaction_tasks
            .remove(&key)
            .map(|claim| claim.task)
    }

    /// Finishes claimed compaction state and clears its pane activity marker.
    pub(crate) fn finish_agent_compaction_task(
        &mut self,
        pane_id: &str,
        task_generation: u64,
    ) -> Option<RuntimeAgentCompactionTask> {
        self.cancel_replay_epoch_publication(pane_id, task_generation);
        let task = self.take_agent_compaction_claim(pane_id, task_generation);
        task.as_ref()?;
        if self
            .agent
            .agent_compaction_task_owners
            .get(pane_id)
            .is_some_and(|(generation, _)| *generation == task_generation)
        {
            self.agent.agent_compaction_task_owners.remove(pane_id);
            self.agent.agent_compacting_panes.remove(pane_id);
            self.agent.compaction_admitted_modes.remove(pane_id);
        }
        task
    }

    /// Cancels the exact pending or claimed compaction generation currently owning one pane.
    pub(crate) fn cancel_current_agent_compaction_task(
        &mut self,
        pane_id: &str,
    ) -> RuntimeAgentCompactionFailureState {
        let generation = self
            .pending_agent_compaction_task_generation(pane_id)
            .or_else(|| {
                self.agent
                    .claimed_agent_compaction_tasks
                    .keys()
                    .filter(|(claimed_pane_id, _)| claimed_pane_id == pane_id)
                    .map(|(_, generation)| *generation)
                    .max()
            })
            .or_else(|| {
                self.agent
                    .agent_compaction_task_owners
                    .get(pane_id)
                    .map(|(generation, _)| *generation)
            });
        if let Some(generation) = generation {
            let state = self.fail_agent_compaction_task(pane_id, generation);
            self.agent.cancel_agent_command(pane_id);
            return state;
        }
        RuntimeAgentCompactionFailureState {
            had_task: self.agent.agent_compacting_panes.remove(pane_id).is_some(),
        }
    }

    /// Retires the consumed-sample fence when a newly accepted execution replaces
    /// the old usage sample. Installing a summary alone must not re-arm old pressure.
    pub(crate) fn clear_observed_input_compaction_fence(&mut self, turn_id: &str) {
        self.agent
            .agent_turn_observed_input_compaction_turns
            .remove(turn_id);
    }

    /// Retires one exact logical owner while retaining unsettled expense custody.
    pub(crate) fn fail_agent_compaction_task(
        &mut self,
        pane_id: &str,
        task_generation: u64,
    ) -> RuntimeAgentCompactionFailureState {
        self.cancel_replay_epoch_publication(pane_id, task_generation);
        let pending = self
            .agent
            .pending_agent_compaction_tasks
            .get(pane_id)
            .is_some_and(|task| task.task_generation == task_generation)
            .then(|| self.agent.pending_agent_compaction_tasks.remove(pane_id))
            .flatten();
        let claimed = self.take_agent_compaction_claim(pane_id, task_generation);
        let preparation = self
            .agent
            .pending_manual_compaction_preparations
            .remove(&(pane_id.to_string(), task_generation));
        let request = self
            .agent
            .pending_manual_compaction_requests
            .remove(&(pane_id.to_string(), task_generation));
        let marker_matches = self
            .agent
            .agent_compaction_task_owners
            .get(pane_id)
            .is_some_and(|(generation, _)| *generation == task_generation);
        if marker_matches {
            self.agent.agent_compaction_task_owners.remove(pane_id);
            self.agent.agent_compacting_panes.remove(pane_id);
            self.agent.compaction_admitted_modes.remove(pane_id);
        }
        let had_task = pending.is_some()
            || claimed.is_some()
            || preparation.is_some()
            || request.is_some()
            || marker_matches;
        RuntimeAgentCompactionFailureState { had_task }
    }

    /// Fails the current compaction task for crate-local synchronous callers.
    #[cfg(test)]
    pub(crate) fn fail_current_agent_compaction_task(
        &mut self,
        pane_id: &str,
    ) -> RuntimeAgentCompactionFailureState {
        let generation = self
            .claimed_agent_compaction_task_generation(pane_id)
            .or_else(|| self.pending_agent_compaction_task_generation(pane_id))
            .or_else(|| {
                self.agent
                    .agent_compaction_task_owners
                    .get(pane_id)
                    .map(|(generation, _)| *generation)
            });
        if let Some(generation) = generation {
            return self.fail_agent_compaction_task(pane_id, generation);
        }
        RuntimeAgentCompactionFailureState {
            had_task: self.agent.agent_compacting_panes.remove(pane_id).is_some(),
        }
    }

    /// Reserves room for an uncertain result before allowing any new request.
    pub(in crate::runtime) fn require_remember_write_capacity(&self, pane_id: &str) -> Result<()> {
        if let Some(write) = self.agent.uncertain_remember_writes.get(pane_id) {
            return Err(MezError::conflict(write.refusal_message()));
        }
        const MAX_REMEMBER_WRITE_OWNERS: usize = 64;
        if self.agent.uncertain_remember_writes.len()
            + self.agent.pending_agent_remember_tasks.len()
            + self.agent.claimed_agent_remember_tasks.len()
            >= MAX_REMEMBER_WRITE_OWNERS
        {
            return Err(MezError::conflict("remember result capacity exhausted"));
        }
        Ok(())
    }

    /// Replaces the just-retired claim with custody of a single uncertain write.
    #[cfg(test)]
    pub(crate) fn uncertain_remember_write_for_tests(
        &self,
        pane_id: &str,
    ) -> Option<&super::agent_state::RuntimeUncertainRememberWrite> {
        self.agent.uncertain_remember_writes.get(pane_id)
    }

    /// Replaces the just-retired claim with custody of a single uncertain write.
    pub(in crate::runtime) fn retain_uncertain_remember_write(
        &mut self,
        pane_id: &str,
        write: super::agent_state::RuntimeUncertainRememberWrite,
    ) -> Result<()> {
        use std::collections::btree_map::Entry;
        match self
            .agent
            .uncertain_remember_writes
            .entry(pane_id.to_string())
        {
            Entry::Vacant(slot) => {
                slot.insert(write);
                Ok(())
            }
            Entry::Occupied(_) => Err(MezError::invalid_state(
                "remember storage custody would replace an unresolved write",
            )),
        }
    }

    /// Queues one durable-memory task and marks its pane active.
    pub(crate) fn queue_agent_remember_task(&mut self, mut task: RuntimeAgentRememberTask) {
        if task.budget_capture.is_none() {
            task.budget_capture =
                self.capture_runtime_budget_auxiliary(&task.pane_id, &task.conversation_id);
        }
        let pane_id = task.pane_id.clone();
        self.agent
            .agent_remembering_panes
            .insert(pane_id.clone(), current_unix_seconds().max(1));
        self.agent
            .pending_agent_remember_tasks
            .insert(pane_id, task);
    }

    /// Returns pane ids with queued durable-memory generation work.
    pub(crate) fn pending_agent_remember_task_ids(&self) -> Vec<String> {
        self.agent
            .pending_agent_remember_tasks
            .keys()
            .cloned()
            .collect()
    }

    /// Returns the existing observation identity only while the unclaimed task
    /// still belongs to the active conversation. Pause does not retire custody.
    pub(crate) fn pending_agent_remember_observation_id(&self, pane_id: &str) -> Option<&str> {
        let task = self.agent.pending_agent_remember_tasks.get(pane_id)?;
        (self.agent_is_remembering(pane_id)
            && self
                .agent_shell_store()
                .get(pane_id)
                .is_some_and(|session| session.session_id == task.conversation_id))
        .then_some(task.observation_id.as_str())
    }

    /// Removes one pending durable-memory task for provider construction.
    pub(crate) fn take_pending_agent_remember_task(
        &mut self,
        pane_id: &str,
    ) -> Option<RuntimeAgentRememberTask> {
        self.agent.pending_agent_remember_tasks.remove(pane_id)
    }

    /// Records one actual durable-memory claim and returns only its weak send
    /// fence for dispatch. Replacement revokes the predecessor before removal;
    /// separately retained expense owners never keep send authority alive.
    pub(crate) fn claim_agent_remember_task_state(
        &mut self,
        pane_id: impl Into<String>,
        task: RuntimeAgentRememberTask,
        budget: Option<(
            token_budget::activity::RootKey,
            RuntimeCompactionDeliveryObserver,
        )>,
    ) -> std::sync::Weak<std::sync::atomic::AtomicBool> {
        let pane_id = pane_id.into();
        if let Some(previous) = self.agent.claimed_agent_remember_tasks.get(&pane_id) {
            previous.budget_fence.retire();
        }
        let budget_fence = token_budget::claim_fence::AuxiliaryClaimFence::new();
        let fence = budget_fence.capture();
        let process = self.pane_process_identity(&task.pane_id).ok();
        self.agent
            .remember_accounting_owners
            .entry(task.observation_id.clone())
            .or_insert_with(|| project_accounting::RememberAccountingOwner {
                provenance: project_accounting::AuxiliaryAccountingOwner {
                    pane: task.pane_id.clone(),
                    conversation: task.conversation_id.clone(),
                    origin: task.accounting_origin.clone(),
                    model: ModelTokenUsageKey::new(
                        &task.model_profile.provider,
                        &task.model_profile.model,
                    ),
                    process,
                    observation: format!("remember:{}", task.observation_id),
                },
                budget,
            });
        self.agent.claimed_agent_remember_tasks.insert(
            pane_id,
            token_budget::claim_fence::RememberClaim {
                task,
                budget_fence,
                budget_wait: None,
            },
        );
        fence
    }

    /// Checks exact worker ownership without consuming a replacement request.
    pub(crate) fn agent_remember_observation_matches(
        &self,
        pane_id: &str,
        observation_id: &str,
    ) -> bool {
        self.agent
            .claimed_agent_remember_tasks
            .get(pane_id)
            .is_some_and(|claim| claim.task.observation_id == observation_id)
    }

    /// Finishes claimed durable-memory state and clears pane activity.
    pub(crate) fn finish_agent_remember_task(
        &mut self,
        pane_id: &str,
    ) -> Option<RuntimeAgentRememberTask> {
        if let Some(claim) = self.agent.claimed_agent_remember_tasks.get(pane_id) {
            claim.budget_fence.retire();
        }
        let task = self
            .agent
            .claimed_agent_remember_tasks
            .remove(pane_id)
            .map(|claim| claim.task);
        self.agent.agent_remembering_panes.remove(pane_id);
        task
    }

    /// Removes all durable-memory generation state after provider failure.
    pub(crate) fn fail_agent_remember_task(&mut self, pane_id: &str) -> bool {
        let pending = self
            .agent
            .pending_agent_remember_tasks
            .remove(pane_id)
            .is_some();
        let active = self.agent.agent_remembering_panes.contains_key(pane_id);
        let claimed = self.finish_agent_remember_task(pane_id).is_some();
        pending || claimed || active
    }

    /// Marks one pane as compacting in rendering regression tests.
    #[cfg(test)]
    pub(crate) fn mark_agent_compacting_for_tests(&mut self, pane_id: impl Into<String>, at: u64) {
        let pane_id = pane_id.into();
        let epoch = self
            .agent
            .agent_compaction_epochs
            .entry(pane_id.clone())
            .or_default();
        *epoch = epoch.saturating_add(1);
        self.agent.agent_compacting_panes.insert(pane_id, at);
    }

    /// Seeds an exact current presentation owner for isolated rendering tests.
    /// Unlike the chronology-only marker probe, this requires a real shell
    /// session and proves no provider execution, task dispatch or durable summary.
    #[cfg(test)]
    pub(crate) fn mark_owned_compaction_for_render_tests(
        &mut self,
        pane: &str,
        at: u64,
    ) -> Result<()> {
        let conversation = self
            .agent_shell_store()
            .get(pane)
            .ok_or_else(|| MezError::invalid_state("render compaction session unavailable"))?
            .session_id
            .clone();
        self.mark_agent_compacting_for_tests(pane, at);
        let generation = self
            .agent
            .next_agent_compaction_task_generation
            .saturating_add(1)
            .max(1);
        self.agent.next_agent_compaction_task_generation = generation;
        self.agent
            .agent_compaction_task_owners
            .insert(pane.to_string(), (generation, conversation.clone()));
        self.agent.compaction_operation_starts.insert(
            pane.to_string(),
            (conversation, self.agent_compaction_epoch(pane), at),
        );
        Ok(())
    }

    /// Returns one queued compaction task to crate-local regression tests.
    #[cfg(test)]
    pub(crate) fn pending_agent_compaction_task_for_tests(
        &self,
        pane_id: &str,
    ) -> Option<&RuntimeAgentCompactionTask> {
        self.agent.pending_agent_compaction_tasks.get(pane_id)
    }

    /// Reports whether one provider turn is queued for dispatch.
    pub(crate) fn agent_provider_task_is_pending(&self, turn_id: &str) -> bool {
        self.agent.pending_agent_provider_tasks.contains(turn_id)
    }

    /// Reports whether one provider turn is claimed by a worker.
    pub(crate) fn agent_provider_task_is_claimed(&self, turn_id: &str) -> bool {
        self.agent
            .claimed_agent_provider_tasks
            .contains_key(turn_id)
    }

    /// Reports whether a provider turn is queued or claimed.
    pub(crate) fn agent_provider_task_is_owned(&self, turn_id: &str) -> bool {
        self.agent_provider_task_is_pending(turn_id) || self.agent_provider_task_is_claimed(turn_id)
    }

    /// Queues one provider turn when it is not already pending.
    pub(crate) fn queue_agent_provider_task(&mut self, turn_id: impl Into<String>) -> bool {
        self.queue_completion_provider_task(turn_id.into())
    }

    /// Removes one pending provider turn.
    pub(crate) fn remove_pending_agent_provider_task(&mut self, turn_id: &str) -> bool {
        self.agent.pending_agent_provider_tasks.remove(turn_id)
    }

    /// Removes one claimed provider turn.
    pub(crate) fn remove_claimed_agent_provider_task(
        &mut self,
        turn_id: &str,
    ) -> Option<RuntimeAgentProviderClaim> {
        self.agent.claimed_agent_provider_tasks.remove(turn_id)
    }

    /// Marks one validated provider turn as waiting on persistence settlement.
    #[cfg(test)]
    pub(crate) fn mark_agent_provider_persistence_pending(&mut self, turn_id: &str) -> u64 {
        self.mark_agent_provider_persistence_phase(turn_id).0
    }

    /// Captures the exact cell before any Work may leave the actor. Replacing
    /// an unissued generation withdraws it, including already-drained clones.
    fn mark_agent_provider_persistence_phase(
        &mut self,
        turn_id: &str,
    ) -> (u64, super::agent_state::RuntimeProviderPersistenceIssuance) {
        self.agent.next_agent_provider_persistence_generation = self
            .agent
            .next_agent_provider_persistence_generation
            .saturating_add(1);
        let generation = self.agent.next_agent_provider_persistence_generation;
        let issuance = super::agent_state::RuntimeProviderPersistenceIssuance::default();
        self.agent
            .pending_agent_provider_persistence
            .insert(turn_id.to_string());
        if let Some(turn) = self.agent_turn_ledger().turn(turn_id).cloned() {
            let previous = self.agent.agent_provider_persistence_generations.insert(
                turn_id.to_string(),
                super::agent_state::RuntimeAgentProviderPersistenceOwner {
                    turn,
                    generation,
                    issuance: issuance.clone(),
                    budget_claim: self
                        .runtime_budget_assembly_enabled()
                        .then(token_budget::activity::RuntimeBudgetEffectClaim::new),
                    budget_work: None,
                    reuse_settlement_work: None,
                    budget_reoffer_queued: false,
                    budget_retry_after: None,
                    budget_held: false,
                    budget_capacity_parked: false,
                    budget_notice_projection: 0,
                    budget_notice_root_policy: 0,
                    budget_notice_pending: false,
                },
            );
            if let Some(previous) = previous {
                previous.issuance.withdraw();
            }
        } else {
            issuance.withdraw();
        }
        (generation, issuance)
    }

    /// Captures the original action phase before offering it. Read-only phases
    /// deliberately have no effect grant and remain essential settlement work.
    fn queue_provider_persistence_work(
        &mut self,
        mut work: super::agent_state::RuntimeAgentProviderPersistenceWork,
    ) -> Result<()> {
        if !work.is_actor_phase() && work.fork_read.is_none() && work.bookkeeping_read.is_none() {
            self.reserve_provider_persistence_custody(&work)?;
        }
        if work.fork_read.is_none()
            && work.bookkeeping_read.is_none()
            && let Some(owner) = self
                .agent
                .agent_provider_persistence_generations
                .get_mut(&work.turn.turn_id)
            && owner.generation == work.generation
            && owner.issuance == work.issuance
        {
            if work.is_actor_phase() {
                owner.budget_claim = work.budget_claim.clone();
            } else {
                work.budget_claim = owner.budget_claim.clone();
            }
            if work.budget_claim.is_some() {
                owner.budget_work = Some(Box::new(work.clone()));
                owner.budget_reoffer_queued = true;
            }
        }
        // These metadata routes have no asynchronous actor effect outside the
        // issuance cell. Other actor phases retain their own failure custody.
        if (!work.is_actor_phase()
            || work.issuance.fork_spawn_route().is_some()
            || work.issuance.local_metadata_route().is_some())
            && self.reuse_loop_owns_bookkeeping(&work.turn)
            && let Some(owner) = self
                .agent
                .agent_provider_persistence_generations
                .get_mut(&work.turn.turn_id)
            && owner.generation == work.generation
            && owner.issuance == work.issuance
        {
            owner.reuse_settlement_work = Some(Box::new(work.clone()));
        }
        self.persistence.queue_provider_settlement(
            crate::runtime::RuntimeSideEffect::SettleAgentProviderPersistence {
                work: Box::new(work),
            },
        );
        Ok(())
    }

    /// Clears one completed or cancelled provider persistence settlement.
    pub(crate) fn clear_agent_provider_persistence_pending(&mut self, turn_id: &str) -> bool {
        if let Some(owner) = self
            .agent
            .agent_provider_persistence_generations
            .remove(turn_id)
        {
            owner.issuance.withdraw();
        }
        self.agent.persistence_custody.release_withdrawn();
        self.agent
            .pending_agent_provider_persistence
            .remove(turn_id)
    }

    /// Returns the exact pending worker generation for a provider turn.
    pub(crate) fn agent_provider_persistence_generation(&self, turn_id: &str) -> Option<u64> {
        self.agent
            .agent_provider_persistence_generations
            .get(turn_id)
            .map(|owner| owner.generation)
    }

    /// Late fork replies may not reconcile a replacement generation's clock.
    pub(crate) fn owns_provider_persistence_issuance(
        &self,
        turn_id: &str,
        issuance: &crate::runtime::RuntimeProviderPersistenceIssuance,
    ) -> bool {
        self.agent
            .agent_provider_persistence_generations
            .get(turn_id)
            .is_some_and(|owner| &owner.issuance == issuance)
    }

    /// Reports diagnostic-only progress for the exact phase being expired.
    pub(crate) fn agent_provider_persistence_timeout_progress(
        &self,
        turn_id: &str,
        generation: u64,
    ) -> Option<String> {
        self.agent
            .agent_provider_persistence_generations
            .get(turn_id)
            .filter(|owner| owner.generation == generation)
            .map(|owner| owner.issuance.timeout_progress())
    }

    /// Clears only the pending worker generation that produced this result.
    pub(crate) fn clear_agent_provider_persistence_generation(
        &mut self,
        turn_id: &str,
        generation: u64,
    ) -> bool {
        if self.agent_provider_persistence_generation(turn_id) != Some(generation) {
            return false;
        }
        self.clear_agent_provider_persistence_pending(turn_id)
    }

    /// Iterates over turns whose progress is owned by the persistence worker.
    pub(crate) fn agent_provider_persistence_progress_turn_ids(
        &self,
    ) -> impl Iterator<Item = &String> {
        self.agent.pending_agent_provider_persistence.iter()
    }

    /// Clears all queued and claimed provider work for session replacement.
    pub(crate) fn clear_agent_provider_task_ownership(&mut self) {
        let pane_ids = self
            .agent
            .claimed_agent_provider_tasks
            .keys()
            .filter_map(|turn_id| {
                self.agent_turn_ledger()
                    .turns()
                    .iter()
                    .find(|turn| &turn.turn_id == turn_id)
                    .map(|turn| turn.pane_id.clone())
            })
            .collect::<std::collections::BTreeSet<_>>();
        self.agent.pending_agent_provider_tasks.clear();
        self.agent.claimed_agent_provider_tasks.clear();
        for pane_id in pane_ids {
            let _ = self.discard_agent_streaming_say_presentation(&pane_id, None);
            let _ = self.clear_agent_shell_output_status_line(&pane_id);
        }
    }

    /// Returns the effective model profile retained for one turn.
    pub(crate) fn agent_turn_model_profile(&self, turn_id: &str) -> Option<&ModelProfile> {
        self.agent.agent_turn_model_profiles.get(turn_id)
    }

    /// Replaces the effective model profile retained for one turn.
    pub(crate) fn set_agent_turn_model_profile(
        &mut self,
        turn_id: impl Into<String>,
        profile: ModelProfile,
    ) {
        self.agent
            .agent_turn_model_profiles
            .insert(turn_id.into(), profile);
    }

    /// Records the configured profile identity that produced one turn profile.
    pub(crate) fn set_agent_turn_configured_model_profile(
        &mut self,
        turn_id: impl Into<String>,
        profile_name: impl Into<String>,
    ) {
        self.agent
            .agent_turn_configured_model_profiles
            .insert(turn_id.into(), profile_name.into());
    }

    /// Removes the effective model profile retained for one turn.
    pub(crate) fn remove_agent_turn_model_profile(
        &mut self,
        turn_id: &str,
    ) -> Option<ModelProfile> {
        self.agent.agent_turn_routing_applied.remove(turn_id);
        self.agent
            .agent_turn_configured_model_profiles
            .remove(turn_id);
        self.agent.agent_turn_model_profiles.remove(turn_id)
    }

    /// Retains one exact provider request for active-turn and conversation use.
    pub(crate) fn retain_agent_provider_request_chain(
        &mut self,
        turn: &AgentTurnRecord,
        request: mez_agent::ModelRequest,
    ) {
        self.agent
            .agent_turn_provider_request_chains
            .insert(turn.turn_id.clone(), request.clone());
        self.agent
            .agent_conversation_provider_request_chains
            .insert(turn.conversation_id.clone(), request);
        while self.agent.agent_conversation_provider_request_chains.len()
            > AGENT_PROVIDER_REQUEST_CHAIN_LIMIT
        {
            let _ = self
                .agent
                .agent_conversation_provider_request_chains
                .pop_first();
        }
    }

    /// Removes only the active-turn alias for a retained provider request.
    pub(crate) fn remove_agent_turn_provider_request_chain(&mut self, turn_id: &str) {
        self.agent
            .agent_turn_provider_request_chains
            .remove(turn_id);
    }

    /// Removes the exact provider request retained for one replaced conversation.
    pub(crate) fn clear_agent_conversation_provider_request_chain(
        &mut self,
        conversation_id: &str,
    ) {
        self.agent
            .agent_conversation_provider_request_chains
            .remove(conversation_id);
        self.agent
            .agent_conversation_openai_cache_comparison_lineages
            .remove(conversation_id);
    }

    /// Starts a replacement cache epoch for repaired durable transcript history.
    ///
    /// Returns `true` only when the excluded-group identity is new for the
    /// conversation, so unchanged recovery retains its replacement request chain.
    pub(crate) fn begin_repaired_transcript_history_cache_epoch(
        &mut self,
        conversation_id: &str,
        repair_identity: &str,
    ) -> bool {
        self.agent
            .repaired_transcript_history_identities
            .insert(conversation_id.to_string(), repair_identity.to_string())
            .is_none_or(|previous| previous != repair_identity)
    }

    /// Clears the exact provider request retained for one cache epoch.
    ///
    /// Compaction starts a new cache epoch, so its replacement context must not
    /// extend the pre-compaction OpenAI wire sequence.
    pub(crate) fn clear_agent_turn_provider_request_chain(&mut self, turn_id: &str) {
        let conversation_id = self
            .agent_turn_ledger()
            .turns()
            .iter()
            .find(|turn| turn.turn_id == turn_id)
            .map(|turn| turn.conversation_id.clone());
        self.agent
            .agent_turn_provider_request_chains
            .remove(turn_id);
        if let Some(conversation_id) = conversation_id {
            self.agent
                .agent_conversation_provider_request_chains
                .remove(&conversation_id);
        }
    }

    /// Clears all retained turn model profiles for session replacement.
    pub(crate) fn clear_agent_turn_model_profiles(&mut self) {
        self.agent.agent_turn_model_profiles.clear();
        self.agent.agent_turn_provider_request_chains.clear();
        self.agent
            .agent_conversation_provider_request_chains
            .clear();
        self.agent
            .agent_conversation_openai_cache_comparison_lineages
            .clear();
        self.agent.repaired_transcript_history_identities.clear();
        self.agent.agent_turn_configured_model_profiles.clear();
        self.agent.agent_turn_routing_applied.clear();
    }

    /// Reports whether automatic routing has already been applied to a turn.
    pub(crate) fn agent_turn_routing_applied(&self, turn_id: &str) -> bool {
        self.agent.agent_turn_routing_applied.contains(turn_id)
    }

    /// Marks a turn's automatic routing decision as applied.
    pub(crate) fn mark_agent_turn_routing_applied(&mut self, turn_id: impl Into<String>) -> bool {
        self.agent.agent_turn_routing_applied.insert(turn_id.into())
    }

    /// Selects how a routing decision applies to the owning runtime turn.
    pub(crate) fn auto_sizing_routing_policy_for_turn(
        &self,
        turn: &AgentTurnRecord,
    ) -> AutoSizingRoutingPolicy {
        if self.subagent_lineage(&turn.agent_id).is_some() {
            AutoSizingRoutingPolicy::InPlace
        } else {
            self.agent_root_routing_policy_for_pane(&turn.pane_id)
        }
    }

    /// Clears correction attempts and action histories for one completed turn.
    pub(crate) fn clear_agent_action_bookkeeping_for_turn(&mut self, turn_id: &str) {
        self.clear_agent_failure_feedback_attempts_for_turn(turn_id);
        self.clear_agent_execution_group_ownership_for_turn(turn_id);
        self.clear_agent_issue_query_freshness_for_turn(turn_id);
        self.agent.sandbox_failure_assessments.remove(turn_id);
        self.agent
            .sandbox_fallback_audits
            .retain(|(owner_turn_id, _), _| owner_turn_id != turn_id);
        self.agent
            .sandbox_bypass_after_approval
            .retain(|(owner_turn_id, _)| owner_turn_id != turn_id);
        self.agent
            .active_sandbox_bypasses
            .retain(|(owner_turn_id, _)| owner_turn_id != turn_id);
        self.agent.agent_turn_shell_dispatch_history.remove(turn_id);
        self.clear_pending_shell_dispatch_blocked_recovery_attempts_for_turn(turn_id);
        self.agent.agent_turn_network_action_history.remove(turn_id);
        self.agent
            .agent_turn_config_change_successes
            .remove(turn_id);
        self.agent
            .agent_pre_shell_hook_completions
            .retain(|completion| completion.turn_id != turn_id);
        self.agent
            .pending_apply_patch_phases
            .retain(|state_key, _| !state_key.starts_with(&format!("{turn_id}/")));
    }

    /// Clears all action bookkeeping when the live session is replaced.
    pub(crate) fn clear_all_agent_action_bookkeeping(&mut self) {
        self.agent.agent_turn_failure_feedback_attempts.clear();
        self.agent.agent_turn_output_limit_recovery_attempts.clear();
        self.agent.agent_turn_maap_repair_attempts.clear();
        self.agent.agent_turn_interaction_kinds.clear();
        self.agent.sandbox_failure_assessments.clear();
        self.agent.sandbox_fallback_audits.clear();
        self.agent.agent_execution_groups_by_turn.clear();
        self.agent.agent_provider_tool_calls_by_turn.clear();
        self.agent.agent_turn_issue_query_freshness.clear();
        self.agent.agent_turn_shell_dispatch_history.clear();
        self.agent
            .pending_shell_dispatch_blocked_recovery_attempts
            .clear();
        self.agent.agent_turn_network_action_history.clear();
        self.agent.agent_turn_config_change_successes.clear();
        self.agent.agent_pre_shell_hook_completions.clear();
        self.agent.pending_apply_patch_phases.clear();
    }

    /// Records one fresh foreign foreground observation and returns its stable
    /// confirmation count. A changed process, interaction epoch, or foreign
    /// process group starts a new stabilization run.
    pub(crate) fn record_pending_shell_dispatch_blocked_recovery_observation(
        &mut self,
        turn_id: &str,
        action_id: &str,
        primary_process_id: u32,
        interaction_generation: u64,
        foreign_process_group_id: u32,
    ) -> usize {
        let state = self
            .agent
            .pending_shell_dispatch_blocked_recovery_attempts
            .entry((turn_id.to_string(), action_id.to_string()))
            .or_insert_with(|| RuntimeShellDispatchBlockedRecoveryState {
                started_at_unix_ms: current_unix_millis(),
                primary_process_id,
                interaction_generation,
                foreign_process_group_id,
                confirmations: 0,
            });
        if state.primary_process_id != primary_process_id
            || state.interaction_generation != interaction_generation
            || state.foreign_process_group_id != foreign_process_group_id
        {
            *state = RuntimeShellDispatchBlockedRecoveryState {
                started_at_unix_ms: current_unix_millis(),
                primary_process_id,
                interaction_generation,
                foreign_process_group_id,
                confirmations: 0,
            };
        }
        state.confirmations = state.confirmations.saturating_add(1);
        state.confirmations
    }

    /// Returns recorded foreground-process recovery observations for one action.
    pub(crate) fn pending_shell_dispatch_blocked_recovery_attempts(
        &self,
        turn_id: &str,
        action_id: &str,
    ) -> usize {
        self.agent
            .pending_shell_dispatch_blocked_recovery_attempts
            .get(&(turn_id.to_string(), action_id.to_string()))
            .map(|state| state.confirmations)
            .unwrap_or_default()
    }

    /// Reports whether fresh foreign foreground observations have exceeded the
    /// bounded fail-closed recovery deadline for one pending shell action.
    pub(crate) fn pending_shell_dispatch_blocked_recovery_deadline_exhausted(
        &self,
        turn_id: &str,
        action_id: &str,
    ) -> bool {
        const RECOVERY_DEADLINE_MS: u64 = 1_500;
        self.agent
            .pending_shell_dispatch_blocked_recovery_attempts
            .get(&(turn_id.to_string(), action_id.to_string()))
            .is_some_and(|state| {
                current_unix_millis().saturating_sub(state.started_at_unix_ms)
                    >= RECOVERY_DEADLINE_MS
            })
    }

    /// Clears foreground-process recovery observations for one action.
    pub(crate) fn clear_pending_shell_dispatch_blocked_recovery_attempt(
        &mut self,
        turn_id: &str,
        action_id: &str,
    ) {
        self.agent
            .pending_shell_dispatch_blocked_recovery_attempts
            .remove(&(turn_id.to_string(), action_id.to_string()));
        self.clear_shell_dispatch_recovery_observations_for_action(turn_id, action_id);
    }

    /// Clears foreground-process recovery observations for one completed turn.
    pub(crate) fn clear_pending_shell_dispatch_blocked_recovery_attempts_for_turn(
        &mut self,
        turn_id: &str,
    ) {
        self.agent
            .pending_shell_dispatch_blocked_recovery_attempts
            .retain(|(owner_turn_id, _), _| owner_turn_id != turn_id);
        self.clear_shell_dispatch_recovery_observations_for_turn(turn_id);
    }

    /// Clears provider-execution identities and action ownership for one turn.
    pub(crate) fn clear_agent_execution_group_ownership_for_turn(&mut self, turn_id: &str) {
        self.agent.joined_coordination.remove(turn_id);
        self.release_joined_parent_execution_custody_for_turn(turn_id);
        self.agent.agent_execution_groups_by_turn.remove(turn_id);
        self.agent.agent_provider_tool_calls_by_turn.remove(turn_id);
    }

    /// Clears successful issue-query freshness state for one logical turn.
    pub(crate) fn clear_agent_issue_query_freshness_for_turn(&mut self, turn_id: &str) {
        self.agent.agent_turn_issue_query_freshness.remove(turn_id);
    }

    /// Reports whether one pre-shell hook already completed for an action.
    pub(crate) fn agent_pre_shell_hook_completed(
        &self,
        continuation: &PendingFocusedShellHookContinuation,
        hook_id: &str,
    ) -> bool {
        self.agent
            .agent_pre_shell_hook_completions
            .contains(&RuntimeAgentPreShellHookCompletion {
                turn_id: continuation.turn_id.clone(),
                action_id: continuation.action_id.clone(),
                phase_command_sha256: continuation.phase_command_sha256.clone(),
                hook_id: hook_id.to_string(),
            })
    }

    /// Records one completed pre-shell hook for an action.
    pub(crate) fn record_agent_pre_shell_hook_completed(
        &mut self,
        continuation: &PendingFocusedShellHookContinuation,
        hook_id: &str,
    ) {
        self.agent
            .agent_pre_shell_hook_completions
            .insert(RuntimeAgentPreShellHookCompletion {
                turn_id: continuation.turn_id.clone(),
                action_id: continuation.action_id.clone(),
                phase_command_sha256: continuation.phase_command_sha256.clone(),
                hook_id: hook_id.to_string(),
            });
    }

    /// Clears completed pre-shell hook records for one turn.
    pub(crate) fn clear_agent_pre_shell_hook_completions_for_turn(&mut self, turn_id: &str) {
        self.agent
            .agent_pre_shell_hook_completions
            .retain(|completion| completion.turn_id != turn_id);
    }

    /// Returns the bounded model-correction retry limit.
    pub(crate) fn agent_action_failure_retry_limit(&self) -> usize {
        self.agent.agent_action_failure_retry_limit.max(1)
    }

    /// Replaces the bounded model-correction retry limit.
    pub(crate) fn set_agent_action_failure_retry_limit(&mut self, limit: usize) {
        self.agent.agent_action_failure_retry_limit = limit;
    }

    /// Returns the MAAP correction allowance, including zero to disable repair.
    pub(crate) fn agent_maap_repair_attempt_limit(&self) -> usize {
        self.agent.agent_maap_repair_attempt_limit
    }

    /// Applies the configured allowance to subsequent provider dispatches.
    pub(crate) fn set_agent_maap_repair_attempt_limit(&mut self, limit: usize) {
        self.agent.agent_maap_repair_attempt_limit = limit;
    }

    /// Returns the total wall-clock budget snapshotted for each new turn.
    pub(crate) fn agent_turn_timeout_ms(&self) -> u64 {
        self.agent.agent_turn_timeout_ms.max(1)
    }

    /// Replaces the budget used when subsequently creating agent turns.
    pub(crate) fn set_agent_turn_timeout_ms(&mut self, timeout_ms: u64) {
        self.agent.agent_turn_timeout_ms = timeout_ms;
    }

    /// Returns the configured default timeout used only by native shell actions.
    pub(crate) fn agent_native_shell_timeout_ms(&self) -> u64 {
        self.agent.agent_native_shell_timeout_ms.max(1)
    }

    /// Replaces the default timeout used by subsequently dispatched native actions.
    pub(crate) fn set_agent_native_shell_timeout_ms(&mut self, timeout_ms: u64) {
        self.agent.agent_native_shell_timeout_ms = timeout_ms;
    }

    /// Snapshots the current native shell timeout for one newly created turn.
    pub(crate) fn snapshot_agent_native_shell_timeout_for_turn(&mut self, turn_id: &str) {
        self.agent
            .agent_turn_native_shell_timeout_ms
            .insert(turn_id.to_string(), self.agent_native_shell_timeout_ms());
    }

    /// Returns the native shell timeout snapshotted for one turn.
    pub(crate) fn agent_native_shell_timeout_ms_for_turn(&self, turn_id: &str) -> u64 {
        self.agent
            .agent_turn_native_shell_timeout_ms
            .get(turn_id)
            .copied()
            .unwrap_or_else(|| self.agent_native_shell_timeout_ms())
    }

    /// Starts one inactive interval shared by peer, human, and budget waits.
    /// Overlapping reasons retain the earliest clock, not additive durations.
    pub(crate) fn park_agent_turn_deadline(&mut self, turn_id: &str, now_ms: u64) {
        self.agent
            .agent_turn_peer_wait_started_at_ms
            .entry(turn_id.to_string())
            .or_insert(now_ms);
    }

    /// Restores active time only after independent holds and fair admission
    /// permit it. Requeueing a blocked turn is not scheduler reacquisition.
    pub(crate) fn resume_agent_turn_deadline(&mut self, turn_id: &str, now_ms: u64) -> Result<()> {
        if self.agent_turn_is_human_paused(turn_id)
            || self.budget_persistence_is_numerically_held(turn_id)
            || self
                .agent
                .agent_scheduler
                .queued_turns()
                .any(|work| work.turn_id == turn_id)
            || self
                .agent
                .agent_scheduler
                .waiting_turns()
                .chain(self.agent.agent_scheduler.blocked_turns())
                .any(|work| work.turn_id == turn_id)
            || self
                .agent
                .claimed_agent_provider_tasks
                .get(turn_id)
                .is_some_and(|claim| {
                    self.budget_provider_claim_is_parked(turn_id, claim.generation)
                })
        {
            return Ok(());
        }
        self.restart_agent_turn_active_clock(turn_id, now_ms)
    }

    /// Resume active accounting after the caller proves its pause gates. A
    /// read-only budget probe counts as active even without a scheduler slot.
    fn restart_agent_turn_active_clock(&mut self, turn_id: &str, now_ms: u64) -> Result<()> {
        let Some(parked_at_ms) = self
            .agent
            .agent_turn_peer_wait_started_at_ms
            .remove(turn_id)
        else {
            return Ok(());
        };
        let Some(deadline_at_unix_millis) = self
            .agent_turn_ledger()
            .turn(turn_id)
            .map(|turn| turn.deadline_at_unix_millis)
        else {
            return Ok(());
        };
        if deadline_at_unix_millis != 0 {
            self.agent_turn_ledger_mut().set_turn_deadline(
                turn_id,
                deadline_at_unix_millis.saturating_add(now_ms.saturating_sub(parked_at_ms)),
            )?;
        }
        Ok(())
    }

    /// Returns the applied total instruction-content budget for prompt snapshots.
    pub(crate) fn agent_instruction_context_max_bytes(&self) -> usize {
        self.agent
            .instruction_context_max_bytes
            .unwrap_or(mez_agent::instructions::DEFAULT_INSTRUCTION_CONTEXT_MAX_BYTES)
    }

    /// Applies a positive byte budget validated during config preparation.
    pub(crate) fn set_agent_instruction_context_max_bytes(&mut self, max_bytes: usize) {
        self.agent.instruction_context_max_bytes = Some(max_bytes);
    }

    /// Returns the configured loop iteration limit.
    pub(crate) fn agent_loop_limit(&self) -> usize {
        self.agent.agent_loop_limit.max(1)
    }

    /// Replaces the configured loop iteration limit.
    pub(crate) fn set_agent_loop_limit(&mut self, limit: usize) {
        self.agent.agent_loop_limit = limit;
    }

    /// Returns the configured peer-message-triggered turn limit.
    pub(crate) fn agent_peer_message_loop_limit(&self) -> usize {
        self.agent.agent_peer_message_loop_limit.max(1)
    }

    /// Replaces the configured peer-message-triggered turn limit.
    pub(crate) fn set_agent_peer_message_loop_limit(&mut self, limit: usize) {
        self.agent.agent_peer_message_loop_limit = limit;
    }

    /// Returns the configured saved-session title source policy.
    pub(crate) fn agent_session_title_policy(&self) -> crate::session_title::SessionTitlePolicy {
        self.agent.agent_session_title_policy
    }

    /// Replaces the configured saved-session title source policy.
    pub(crate) fn set_agent_session_title_policy(
        &mut self,
        policy: crate::session_title::SessionTitlePolicy,
    ) {
        let before = self
            .agent_shell_store()
            .sessions()
            .map(|session| {
                (
                    session.pane_id.clone(),
                    self.composer_session_title(&session.pane_id),
                )
            })
            .collect::<Vec<_>>();
        self.agent.agent_session_title_policy = policy;
        let panes = before
            .into_iter()
            .filter(|(pane, title)| *title != self.composer_session_title(pane))
            .map(|(pane, _)| pane)
            .collect::<Vec<_>>();
        self.invalidate_composer_title_projections(&panes);
    }

    /// Returns how many peer-message turns one agent has started.
    pub(crate) fn agent_peer_message_turn_count(&self, agent_id: &str) -> usize {
        self.agent
            .agent_peer_message_turns
            .get(agent_id)
            .copied()
            .unwrap_or(0)
    }

    /// Records the peer-message turn count observed for one agent.
    pub(crate) fn set_agent_peer_message_turn_count(&mut self, agent_id: &str, count: usize) {
        self.agent
            .agent_peer_message_turns
            .insert(agent_id.to_string(), count);
    }

    /// Clears the peer-message turn count and limit episode after direct user
    /// input.
    ///
    /// Direct user input is the defined reset trigger for message-triggered
    /// turns: it clears the counter and the recorded limit episode so peer mail
    /// can start turns again, and the same prompt turn commits pending peer mail
    /// into that turn.
    pub(crate) fn reset_agent_peer_message_turns(&mut self, agent_id: &str) {
        self.agent.agent_peer_message_turns.remove(agent_id);
        self.agent
            .agent_peer_message_limit_reported
            .remove(agent_id);
    }

    /// Returns whether the peer-message loop limit was already reported.
    pub(crate) fn agent_peer_message_limit_reported(&self, agent_id: &str) -> bool {
        self.agent
            .agent_peer_message_limit_reported
            .contains(agent_id)
    }

    /// Records that the peer-message loop limit was reported for one agent.
    pub(crate) fn mark_agent_peer_message_limit_reported(&mut self, agent_id: &str) {
        self.agent
            .agent_peer_message_limit_reported
            .insert(agent_id.to_string());
    }

    /// Clears the recorded loop-limit episode for one agent.
    pub(crate) fn clear_agent_peer_message_limit_reported(&mut self, agent_id: &str) {
        self.agent
            .agent_peer_message_limit_reported
            .remove(agent_id);
    }

    /// Returns loop controller state for one pane.
    pub(crate) fn agent_loop_state(&self, pane_id: &str) -> Option<&RuntimeAgentLoopState> {
        let loop_id = self.agent.agent_loop_by_pane.get(pane_id)?;
        self.agent.agent_loops_by_id.get(loop_id)
    }

    /// Returns loop controller state for one stable logical loop id.
    pub(crate) fn agent_loop_state_by_id(&self, loop_id: &str) -> Option<&RuntimeAgentLoopState> {
        self.agent.agent_loops_by_id.get(loop_id)
    }

    /// Returns mutable loop controller state indexed by an invoking or execution pane.
    pub(crate) fn agent_loop_state_mut(
        &mut self,
        pane_id: &str,
    ) -> Option<&mut RuntimeAgentLoopState> {
        let loop_id = self.agent.agent_loop_by_pane.get(pane_id)?.clone();
        self.agent.agent_loops_by_id.get_mut(&loop_id)
    }

    /// Returns mutable loop controller state for one stable logical loop id.
    pub(crate) fn agent_loop_state_mut_by_id(
        &mut self,
        loop_id: &str,
    ) -> Option<&mut RuntimeAgentLoopState> {
        self.agent.agent_loops_by_id.get_mut(loop_id)
    }

    /// Reports whether a pane has loop controller state.
    pub(crate) fn agent_loop_is_active(&self, pane_id: &str) -> bool {
        self.agent.agent_loop_by_pane.contains_key(pane_id)
    }

    /// Replaces loop controller state for one pane.
    pub(crate) fn insert_agent_loop_state(&mut self, state: RuntimeAgentLoopState) {
        self.agent
            .agent_loop_by_pane
            .insert(state.invoking_pane_id.clone(), state.loop_id.clone());
        self.agent
            .agent_loop_by_pane
            .insert(state.execution_pane_id.clone(), state.loop_id.clone());
        self.agent
            .agent_loops_by_id
            .insert(state.loop_id.clone(), state);
    }

    /// Removes loop controller state and every pane index for one logical loop.
    pub(crate) fn remove_agent_loop_state_by_id(
        &mut self,
        loop_id: &str,
    ) -> Option<RuntimeAgentLoopState> {
        self.agent.subagent_cleanup.owned_loops.remove(loop_id);
        let state = self.agent.agent_loops_by_id.remove(loop_id)?;
        self.agent
            .agent_loop_by_pane
            .retain(|_, indexed_loop_id| indexed_loop_id != loop_id);
        self.agent
            .agent_loop_turns
            .retain(|_, loop_turn| loop_turn.loop_id != loop_id);
        self.agent
            .agent_loop_continuations
            .retain(|_, pending| pending.continuation.loop_id != loop_id);
        self.agent
            .agent_loop_restores
            .retain(|_, pending| pending.work.loop_id != loop_id);
        Some(state)
    }

    /// Returns loop-owned metadata for one turn.
    pub(crate) fn agent_loop_turn(&self, turn_id: &str) -> Option<&RuntimeAgentLoopTurn> {
        self.agent.agent_loop_turns.get(turn_id)
    }

    /// Returns the timestamp from which a turn's user-visible elapsed time runs.
    ///
    /// Loop work turns retain independent execution deadlines, but their status
    /// and completion presentation must cover the entire logical loop. Missing
    /// controller metadata safely falls back to the physical turn timestamp.
    pub(crate) fn agent_display_duration_started_at(&self, turn: &AgentTurnRecord) -> u64 {
        self.agent_loop_turn(&turn.turn_id)
            .and_then(|loop_turn| self.agent_loop_state_by_id(&loop_turn.loop_id))
            .map(|state| state.operation_started_at_unix_seconds)
            .unwrap_or(turn.started_at_unix_seconds)
    }

    /// Records one loop-owned turn.
    pub(crate) fn insert_agent_loop_turn(
        &mut self,
        turn_id: String,
        loop_turn: RuntimeAgentLoopTurn,
    ) {
        self.agent.agent_loop_turns.insert(turn_id, loop_turn);
    }

    /// Removes loop-owned metadata for one turn.
    pub(crate) fn remove_agent_loop_turn(&mut self, turn_id: &str) -> Option<RuntimeAgentLoopTurn> {
        self.agent.agent_loop_turns.remove(turn_id)
    }

    /// Removes stale loop-owned turns for one pane.
    pub(crate) fn clear_agent_loop_turns_for_pane(&mut self, pane_id: &str) {
        self.agent
            .agent_loop_turns
            .retain(|_, loop_turn| loop_turn.pane_id != pane_id);
        self.agent
            .agent_loop_continuations
            .retain(|_, pending| pending.continuation.pane_id != pane_id);
        self.agent
            .agent_loop_restores
            .retain(|_, pending| pending.work.pane_id != pane_id);
    }

    /// Records one loop continuation awaiting its predecessor's settlement.
    ///
    /// Fork and new iterations bind a fresh ephemeral conversation, and the
    /// pane shell refuses that switch while a finished turn still owns the
    /// running-turn slot. Terminal-result settlement therefore records the
    /// pending iteration instead of starting it early.
    pub(crate) fn defer_agent_loop_continuation(
        &mut self,
        previous_turn_id: &str,
        continuation: RuntimeAgentLoopContinuation,
    ) {
        self.agent.agent_loop_continuations.insert(
            previous_turn_id.to_string(),
            super::agent_state::RuntimeDeferredLoopContinuation {
                continuation,
                source: None,
            },
        );
    }

    /// Takes the deferred loop continuation recorded for one settled turn.
    pub(crate) fn take_agent_loop_continuation(
        &mut self,
        previous_turn_id: &str,
    ) -> Option<super::agent_state::RuntimeDeferredLoopContinuation> {
        self.agent.agent_loop_continuations.remove(previous_turn_id)
    }

    /// Finds only a pre-read history wait, never a still-completing shell slot.
    pub(crate) fn waiting_loop_continuation_for_pane(&self, pane: &str) -> Option<String> {
        self.agent
            .agent_loop_continuations
            .iter()
            .find(|(_, pending)| pending.continuation.pane_id == pane && pending.source.is_some())
            .map(|(predecessor, _)| predecessor.clone())
    }

    /// Mode captured by the next compaction admission; reload does not edit history.
    pub(crate) fn agent_compaction_mode(&self) -> crate::runtime::config::CompactionMode {
        self.agent.agent_compaction_mode
    }

    /// Explicit selection survives conversation replacement, not pane teardown.
    pub(crate) fn agent_compaction_mode_override(
        &self,
        pane: &str,
    ) -> Option<crate::runtime::config::CompactionMode> {
        self.agent
            .agent_compaction_mode_overrides
            .get(pane)
            .copied()
    }

    /// Resolves selection for the next admission, never an existing operation.
    pub(crate) fn effective_agent_compaction_mode(
        &self,
        pane: &str,
    ) -> crate::runtime::config::CompactionMode {
        self.agent_compaction_mode_override(pane)
            .unwrap_or_else(|| self.agent_compaction_mode())
    }

    /// Returns whether the explicit selection/source changed, including reset.
    pub(crate) fn set_agent_compaction_mode_override(
        &mut self,
        pane: &str,
        mode: Option<crate::runtime::config::CompactionMode>,
    ) -> bool {
        let previous = self.agent_compaction_mode_override(pane);
        if let Some(mode) = mode {
            self.agent
                .agent_compaction_mode_overrides
                .insert(pane.to_string(), mode);
        } else {
            self.agent.agent_compaction_mode_overrides.remove(pane);
        }
        previous != mode
    }

    /// Global generation changes must not invalidate any admitted compactor.
    pub(crate) fn any_agent_is_compacting(&self) -> bool {
        !self.agent.agent_compacting_panes.is_empty()
    }

    /// Manual source decoding already admitted policy before its worker I/O.
    pub(crate) fn admitted_agent_compaction_mode(
        &self,
        pane: &str,
    ) -> crate::runtime::config::CompactionMode {
        self.agent
            .compaction_admitted_modes
            .get(pane)
            .copied()
            .unwrap_or_else(|| self.effective_agent_compaction_mode(pane))
    }

    /// Replaces policy for future admissions only.
    pub(crate) fn set_agent_compaction_mode(
        &mut self,
        mode: crate::runtime::config::CompactionMode,
    ) {
        self.agent.agent_compaction_mode = mode;
    }

    /// Returns the raw-context percentage retained after compaction.
    pub(crate) fn agent_compaction_raw_retention_percent(&self) -> usize {
        self.agent.agent_compaction_raw_retention_percent
    }

    /// Returns the configured static provider action set.
    pub(crate) fn agent_enabled_actions(&self) -> &mez_agent::AllowedActionSet {
        &self.agent.agent_enabled_actions
    }

    /// Replaces the static provider action set for subsequent requests.
    pub(crate) fn set_agent_enabled_actions(&mut self, actions: mez_agent::AllowedActionSet) {
        *self.agent.agent_enabled_actions = actions;
    }

    /// Returns the configured host power policy for active agent turns.
    #[cfg(test)]
    pub(crate) fn active_turn_sleep_inhibition(&self) -> ActiveTurnSleepInhibition {
        self.agent.active_turn_sleep_inhibition
    }

    /// Replaces the configured host power policy for active agent turns.
    pub(crate) fn set_active_turn_sleep_inhibition(&mut self, policy: ActiveTurnSleepInhibition) {
        self.agent.active_turn_sleep_inhibition = policy;
        self.reconcile_active_turn_sleep_inhibition();
    }

    /// Returns the immutable, secret-free power status owned by this runtime.
    ///
    /// `None` is returned only before a session power worker is installed.
    pub(crate) fn power_inhibition_status(&self) -> Option<RuntimePowerInhibitionStatus> {
        self.agent
            .active_turn_power_inhibition
            .as_ref()
            .map(|handle| RuntimePowerInhibitionStatus {
                configured_policy: self.agent.active_turn_sleep_inhibition,
                snapshot: handle.snapshot(),
            })
    }

    /// Publishes the session's desired host power mode from canonical Running
    /// ledger state rather than pane-local shell-session bookkeeping.
    pub(crate) fn reconcile_active_turn_sleep_inhibition(&mut self) {
        let runtime_is_live = matches!(
            self.session.lifecycle_state(),
            crate::runtime::RuntimeLifecycleState::Running
                | crate::runtime::RuntimeLifecycleState::Detached
        );
        let running = runtime_is_live
            && self
                .agent_turn_ledger()
                .turns()
                .iter()
                .any(|turn| turn.state == AgentTurnState::Running);
        let mode = if running {
            match self.agent.active_turn_sleep_inhibition {
                ActiveTurnSleepInhibition::Disabled => PowerInhibitionMode::Disabled,
                ActiveTurnSleepInhibition::System => PowerInhibitionMode::System,
                ActiveTurnSleepInhibition::SystemAndDisplay => {
                    PowerInhibitionMode::SystemAndDisplay
                }
            }
        } else {
            PowerInhibitionMode::Disabled
        };
        if let Some(handle) = self.agent.active_turn_power_inhibition.as_ref() {
            handle.publish(mode);
            if matches!(
                self.session.lifecycle_state(),
                crate::runtime::RuntimeLifecycleState::Stopping
                    | crate::runtime::RuntimeLifecycleState::Killed
                    | crate::runtime::RuntimeLifecycleState::Failed
            ) {
                handle.close();
            }
        }
    }

    /// Installs the session-owned nonblocking host power publisher.
    pub(crate) fn install_active_turn_power_inhibition(&mut self, handle: PowerInhibitionHandle) {
        self.agent.active_turn_power_inhibition = Some(handle);
        self.reconcile_active_turn_sleep_inhibition();
    }

    /// Returns the confirmed host power-inhibition state for focused tests.
    #[cfg(test)]
    pub(crate) fn active_turn_power_inhibition_state_for_tests(&self) -> PowerInhibitionState {
        let Some(handle) = self.agent.active_turn_power_inhibition.as_ref() else {
            return PowerInhibitionState::Inactive;
        };
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        loop {
            let snapshot = handle.snapshot();
            if snapshot.confirmed_generation >= snapshot.desired_generation {
                return snapshot.state;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "timed out waiting for host power-inhibition confirmation"
            );
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
    }

    /// Installs a deterministic backend before exercising runtime lifecycle
    /// reconciliation in tests.
    #[cfg(test)]
    pub(crate) fn install_test_active_turn_power_inhibition_backend(&mut self) {
        let controller = PowerInhibitionController::new(Box::new(TestPowerInhibitionBackend));
        let (handle, worker) = power_inhibition_service(controller);
        std::thread::spawn(move || worker.run());
        self.install_active_turn_power_inhibition(handle);
    }

    /// Replaces the raw-context percentage retained after compaction.
    pub(crate) fn set_agent_compaction_raw_retention_percent(&mut self, percent: usize) {
        self.agent.agent_compaction_raw_retention_percent = percent;
    }

    /// Returns the configured default auto-sizing policy.
    pub(crate) fn agent_auto_sizing(&self) -> &RuntimeAutoSizingConfig {
        &self.agent.agent_auto_sizing
    }

    /// Replaces the configured default auto-sizing policy.
    pub(crate) fn set_agent_auto_sizing(&mut self, config: RuntimeAutoSizingConfig) {
        self.agent.agent_auto_sizing = config;
    }

    /// Replaces the configured root-turn routing application policy.
    pub(crate) fn set_agent_root_routing_policy(&mut self, policy: AutoSizingRoutingPolicy) {
        self.agent.agent_root_routing_policy = policy;
    }

    /// Returns an explicit pane-local root-turn routing application policy.
    pub(crate) fn agent_root_routing_policy_override(
        &self,
        pane_id: &str,
    ) -> Option<AutoSizingRoutingPolicy> {
        self.agent
            .agent_root_routing_policy_overrides
            .get(pane_id)
            .copied()
    }

    /// Replaces or clears one pane-local root-turn routing application policy.
    pub(crate) fn set_agent_root_routing_policy_override(
        &mut self,
        pane_id: &str,
        policy: Option<AutoSizingRoutingPolicy>,
    ) {
        if let Some(policy) = policy {
            self.agent
                .agent_root_routing_policy_overrides
                .insert(pane_id.to_string(), policy);
        } else {
            self.agent
                .agent_root_routing_policy_overrides
                .remove(pane_id);
        }
    }

    /// Returns the effective root-turn routing application policy for one pane.
    pub(crate) fn agent_root_routing_policy_for_pane(
        &self,
        pane_id: &str,
    ) -> AutoSizingRoutingPolicy {
        self.agent_root_routing_policy_override(pane_id)
            .unwrap_or(self.agent.agent_root_routing_policy)
    }

    /// Replaces the router model profile in the default auto-sizing policy.
    pub(crate) fn set_agent_router_model_profile(&mut self, profile_name: &str) {
        self.agent.agent_auto_sizing.router_model_profile = profile_name.to_string();
    }

    /// Returns an explicit pane-local auto-sizing override.
    pub(crate) fn agent_auto_sizing_override(
        &self,
        pane_id: &str,
    ) -> Option<&RuntimeAutoSizingConfig> {
        self.agent.agent_auto_sizing_overrides.get(pane_id)
    }

    /// Replaces or clears one pane-local auto-sizing override.
    pub(crate) fn set_agent_auto_sizing_override(
        &mut self,
        pane_id: &str,
        config: Option<RuntimeAutoSizingConfig>,
    ) {
        if let Some(config) = config {
            self.agent
                .agent_auto_sizing_overrides
                .insert(pane_id.to_string(), config);
        } else {
            self.agent.agent_auto_sizing_overrides.remove(pane_id);
        }
    }

    /// Returns the effective auto-sizing policy for one pane.
    pub(crate) fn agent_auto_sizing_for_pane(&self, pane_id: &str) -> &RuntimeAutoSizingConfig {
        self.agent_auto_sizing_override(pane_id)
            .unwrap_or_else(|| self.agent_auto_sizing())
    }

    /// Returns the configured default provider-routing state.
    pub(crate) fn agent_default_routing(&self) -> bool {
        self.agent.agent_routing
    }

    /// Replaces the configured default provider-routing state.
    pub(crate) fn set_agent_default_routing(&mut self, enabled: bool) {
        self.agent.agent_routing = enabled;
    }

    /// Returns an explicit pane-local routing override.
    pub(crate) fn agent_routing_override(&self, pane_id: &str) -> Option<bool> {
        self.agent.agent_routing_overrides.get(pane_id).copied()
    }

    /// Replaces or clears one pane-local routing override.
    pub(crate) fn set_agent_routing_override(&mut self, pane_id: &str, enabled: Option<bool>) {
        if let Some(enabled) = enabled {
            self.agent
                .agent_routing_overrides
                .insert(pane_id.to_string(), enabled);
        } else {
            self.agent.agent_routing_overrides.remove(pane_id);
        }
    }

    /// Clears one pane-local routing override during pane teardown.
    pub(crate) fn clear_agent_routing_override(&mut self, pane_id: &str) {
        self.agent.agent_routing_overrides.remove(pane_id);
    }

    /// Returns the configured default agent shell execution mode.
    pub(crate) fn agent_default_shell_mode(&self) -> ShellMode {
        self.agent.agent_shell_mode
    }

    /// Replaces the configured default agent shell execution mode.
    pub(crate) fn set_agent_default_shell_mode(&mut self, mode: ShellMode) {
        self.agent.agent_shell_mode = mode;
        self.agent.native_directory_default_mode_epoch = std::sync::Arc::new(());
    }

    /// Returns an explicit pane-local shell mode override.
    pub(crate) fn agent_shell_mode_override(&self, pane_id: &str) -> Option<ShellMode> {
        self.agent.agent_shell_mode_overrides.get(pane_id).copied()
    }

    /// Replaces or clears one pane-local shell mode override.
    pub(crate) fn set_agent_shell_mode_override(&mut self, pane_id: &str, mode: Option<ShellMode>) {
        self.agent
            .native_directory_mode_epochs
            .insert(pane_id.to_string(), std::sync::Arc::new(()));
        if let Some(mode) = mode {
            self.agent
                .agent_shell_mode_overrides
                .insert(pane_id.to_string(), mode);
            if mode == ShellMode::Native {
                self.clear_pane_bootstrap_pending(pane_id);
            }
        } else {
            self.agent.agent_shell_mode_overrides.remove(pane_id);
        }
    }

    /// Selects native shell mode without exposing the private config enum to tests.
    #[cfg(test)]
    pub(crate) fn set_agent_native_shell_mode_for_tests(&mut self, pane_id: &str) {
        self.set_agent_shell_mode_override(pane_id, Some(ShellMode::Native));
    }

    /// Clears one pane-local shell mode override during pane teardown.
    pub(crate) fn clear_agent_shell_mode_override(&mut self, pane_id: &str) {
        self.agent.native_directory_mode_epochs.remove(pane_id);
        self.agent.agent_shell_mode_overrides.remove(pane_id);
    }

    /// Resolves the effective shell execution mode for one pane.
    pub(crate) fn effective_agent_shell_mode_for_pane(&self, pane_id: &str) -> ShellMode {
        self.agent_shell_mode_override(pane_id)
            .unwrap_or_else(|| self.agent_default_shell_mode())
    }

    /// Reports whether planning presentation is enabled for one pane.
    pub(crate) fn agent_planning_enabled(&self, pane_id: &str) -> bool {
        self.agent.agent_planning_modes.contains(pane_id)
    }

    /// Sets pane-local planning presentation state.
    pub(crate) fn set_agent_planning_enabled(&mut self, pane_id: &str, enabled: bool) {
        if enabled {
            self.agent.agent_planning_modes.insert(pane_id.to_string());
        } else {
            self.agent.agent_planning_modes.remove(pane_id);
        }
    }

    /// Returns the pane-local response style selection.
    pub(crate) fn agent_response_style(&self, pane_id: &str) -> Option<&str> {
        self.agent
            .agent_response_styles
            .get(pane_id)
            .map(String::as_str)
    }

    /// Replaces or clears one pane-local response style selection.
    pub(crate) fn set_agent_response_style(&mut self, pane_id: &str, style: Option<String>) {
        if let Some(style) = style {
            self.agent
                .agent_response_styles
                .insert(pane_id.to_string(), style);
        } else {
            self.agent.agent_response_styles.remove(pane_id);
        }
    }

    /// Clears transcript-persisted pane presentation preferences.
    pub(crate) fn clear_agent_pane_presentation_preferences(&mut self, pane_id: &str) {
        self.agent.agent_planning_modes.remove(pane_id);
        self.agent.agent_response_styles.remove(pane_id);
    }

    /// Returns retained patch attempts for one agent session.
    pub(crate) fn retained_agent_patch_records(
        &self,
        session_id: &str,
    ) -> Option<&[RuntimeAgentPatchRecord]> {
        self.agent
            .agent_session_patch_records
            .get(session_id)
            .map(Vec::as_slice)
    }

    /// Returns the latest retained copy output for one pane.
    pub(crate) fn retained_agent_copy_output(
        &self,
        pane_id: &str,
    ) -> Option<&RuntimeAgentCopyOutput> {
        self.agent.agent_copy_outputs.get(pane_id)
    }

    /// Returns modified-file summaries retained for one pane.
    pub(crate) fn retained_agent_modified_files(
        &self,
        pane_id: &str,
    ) -> Option<&BTreeMap<String, RuntimeAgentModifiedFileSummary>> {
        self.agent.agent_modified_files.get(pane_id)
    }

    /// Adds one observed modification delta to a pane-local file summary.
    pub(crate) fn record_agent_modified_file_delta(
        &mut self,
        pane_id: &str,
        path: String,
        added: usize,
        removed: usize,
    ) {
        let entry = self
            .agent
            .agent_modified_files
            .entry(pane_id.to_string())
            .or_default()
            .entry(path.clone())
            .or_insert_with(|| RuntimeAgentModifiedFileSummary {
                path,
                added: 0,
                removed: 0,
            });
        entry.added = entry.added.saturating_add(added);
        entry.removed = entry.removed.saturating_add(removed);
    }

    /// Clears session-scoped copy and modified-file artifacts.
    pub(crate) fn clear_agent_session_artifacts(&mut self) {
        self.agent.agent_copy_outputs.clear();
        self.agent.agent_modified_files.clear();
    }

    /// Clears pane-scoped copy and modified-file artifacts.
    pub(crate) fn clear_agent_pane_artifacts(&mut self, pane_id: &str) {
        self.agent.agent_copy_outputs.remove(pane_id);
        self.agent.agent_modified_files.remove(pane_id);
    }

    /// Clears modified-file summaries when a pane starts a fresh conversation.
    pub(crate) fn clear_agent_modified_files(&mut self, pane_id: &str) {
        self.agent.agent_modified_files.remove(pane_id);
    }

    /// Reports whether one pane currently owns an agent child shell.
    pub(crate) fn agent_subshell_is_active(&self, pane_id: &str) -> bool {
        self.agent.agent_subshell_panes.contains(pane_id)
    }

    /// Marks one pane as owning an agent child shell.
    pub(crate) fn enter_agent_subshell(&mut self, pane_id: impl Into<String>) {
        let pane_id = pane_id.into();
        self.agent
            .deferred_agent_subshell_entry_panes
            .remove(&pane_id);
        // A cancelled interrupt boundary belongs to the admission attempt that
        // was cancelled. Once a child shell is admitted, its own session owns
        // the prompt boundary, so the stale marker must not survive to be
        // settled by the new child's output.
        self.agent
            .cancelled_agent_subshell_input_clear_panes
            .remove(&pane_id);
        self.agent.agent_subshell_panes.insert(pane_id);
    }

    /// Records that child-shell entry must resume after parent bootstrap.
    pub(crate) fn defer_agent_subshell_entry(&mut self, pane_id: impl Into<String>) {
        self.agent
            .deferred_agent_subshell_entry_panes
            .insert(pane_id.into());
    }

    /// Records user-originated process input for safe non-native shell admission.
    ///
    /// A line terminator or terminal interrupt ends the current shell edit;
    /// otherwise the pane is treated as having a potentially dirty prompt.
    pub(crate) fn record_user_process_input(&mut self, pane_id: &str, input: &[u8]) {
        if input
            .iter()
            .any(|byte| matches!(*byte, b'\r' | b'\n' | 0x03))
        {
            self.agent
                .panes_with_unsubmitted_process_input
                .remove(pane_id);
        } else {
            self.agent
                .panes_with_unsubmitted_process_input
                .insert(pane_id.to_string());
        }
    }

    /// Reports whether user process input may still be an unsubmitted shell draft.
    pub(crate) fn pane_has_unsubmitted_process_input(&self, pane_id: &str) -> bool {
        self.agent
            .panes_with_unsubmitted_process_input
            .contains(pane_id)
    }

    /// Forgets an unfinished editable command after a managed shell adapter
    /// has authenticated that it discarded the native editor buffer.
    pub(crate) fn discard_unsubmitted_process_input(&mut self, pane_id: &str) -> bool {
        self.agent
            .panes_with_unsubmitted_process_input
            .remove(pane_id)
    }

    /// Records that a live non-native shell must publish a fresh prompt after
    /// an interrupt before the runtime may write an agent child-shell handoff.
    pub(crate) fn begin_agent_subshell_input_clear(&mut self, pane_id: impl Into<String>) {
        let pane_id = pane_id.into();
        self.agent
            .panes_with_unsubmitted_process_input
            .remove(&pane_id);
        self.agent
            .cancelled_agent_subshell_input_clear_panes
            .remove(&pane_id);
        self.agent
            .pending_agent_subshell_input_clear_panes
            .insert(pane_id);
    }

    /// Cancels an unadmitted child-shell entry while retaining the interrupt
    /// boundary that entry was waiting for.
    ///
    /// The interrupt has already been delivered, and a live POSIX shell repaints
    /// its prompt only after it has handled that signal and discarded the draft.
    /// Cancelling admission cannot therefore forget the boundary: the pending
    /// record becomes a cancelled record, which keeps the pane from being
    /// reported as an editable prompt until the shell emits a newline-bearing
    /// transaction while it is the certified foreground process, so the pane's
    /// own prompt-candidate evidence confirms the draft was discarded. Child
    /// ownership is released because no child shell ever consumed the handoff.
    pub(crate) fn cancel_pending_agent_subshell_input_clear(&mut self, pane_id: &str) -> bool {
        let cancelled = self
            .agent
            .pending_agent_subshell_input_clear_panes
            .remove(pane_id);
        if cancelled {
            self.agent
                .cancelled_agent_subshell_input_clear_panes
                .insert(pane_id.to_string());
        }
        self.agent.agent_subshell_panes.remove(pane_id);
        self.agent
            .deferred_agent_subshell_entry_panes
            .remove(pane_id);
        self.agent
            .panes_with_unsubmitted_process_input
            .remove(pane_id);
        self.agent
            .completed_agent_subshell_input_clear_panes
            .remove(pane_id);
        self.agent.agent_subshell_command_exit_panes.remove(pane_id);
        cancelled
    }

    /// Reports whether a live non-native shell is waiting for an
    /// interrupt-confirmed parent prompt before child entry.
    pub(crate) fn agent_subshell_input_clear_is_pending(&self, pane_id: &str) -> bool {
        self.agent
            .pending_agent_subshell_input_clear_panes
            .contains(pane_id)
    }

    /// Consumes the live non-native shell input-clear boundary.
    pub(crate) fn finish_agent_subshell_input_clear(&mut self, pane_id: &str) -> bool {
        let cleared = self
            .agent
            .pending_agent_subshell_input_clear_panes
            .remove(pane_id);
        if cleared {
            self.agent
                .completed_agent_subshell_input_clear_panes
                .insert(pane_id.to_string());
        }
        cleared
    }

    /// Reports whether child entry followed an interrupt that may still echo
    /// after the child exits and must remain hidden from retained parent content.
    pub(crate) fn agent_subshell_input_clear_was_completed(&self, pane_id: &str) -> bool {
        self.agent
            .completed_agent_subshell_input_clear_panes
            .contains(pane_id)
    }

    /// Reports whether cancelled child-shell admission still awaits the parent
    /// prompt that confirms the delivered interrupt was discarded.
    pub(crate) fn agent_subshell_input_clear_is_cancelled(&self, pane_id: &str) -> bool {
        self.agent
            .cancelled_agent_subshell_input_clear_panes
            .contains(pane_id)
    }

    /// Consumes the interrupt boundary retained by cancelled admission.
    ///
    /// Cancelled admission never installs a child shell, so the boundary is
    /// released without the child-exit retention marker that
    /// `finish_agent_subshell_input_clear` records.
    pub(crate) fn settle_cancelled_agent_subshell_input_clear(&mut self, pane_id: &str) -> bool {
        self.agent
            .cancelled_agent_subshell_input_clear_panes
            .remove(pane_id)
    }

    /// Clears the completed non-native input-clear marker once ordinary process
    /// input resumes and later output must be retained normally.
    pub(crate) fn clear_completed_agent_subshell_input_clear(&mut self, pane_id: &str) -> bool {
        self.agent
            .completed_agent_subshell_input_clear_panes
            .remove(pane_id)
    }

    /// Reports whether one pane has an explicit deferred child-shell entry.
    pub(crate) fn agent_subshell_entry_is_deferred(&self, pane_id: &str) -> bool {
        self.agent
            .deferred_agent_subshell_entry_panes
            .contains(pane_id)
    }

    /// Cancels a deferred child-shell entry for one pane.
    pub(crate) fn clear_deferred_agent_subshell_entry(&mut self, pane_id: &str) -> bool {
        self.agent
            .deferred_agent_subshell_entry_panes
            .remove(pane_id)
    }

    /// Removes one pane from active agent child-shell ownership.
    pub(crate) fn leave_agent_subshell(&mut self, pane_id: &str) -> bool {
        self.agent.agent_subshell_panes.remove(pane_id)
    }

    /// Marks an interrupted child shell for line-oriented exit.
    pub(crate) fn mark_agent_subshell_command_exit(&mut self, pane_id: impl Into<String>) {
        self.agent
            .agent_subshell_command_exit_panes
            .insert(pane_id.into());
    }

    /// Reports whether a child-shell exit should use a line-oriented command.
    pub(crate) fn agent_subshell_command_exit_is_pending(&self, pane_id: &str) -> bool {
        self.agent
            .agent_subshell_command_exit_panes
            .contains(pane_id)
    }

    /// Consumes a line-oriented child-shell exit marker.
    pub(crate) fn take_agent_subshell_command_exit(&mut self, pane_id: &str) -> bool {
        self.agent.agent_subshell_command_exit_panes.remove(pane_id)
    }

    /// Clears all agent child-shell state for a removed pane.
    pub(crate) fn clear_agent_subshell_state(&mut self, pane_id: &str) {
        self.agent.agent_subshell_panes.remove(pane_id);
        self.agent
            .deferred_agent_subshell_entry_panes
            .remove(pane_id);
        self.agent
            .panes_with_unsubmitted_process_input
            .remove(pane_id);
        self.agent
            .pending_agent_subshell_input_clear_panes
            .remove(pane_id);
        self.agent
            .cancelled_agent_subshell_input_clear_panes
            .remove(pane_id);
        self.agent
            .completed_agent_subshell_input_clear_panes
            .remove(pane_id);
        self.agent.agent_subshell_command_exit_panes.remove(pane_id);
    }
}

#[cfg(test)]
impl RuntimeSessionService {
    /// Returns failure-feedback attempts for integration-test observation.
    pub(crate) fn agent_failure_feedback_attempts_for_tests(&self) -> &BTreeMap<String, usize> {
        &self.agent.agent_turn_failure_feedback_attempts
    }

    /// Returns failure-feedback attempts for fixture setup.
    pub(crate) fn agent_failure_feedback_attempts_mut_for_tests(
        &mut self,
    ) -> &mut BTreeMap<String, usize> {
        &mut self.agent.agent_turn_failure_feedback_attempts
    }

    /// Returns network action history for integration-test observation.
    pub(crate) fn agent_network_action_history_for_tests(
        &self,
    ) -> &BTreeMap<String, AgentNetworkActionHistory> {
        &self.agent.agent_turn_network_action_history
    }

    /// Exercises the network no-progress boundary without issuing HTTP in tests.
    #[cfg(test)]
    pub(crate) fn evaluate_and_record_network_action_for_tests(
        &mut self,
        turn: &AgentTurnRecord,
        action: &AgentAction,
        request: &str,
    ) -> Result<Option<ActionResult>> {
        let guarded = self.network_action_loop_guard_failure(turn, action, request)?;
        if guarded.is_none() {
            self.record_network_action_history(&turn.turn_id, action, request);
        }
        Ok(guarded)
    }

    /// Applies result guidance after a test action has entered network history.
    #[cfg(test)]
    pub(crate) fn append_network_action_progress_guidance_for_tests(
        &self,
        turn_id: &str,
        action: &AgentAction,
        result: &mut ActionResult,
    ) {
        self.append_network_action_progress_guidance(turn_id, action, result);
    }

    /// Returns whether one conversation retains a provider request baseline.
    pub(crate) fn agent_conversation_has_provider_request_chain_for_tests(
        &self,
        conversation_id: &str,
    ) -> bool {
        self.agent
            .agent_conversation_provider_request_chains
            .contains_key(conversation_id)
    }

    /// Observes the consumed sample fence without changing admission state.
    pub(crate) fn agent_turn_has_consumed_observed_input_for_tests(&self, turn_id: &str) -> bool {
        self.agent
            .agent_turn_observed_input_compaction_turns
            .contains(turn_id)
    }

    /// Returns loop-owned turn metadata for integration-test observation.
    pub(crate) fn agent_loop_turns_for_tests(&self) -> &BTreeMap<String, RuntimeAgentLoopTurn> {
        &self.agent.agent_loop_turns
    }

    /// Reports whether a process fixture still has a command-exit marker.
    pub(crate) fn agent_subshell_command_exit_is_pending_for_tests(&self, pane_id: &str) -> bool {
        self.agent
            .agent_subshell_command_exit_panes
            .contains(pane_id)
    }
}
use mez_agent::outcome::{
    ActionPresentationInput,
    RUNTIME_ACTION_ABANDONED_NOT_STARTED as runtime_action_abandoned_not_started_code,
    action_error_suffix as runtime_agent_action_error_suffix,
    action_has_runtime_visible_effect as runtime_agent_action_has_runtime_visible_effect,
    action_outcome_line,
    action_rejects_duplicate_success as runtime_agent_action_rejects_duplicate_success,
    action_result_is_suppressed_duplicate_file_mutation as runtime_action_result_is_suppressed_duplicate_file_mutation,
    action_summary, action_terminal_preview as runtime_agent_terminal_preview,
    batch_rationale_repeats_visible_text as runtime_agent_batch_rationale_repeats_visible_batch_text,
    batch_visible_action_texts as runtime_agent_batch_visible_action_texts,
    runtime_action_feedback_admission_reason, runtime_action_result_has_error_code,
    runtime_action_result_is_abandoned_unstarted, runtime_action_result_is_feedback_candidate,
    runtime_action_result_is_terminal_failure, runtime_action_status_name,
    runtime_action_type_is_local_unstarted_sibling, runtime_action_type_is_shell_backed,
    runtime_execution_can_feed_failure_to_model,
    runtime_execution_uses_unbounded_apply_patch_recovery, runtime_failure_feedback_attempt_keys,
    runtime_failure_feedback_status_line, runtime_loop_guard_failure_label,
    runtime_loop_guard_failure_summary_line, runtime_provider_audit_error_message,
    runtime_unrecovered_action_failure_output, runtime_unrecovered_failure_output_lines,
    runtime_unrecovered_failure_reason, runtime_validate_provider_completion_execution,
    runtime_validate_provider_completion_identity,
};
use mez_agent::subagent_task_output_for_execution;
use outcome::{
    runtime_agent_action_outcome_line, runtime_agent_action_summary, runtime_agent_context_command,
    runtime_agent_execution_failure_error, runtime_agent_finished_footer_line,
    runtime_agent_pending_approval_log_line, runtime_agent_shell_status,
};
use subagents::runtime_agent_pane_id;
use trace::{
    runtime_maap_message_content_type, runtime_spawn_json_agent_and_turn,
    runtime_subagent_display_label, runtime_subagent_result_status_label,
};

// Agent turn execution, provider polling, action dispatch, and approvals.
