//! Serialized application runtime state and cross-domain coordination.
//!
//! `RuntimeSessionService` coordinates seven private state-owning components
//! through typed operations and side-effect plans. This module also owns the
//! product runtime-directory, server-lock, peer-credential, and `MEZ` pane
//! environment rules. Concrete Tokio actors, Unix socket serving, terminal
//! loops, and workers live in `crate::host::async_runtime`; lower-domain state
//! transitions remain in the four lower workspace crates.

use mez_mux::presentation::{ClientViewRole, RenderedClientView};
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io::{Read, Write};
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::fs::{DirBuilderExt, FileTypeExt, MetadataExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use rustix::process::geteuid;
use serde_json::Value;

use crate::config::{
    ConfigFormat, ConfigLayer, ConfigMutation, ConfigMutationOperation, ConfigMutationValue,
    ConfigPaths, ConfigScope, EffectiveConfig, compose_effective_config, plan_config_mutation,
    validate_config_text,
};
#[cfg(test)]
use crate::control::handle_control_frames_for_connection;
use crate::control::{
    ApprovalDecisionScopePersistence, ControlConnectionState, ControlIdempotencyCache,
    PaneCaptureSource, approval_decide_scope_persistence, decode_control_frame,
    destination_target_checked_resolved, dispatch_control_request_cached,
    dispatch_control_request_for_client_with_agent_state,
    dispatch_control_request_for_client_with_agent_state_and_model_profiles,
    dispatch_control_request_for_client_with_config,
    dispatch_control_request_for_client_with_config_and_audit,
    dispatch_control_request_for_client_with_snapshot_context,
    dispatch_control_request_for_connection, dispatch_control_request_with_approvals,
    dispatch_control_request_with_approvals_and_audit, dispatch_control_request_with_captures,
    dispatch_control_request_with_mcp, dispatch_event_list_request,
    dispatch_snapshot_request_with_context_async, encode_control_body,
    frame_read_json_with_context, layout_state_json, pane_target_checked_resolved,
    parse_json_rpc_request, project_trust_state_filter_from_params, session_state_name,
    snapshot_id_for_idempotency_key, source_pane_target_checked_resolved,
    state_request_pane_list_window_ids, state_request_session_target_matches,
    unix_seconds_to_rfc3339, window_target_checked_resolved,
};
use crate::error::{MezError, Result};
use crate::host::terminal::{
    AttachedTerminalClientStepPlan, CopyMode, HostClipboard, MouseAction,
    MouseWindowActionFrameCell, TerminalClientLoopAction, TerminalClientLoopConfig,
    TerminalFrameContext, WindowFrameAction,
    render_attached_client_view_with_screen_and_row_resolvers, route_client_input_actions,
    window_frame_action_pillbox_cells, window_frame_pillbox_cells,
};
#[cfg(test)]
use crate::integrations::agent::actions::execute_mcp_action_through_runtime;
use crate::integrations::agent::actions::{
    execute_mcp_action_through_runtime_async, next_transcript_sequence,
};
use crate::integrations::agent::context::assemble_model_request;
use crate::integrations::agent::provider::{
    AsyncModelProvider, DeepSeekChatCompletionsProvider, OpenAiCompatibleChatCompletionsProvider,
    OpenAiResponsesProvider,
};
use crate::integrations::agent::slash::{
    AgentShellCommandOutcome, AgentShellRuntimeContext, execute_agent_shell_command_with_context,
};
use crate::integrations::agent::subagent::SUBAGENT_HUMAN_NAMES;
use crate::integrations::hooks::{
    FocusedShellExecutor, FocusedShellHookOutput, HookEvent, HookExecutionPlan,
    HookExecutionResult, HookExecutionStatus, HookFailure, HookFailureDecision, HookFailureKind,
    HookOnFailure, decide_hook_failure, execute_focused_shell_hook, execute_program_hook,
    hook_execution_audit_record, plan_event,
};
#[cfg(test)]
use crate::integrations::hooks::{
    FocusedShellHookDispatch, FocusedShellHookDispatchStatus, HookDefinition,
};
use crate::integrations::http::ReqwestProviderHttpTransport;
use crate::integrations::mcp::{
    McpStdioConnection, discover_streamable_http_mcp_server_with_auth_token,
    execute_streamable_http_exchange, spawn_stdio_mcp_connection,
};
#[cfg(test)]
use crate::protocol::event::encode_event_notification;
use crate::protocol::event::{
    EventAudience, EventKind, EventLog, EventVisibility, VisibleEvent, event_type_name,
};
use crate::protocol::message::decode_mmp_frame;
#[cfg(test)]
use crate::protocol::message::encode_mmp_body;
use crate::security::audit::{AuditActor, AuditDeferredWrite, AuditLog, AuditRecord};
use crate::security::auth::AuthStore;
use crate::security::project::{
    ProjectTrustStore, TrustDecision, default_trust_database_path, discover_existing_overlays,
    discover_project_root,
};
use crate::storage::registry::{SessionRecord, SessionRegistry};
#[cfg(test)]
use crate::storage::snapshot::SnapshotState;
use crate::storage::snapshot::{
    SessionSnapshotPayload, SnapshotAgentSession, SnapshotApprovalGrantMetadata,
    SnapshotApprovalRequestMetadata, SnapshotConfigDiagnostic, SnapshotConfigLayerMetadata,
    SnapshotCreationContext, SnapshotFrameSettings, SnapshotFrameState,
    SnapshotMcpExternalCapability, SnapshotMcpServerState, SnapshotMcpToolEffects,
    SnapshotMcpToolState, SnapshotPaneCapture, SnapshotRepository,
};
use crate::storage::transcript::AgentTranscriptStore;
use crate::ui::command::{
    CommandOutcome, bind_key_args, binding_config_key, execute_command,
    execute_mark_pane_ready_command, key_chord_notation,
};
use crate::ui::readline::{ReadlineInputDecoder, ReadlinePrompt, ReadlinePromptKind};
#[cfg(test)]
pub(crate) use agent::RuntimeMetadataEffectFamily;
#[cfg(test)]
pub(crate) use config::runtime_effective_provider_options;
use mez_agent::mcp::{
    McpApprovalSetting, McpExternalCapability, McpRegistry, McpServerKind, McpServerStatus,
    McpStartupPlan, McpStartupTransportPlan, McpToolCallPlan, McpToolCallRequest,
    McpToolCallResponse, McpToolEffects, McpToolState, mcp_tools_call_operation,
};
use mez_agent::memory::{MemoryRecord, MemoryScope, MemorySource, SessionMemoryStore};
#[cfg(test)]
use mez_agent::messaging::delivery_batch_json;
use mez_agent::messaging::{
    Envelope, MessageConnection, MessageService, MessageServiceSnapshot, Recipient, SenderIdentity,
    TaskResultPayload, TaskState, TaskStatusPayload, validate_mmp_payload_metadata,
};
use mez_agent::parse_slash_command;
use mez_agent::permissions::{
    ApprovalDecision, ApprovalGrant, ApprovalScope, ArgumentPolicy, BlockedApprovalQueue,
    BlockedApprovalRequest, BlockedApprovalState, CommandRule, CommandRuleScope,
    DEFAULT_COMMAND_SHELL_CLASSIFICATION, PathScopes, PermissionAuthorityChange, PermissionPolicy,
    RuleMatch, SessionApprovalStore, compare_approval_policy_authority,
    compare_permission_preset_authority, exact_command_sha256, normalize_exact_command_text,
};
use mez_agent::transcript::{AgentSessionMetadata, TranscriptEntry, TranscriptRole};
use mez_agent::{
    AGENT_PROMPT_PROFILE_NAME, AGENT_PROMPT_PROFILE_VERSION, ActionContentBlock, ActionResult,
    ActionStatus, AgentAction, AgentActionPayload, AgentContext, AgentLogLevel, AgentShellSession,
    AgentShellStore, AgentShellVisibility, AgentTurnExecution, AgentTurnLedger, AgentTurnRecord,
    AgentTurnState, AgentTurnTrigger, ContextBlock, ContextSourceKind, McpExecutionRequest,
    McpExecutionResponse, ModelProfile, ModelProfileOverrides, ModelRequest, ModelResponse,
    ModelTokenUsage, ModelTokenUsageKey, PaneReadinessState, ReadinessOverrideRevocation,
    decode_shell_output_transport_with_diagnostics, local_action_plan, network_action_plan,
    postprocess_shell_action_success_output, select_model_profile, shell_command_result_content,
    transcript_entries_for_execution,
};
use mez_agent::{
    AgentScheduler, DEFAULT_MAX_CONCURRENT_AGENTS, DEFAULT_MAX_QUEUED_BYTES,
    DEFAULT_MAX_QUEUED_TURNS, ScheduledWork, ScheduledWorkKind,
};
use mez_agent::{ApprovalPolicy, PermissionPreset, RuleDecision};
use mez_agent::{AsyncMcpActionExecutor, McpActionExecutor};
use mez_agent::{
    CooperationMode, SubagentProfile, SubagentScopeDeclaration, SubagentSpawnRequest,
    builtin_subagent_profiles,
};
use mez_agent::{
    EnvironmentSignature, MarkerToken, ShellClassification, ShellTransaction,
    ShellTransactionOutputTransport,
};
use mez_core::ids::{AgentId, ClientId, PaneId, SessionId, WindowId};
use mez_mux::clipboard::{
    ClipboardAuthorization, ClipboardDecision, ClipboardEffectIntent, ClipboardPasteSource,
    ClipboardPasteSourceKind, ClipboardPolicy, ClipboardWritePlan, TerminalClipboardOperation,
    plan_terminal_clipboard_request, select_clipboard_paste_source,
};
use mez_mux::command::{CommandInvocation, parse_command_sequence};
use mez_mux::copy::CopyModeKeyAction;
use mez_mux::copy::{CopyPosition, SearchDirection};
use mez_mux::input::{
    KeyBindings, KeyChord, KeyCode, MuxAction, PaneFocusDirection, WindowFocusTarget,
    key_chord_input_bytes,
};
use mez_mux::layout::{
    MIN_PANE_COLUMNS, MIN_PANE_ROWS, PaneGeometry, PaneNavigationDirection, PaneSizeSpec,
    ResizeAxis, ResizeDirection, Size, SplitDirection, new_window_pane_size, validate_pane_size,
};
use mez_mux::paste::{PasteBuffer, PasteBuffers};
use mez_mux::process::{
    ExitedPaneProcess, PaneExitStatus, PaneProcessManager, PaneProcessOutput,
    shell_command_from_argv,
};
use mez_mux::readline::ReadlineOutcome;
use mez_mux::session::{ClientRole, ClientState, Session};
use mez_mux::theme::{UiThemeDefinition, builtin_ui_theme_definition, resolve_ui_theme};
#[cfg(test)]
use mez_terminal::DEFAULT_PANE_TERM;
use mez_terminal::{TerminalClipboardRequest, TerminalOscEvent, TerminalScreen};

/// Coordinates the seven private application runtime components.
///
/// The coordinator itself owns no domain state. Each field is private to this
/// module and therefore visible only to runtime descendants under Rust's
/// normal module privacy rules; external callers interact through typed
/// service operations rather than a crate-visible state bag.
#[derive(Debug)]
pub struct RuntimeSessionService {
    /// Terminal presentation and attached-client interaction ownership.
    presentation: RuntimePresentationComponent,
    /// Pane process, terminal state, and shell-transaction ownership.
    process: RuntimeProcessComponent,
    /// Application-side agent execution ownership. Heap placement keeps its
    /// growing bounded indexes out of by-value runtime/actor handoff frames.
    agent: Box<RuntimeAgentComponent>,
    /// Repository and deferred external-effect ownership.
    persistence: RuntimePersistenceComponent,
    /// Control replay, messaging, and event-fanout ownership.
    control: RuntimeControlComponent,
    /// Concrete config, security, provider, trust, and hook bindings.
    integration: RuntimeIntegrationComponent,
    /// Pane-scoped external-editor leases, artifacts, and completions.
    external_editor: RuntimeExternalEditorComponent,
    /// Canonical mux session and application lifecycle metadata.
    session: RuntimeSessionComponent,
}

/// Exposes the agent module boundary.
///
/// The nested module keeps its implementation details isolated while this
/// declaration makes the boundary available to the crate.
mod agent;
#[cfg(test)]
pub(crate) use agent::token_budget::activity::RuntimeBudgetPolicyRevision;
#[allow(unused_imports)]
pub(crate) use agent::token_budget::activity::{
    RuntimeBudgetActivityFailure, RuntimeBudgetActivityPreparation, RuntimeBudgetActivityRead,
    RuntimeBudgetActivityWork, RuntimeBudgetEffectClaim, RuntimeBudgetFilesystemClaimPreparation,
    RuntimeBudgetNativeClaim, RuntimeBudgetNativeClaimPreparation, RuntimeBudgetNativeClaimWork,
    RuntimeBudgetPolicyNotice, RuntimeBudgetRootReport, RuntimeBudgetRootState,
    RuntimeBudgetStoredMessagePermit,
};
pub(crate) use agent::token_budget::admission_work::{
    RuntimeBudgetAdmissionWork, RuntimeBudgetHeldAttempt,
};
pub(crate) use agent::token_budget::auxiliary::RuntimeBudgetAuxiliarySource;
pub(crate) use agent::token_budget::provider_wait::RuntimeBudgetProviderCapture;
pub use agent::token_budget::request::RuntimeBudgetProviderSettlement;
#[cfg_attr(
    not(test),
    allow(
        unused_imports,
        reason = "concrete receipt driver is a downstream budget slice"
    )
)]
pub(crate) use agent::token_budget::request::{
    RuntimeBudgetAttemptAdmission, RuntimeBudgetAttemptWork, RuntimeBudgetIssuedAttempt,
    RuntimeBudgetReceiptWork, RuntimeBudgetRegisteredAttempt, RuntimeBudgetRequestOwner,
    RuntimeBudgetSendPermit, RuntimeBudgetUnusedAttempt,
};
// Staged human confirmation contract only; accounting internals stay private.
#[cfg_attr(
    not(test),
    allow(
        unused_imports,
        reason = "confirmation UI is a downstream budget slice"
    )
)]
pub(crate) use agent::token_budget::resolution::{
    RuntimeBudgetLegacyAccountStart, RuntimeBudgetLegacyChoice, RuntimeBudgetLegacyConfirmation,
    RuntimeBudgetLegacyDisclosure,
};
pub(crate) use agent::{
    RuntimeAgentComponent, RuntimeCompactionDeliveryObserver, RuntimeCompactionDispatchDelivery,
    RuntimeMessageActionAdmission, RuntimeMessageActionSource, RuntimePowerInhibitionStatus,
    RuntimePreparedTrackedMessage,
};
/// Exposes runtime agent provider dispatch and loop state records.
///
/// The nested module keeps provider-backed agent worker records out of the
/// central runtime service state.
mod agent_state;
/// Exposes the auto sizing module boundary.
///
/// The nested module keeps its implementation details isolated while this
/// declaration makes the boundary available to the crate.
mod auto_sizing;
/// Exposes the commands module boundary.
///
/// The nested module keeps its implementation details isolated while this
/// declaration makes the boundary available to the crate.
mod commands;
pub(crate) use commands::{
    LoopSourceRead, LoopSourceWork, RuntimeCompactionReplaySource, RuntimeReplayEpochAttempt,
    RuntimeReplayEpochCompletion, RuntimeReplayEpochPublication,
};
pub(crate) use commands::{RuntimeManualCompactionPreparation, RuntimeManualCompactionRequestWork};
/// Exposes the commands support module boundary.
///
/// The nested module keeps its implementation details isolated while this
/// declaration makes the boundary available to the crate.
mod commands_support;
pub(crate) use commands_support::{
    RuntimeTerminalControlRequest, RuntimeTerminalLayoutState, RuntimeTerminalSequence,
    RuntimeTerminalSequenceWork, RuntimeTerminalStatusWork,
};
/// Exposes the config module boundary.
///
/// The nested module keeps its implementation details isolated while this
/// declaration makes the boundary available to the crate.
mod config;
pub(crate) use config::{
    BubblewrapConfig, ConfiguredPermissions, ConfiguredSandboxEnvironment, ConfiguredSandboxGroups,
    NetworkPolicy, SandboxBackend, SandboxConfig, SandboxEnvironmentPolicy, SandboxNetworkMode,
    SandboxUnavailablePolicy, SeatbeltConfig, runtime_configured_permissions_from_config,
};
/// Exposes the control module boundary.
///
/// The nested module keeps its implementation details isolated while this
/// declaration makes the boundary available to the crate.
mod control;
pub(crate) use agent_state::RuntimeProviderPersistenceIssuance;
pub(crate) use control::{ProjectedConfigReload, StagedAuditRestore};
pub(crate) use control::{
    RuntimeOrderedForkDecision, RuntimeOrderedForkPublication, RuntimeOrderedForkWork,
    RuntimePreparedOrderedFork,
};

/// Lifecycle publication policy for pane teardown and topology-induced resizes.
/// An exact claim for a topology change does not claim observers.
#[derive(Clone, Copy)]
enum PaneCloseLifecycleOrigin {
    Ordinary,
    ClaimedBudgetClose,
    ClaimedBudgetSpawn,
    StagedTerminalSettlement,
}

impl PaneCloseLifecycleOrigin {
    fn for_spawn(budget_claimed: bool) -> Self {
        if budget_claimed {
            Self::ClaimedBudgetSpawn
        } else {
            Self::Ordinary
        }
    }
}

pub(crate) use control::ExternalEnrollmentWork;
pub(crate) use control::ExternalSourceEndWork;
pub(crate) use control::ExternalSourceRenewalWork;
pub(crate) use control::ExternalSourceRetirementWork;
pub(crate) use control::ExternalUsageBeginWork;
pub(crate) use control::ExternalUsageWork;
pub(crate) use control::RuntimeControlComponent;
pub(crate) use control::status::StatusControlWork;
#[cfg(target_os = "linux")]
pub(crate) use control::{ClassicCommit, ClassicObservation, ClassicObservationWork};
pub(crate) use control::{
    RuntimeAgentTranscriptContext, RuntimeAgentTranscriptSnapshot,
    execute_runtime_agent_prompt_history_work,
};
/// Exposes deferred runtime side-effect value types.
///
/// The nested module keeps side-effect planning records out of the central
/// runtime service state.
mod deferred;
/// Exposes runtime environment and pane environment value types.
///
/// The nested module keeps socket-directory and pane-environment contracts out
/// of the central runtime service state.
mod env;
/// Exposes runtime-owned external-editor sessions and private artifacts.
mod external_editor;
#[allow(
    unused_imports,
    reason = "target-specific external-editor adapters consume these contracts in dependent issues"
)]
pub(crate) use external_editor::{
    ExternalEditTarget, ExternalEditorCompletion, ExternalEditorSessionStart,
    RuntimeExternalEditorComponent, run_internal_editor_process,
};
/// Exposes runtime message and event fanout connection tables.
///
/// The nested module keeps socket delivery bookkeeping out of the central
/// runtime service state.
mod fanout;
/// Exposes the hook pipeline module boundary.
///
/// The nested module keeps its implementation details isolated while this
/// declaration makes the boundary available to the crate.
mod hook_pipeline;
/// Exposes the hook support module boundary.
///
/// The nested module keeps its implementation details isolated while this
/// declaration makes the boundary available to the crate.
mod hook_support;
/// Exposes the hooks module boundary.
///
/// The nested module keeps its implementation details isolated while this
/// declaration makes the boundary available to the crate.
mod hooks;
/// Exposes concrete product integration state ownership.
mod integration;
/// Owns optional Iroh endpoint construction and lifecycle.
mod iroh;
use mez_client::compression as iroh_compression;
/// Owns connection-local event worker supervision and bounded task settlement.
#[path = "iroh/event_task.rs"]
mod iroh_event_task;
/// Exposes the json module boundary.
///
/// The nested module keeps its implementation details isolated while this
/// declaration makes the boundary available to the crate.
mod json;
/// Owns the staged X11 forwarding contracts and security primitives.
///
/// The transport and session integration issues consume this foundation after
/// its wire, parser, credential, and authority-file invariants are established.
#[allow(dead_code, unused_imports)]
pub(crate) mod x11;
#[cfg(test)]
pub(crate) use integration::RuntimeClientRenderCompositionGate;
pub(crate) use integration::RuntimeIntegrationComponent;
/// Exposes the lifecycle module boundary.
///
/// The nested module keeps its implementation details isolated while this
/// declaration makes the boundary available to the crate.
mod lifecycle;
/// Exposes the pane_io module boundary.
///
/// The nested module keeps its implementation details isolated while this
/// declaration makes the boundary available to the crate.
mod pane_io;
/// Exposes operating-system Unix peer credential lookup.
mod peer_credentials;
/// Owns kernel lifetime anchors for connection-origin process evidence.
mod peer_process_lifetime;
pub(crate) use peer_process_lifetime::{
    UnixAncestryBudget, UnixAncestryWitness, UnixOriginProcess, UnixParentProcess,
    capture_unix_origin,
};
/// Couples Unix reads to native sender evidence without changing UID control.
mod unix_writer;
pub(crate) use unix_writer::{UnixOriginStream, enable_unix_writer_credentials};
mod persistence;
pub use persistence::RuntimeObjectiveMirrorStatus;
pub(crate) use persistence::{
    PresentationIndexRecoveryClaim, PresentationIndexRecoveryCompletion,
    RuntimeObjectiveMirrorWork, RuntimePersistenceComponent,
};
/// Exposes the processes module boundary.
///
/// The nested module keeps its implementation details isolated while this
/// declaration makes the boundary available to the crate.
mod processes;
/// Exact native cancellation shared with the outside-monitor custody owner.
pub(crate) use processes::native_cancellation::NativeActionCancellation;
// The dual-screen foundation is consumed incrementally by dependency-gated
// rendering, presentation, interaction, resize, and lifecycle refactors.
#[cfg(test)]
pub(crate) use processes::daemon_only_probe_key_for_tests;
#[allow(unused_imports)]
pub(crate) use processes::{
    BubblewrapEnvironmentProfile, PaneSurfaceKind,
    RUNTIME_APPLY_PATCH_SNAPSHOT_OBSERVATION_LIMIT_BYTES, RuntimeProcessComponent,
};
/// Exposes the render module boundary.
///
/// The nested module keeps its implementation details isolated while this
/// declaration makes the boundary available to the crate.
mod render;
pub(crate) use render::{
    RuntimeAgentPresentationResizeResult, RuntimeAgentPresentationResizeWork,
    RuntimeAgentShellDisplayOutput, RuntimeClientRenderSnapshot, RuntimePaneHarnessStatus,
    RuntimePresentationComponent, RuntimePresentationSettings, RuntimeStreamingSayProjectionResult,
    RuntimeStreamingSayProjectionWork, compose_client_render_snapshot,
    runtime_agent_shell_display_output, runtime_agent_shell_visibility,
};
/// Exposes the service module boundary.
///
/// The nested module keeps its implementation details isolated while this
/// declaration makes the boundary available to the crate.
mod service;
#[cfg(test)]
pub(crate) use service::coalesce_config_persistence_effects;
pub(crate) use service::{
    PreparedNativeCustodyContext, RuntimePreparedPromptOverlay,
    RuntimePromptHistoryPolicyObservation, RuntimePromptHistoryPolicyWork,
    RuntimePromptOverlayWork,
};
/// Exposes the types module boundary.
///
/// The nested module keeps its implementation details isolated while this
/// declaration makes the boundary available to the crate.
mod service_state;
/// Exposes mux-session and runtime lifecycle metadata ownership.
mod session;
pub(crate) use session::RuntimeSessionComponent;
/// Exposes the sockets module boundary.
///
/// The nested module keeps its implementation details isolated while this
/// declaration makes the boundary available to the crate.
mod sockets;
/// Exposes command-backed window status pill scheduling.
///
/// The nested module keeps status-polling configuration and cache state out of
/// the central runtime service state.
mod status_pills;
/// Exposes transport-neutral runtime event, transition, and side-effect types.
mod transitions;

pub(crate) use agent::{ProviderFailureRecoveryDecision, decide_provider_failure_recovery};
pub(crate) use agent::{
    RuntimeBookkeepingCandidate, RuntimeBookkeepingCandidateWork,
    RuntimeBookkeepingTranscriptReadWork,
};
pub(crate) use agent::{RuntimeProviderLogInput, execute_agent_provider_persistence_work};
#[cfg(test)]
pub(crate) use agent::{SessionTitleDenial, session_title_task_id};
#[cfg(test)]
pub(crate) use agent_state::RuntimeActiveTurnCompactionTrigger;
#[cfg(test)]
pub(crate) use agent_state::RuntimeExternalAcceptedResultObserverForTests;
pub(crate) use agent_state::RuntimeNativeShellJoinWitness;
pub use agent_state::{
    RuntimeAgentCompactionDispatch, RuntimeAgentCompactionTask, RuntimeAgentLoopContinuation,
    RuntimeAgentLoopState, RuntimeAgentLoopTurn, RuntimeAgentLoopTurnKind,
    RuntimeAgentProviderDispatch, RuntimeAgentProviderDispatchProvider, RuntimeAgentProviderTask,
    RuntimeAgentProviderWorkerOutcome, RuntimeAgentRememberDispatch, RuntimeAgentRememberTask,
    RuntimeAgentSessionTitleClaim, RuntimeAgentSessionTitleDispatch, RuntimeAgentSessionTitleTask,
};
pub(crate) use agent_state::{
    RuntimeAgentProviderPersistenceOutcome, RuntimeAgentProviderPersistenceWork,
    RuntimeApprovedExternalActionDispatch, RuntimeApprovedExternalActionOutcome,
    RuntimeApprovedExternalActionProgress, RuntimeApprovedMcpActionDispatch,
    RuntimeExternalBudgetCustody, RuntimeNativeShellDispatch, RuntimeNativeShellFailure,
    RuntimeNativeShellOutcome, RuntimeNativeShellProgress, RuntimeNativeShellWorkerProgress,
    RuntimeNativeWorkerRetirement,
};
pub(crate) use commands::SAVED_SESSION_OVERLAY_REFRESH_KEY;
pub(crate) use commands::{
    RuntimeAgentPromptProviderInfoRefresh, RuntimeProviderInfoRefreshOutcome,
    RuntimeProviderInfoRefreshWork, fetch_raw_provider_model_catalog,
};
pub(crate) use config::runtime_provider_config_from_config;
pub(crate) use deferred::AttachedClientClipboardWrite;
pub use deferred::AttachedClientStepApplication;
pub use env::{
    AuxiliarySocketKind, DEFAULT_SOCKET_NAME, MEZ_ENV_FIELD_SEPARATOR, RuntimeEnv, SocketDirectory,
    SocketDirectorySource,
};
pub use fanout::{RuntimeEventConnectionTable, RuntimeEventWakeup};
#[cfg(test)]
pub use fanout::{RuntimeEventFanoutSink, RuntimeFocusedShellHookRun, flush_runtime_event_wakeups};
#[cfg(test)]
use mez_agent::AutoSizingDecision as RuntimeAutoSizingDecision;
use mez_agent::{
    AutoSizingConfig as RuntimeAutoSizingConfig, AutoSizingDispatch as RuntimeAutoSizingDispatch,
    AutoSizingFallbackPolicy as RuntimeAutoSizingFallbackPolicy,
    AutoSizingTargetProfile as RuntimeAutoSizingTargetProfile, DEFAULT_AUTO_SIZING_FALLBACK_POLICY,
    DEFAULT_AUTO_SIZING_ROUTER_PROFILE, ModelPreset as RuntimeModelPreset,
    ProviderConfig as RuntimeProviderConfig, ProviderRegistry as RuntimeProviderRegistry,
};
use mez_mux::process::PaneProcessEnvironment as PaneEnvironment;
use pane_io::{ActivePanePipe, PaneExitRecord, StoppedPanePipe};
pub use pane_io::{
    PaneExitUpdate, PaneInputDispatch, PaneOutputUpdate, PaneProcessStart, PaneResizeUpdate,
};
#[cfg(test)]
pub(crate) use processes::execute_native_shell_dispatch;
pub(crate) use processes::execute_native_shell_dispatch_with_progress;
pub(crate) use processes::execute_pane_status_provider_launch;
pub(crate) use render::RuntimeClientRenderIdentity;
pub use service_state::{
    DEFAULT_AGENT_ACTION_FAILURE_RETRY_LIMIT, DEFAULT_AGENT_COMPACTION_RAW_RETENTION_PERCENT,
    DEFAULT_AGENT_LOOP_LIMIT, DEFAULT_AGENT_PEER_MESSAGE_LOOP_LIMIT, DEFAULT_AGENT_ROUTING,
    DEFAULT_MAX_ROOT_SUBAGENTS, DEFAULT_MAX_SUBAGENT_DEPTH, DEFAULT_MAX_SUBAGENT_PANES_PER_WINDOW,
    DEFAULT_MAX_SUBAGENTS_PER_SUBAGENT, DEFAULT_PTY_READ_LIMIT_BYTES, DEFAULT_SUBAGENT_WAIT_POLICY,
    RuntimeAgentPromptTurnStart, RuntimeAgentTurnStop, RuntimeConfigApplyReport,
    RuntimeLifecycleState, RuntimeRegistryUpdatePlan, RuntimeShellTransactionTimerKind,
    RuntimeShellTransactionTimerRef, SubagentWaitPolicy,
};
use service_state::{
    JoinedSubagentDependency, RuntimeAgentCopyOutput, RuntimeAgentModifiedFileSummary,
    RuntimeAgentPromptInput, RuntimeCommandBinding, RuntimeSubagentLineage,
};
pub(crate) use service_state::{
    RuntimeAgentCommandAsyncOutcome, RuntimeAgentCommandAsyncWork, RuntimeAgentCommandDispatch,
    RuntimeAgentCommandLifecyclePhase, RuntimeAgentCommandPrepared,
    RuntimeAgentHistoryPreparationDispatch, RuntimeAgentPromptHistoryDispatch,
    RuntimeAgentPromptOverlayDispatch, RuntimeAgentProviderPreparationOutcome,
    RuntimeAgentProviderPreparationWork, RuntimeDirectResumeProjection,
    RuntimeDirectResumeProjectionWork, RuntimeDirectResumeRead, RuntimeMcpDiscoveryOutcome,
    RuntimeMcpDiscoverySuccess, RuntimePersistentSubagent, RuntimeRecordBrowserRefreshDispatch,
    RuntimeRecordBrowserRefreshIntent, RuntimeRecordBrowserRefreshOutcome,
    RuntimeRecordBrowserRefreshWork,
};
pub use sockets::{
    apply_registry_update, apply_registry_update_async, authenticated_unix_peer_uid,
    auxiliary_socket_path_for_control_socket, bind_control_socket, current_effective_uid,
    default_socket_directory, ensure_private_socket_directory, pane_environment_with_term,
    prune_stale_socket_files_in_directory, socket_path_for_name,
};
#[cfg(test)]
pub use sockets::{
    authorize_unix_peer, authorize_unix_peer_raw_fd, authorize_unix_peer_uid, pane_environment,
};
pub(crate) use sockets::{hosted_session_socket_path, validate_socket_name};
pub(crate) use status_pills::{
    MAX_CONCURRENT_PANE_STATUS_PROVIDERS, RuntimePaneStatusProviderCancellation,
};
use status_pills::{
    RuntimePaneStatusProviderCache, RuntimeStatusPillCache, RuntimeStatusPillDefinition,
    runtime_status_pill_definitions_from_config,
};
pub use status_pills::{
    RuntimePaneStatusProviderEvent, RuntimePaneStatusProviderRefreshPlan, RuntimeStatusPillEvent,
    RuntimeStatusPillRefreshPlan, execute_runtime_status_pill_refresh_plan_with_cancellation,
};
#[cfg(test)]
pub(crate) use transitions::MAX_CLIENT_CLIPBOARD_BYTES;
pub(crate) use transitions::MAX_RUNTIME_EVENT_BATCH_EVENTS;
pub use transitions::{
    AgentCompactionEvent, AgentProviderEvent, AgentRememberEvent, AgentSessionTitleEvent,
    AgentSessionTitleOutcome, AsyncHookEvent, ClientClipboardWrite, ClientEvent,
    HostClipboardEvent, HostClipboardPasteTarget, PaneEvent, PaneForegroundProcessObservation,
    PaneProcessEvent, PaneProcessInstance, PaneProcessIoEffect, PersistenceEvent,
    PersistenceTarget, PersistenceWriteMode, PresentationAppendFailureStage,
    PresentationFailureEvidence, ProcessEvent, RenderInvalidationReason, RuntimeEvent,
    RuntimeEventBatch, RuntimeEventIngressReport, RuntimeNativeFilesystemOffer, RuntimeSideEffect,
    RuntimeTimerKey, RuntimeTimerKind, RuntimeTransition, SessionArchiveOperation, ShutdownEvent,
    TimerEvent, TranscriptWriteFailureEvidence,
};
pub(crate) use transitions::{HookCompletionReceipt, ProgramHookContinuation};

pub(crate) use auto_sizing::runtime_execute_auto_sizing_with_async_provider;
#[cfg(test)]
pub(crate) use auto_sizing::runtime_execute_auto_sizing_with_provider;

use commands_support::{
    execute_runtime_command_sequence, execute_runtime_command_sequence_async,
    runtime_add_command_rule, runtime_apply_persisted_config_mutation_batch,
    runtime_approval_command, runtime_approval_policy_name, runtime_bypass_approvals_command,
    runtime_list_command_rules_display, runtime_mcp_retry_event_payload,
    runtime_parse_approval_policy, runtime_parse_permission_preset, runtime_paste_bytes,
    runtime_permission_preset_name, runtime_permissions_command, runtime_primary_config_path,
    runtime_remove_command_rule, runtime_set_theme_command, runtime_write_agent_context_for_pane,
    runtime_write_agent_copy_output_for_pane, runtime_write_agent_patches_for_pane,
    runtime_write_agent_trace_log_for_pane,
};
pub(crate) use config::ActiveTurnSleepInhibition;
pub(crate) use config::{
    EXTERNAL_EDITOR_MAX_CANDIDATES, PeerMessageLogMode, RuntimeExternalEditorConfig,
    RuntimeIrohAddressLookupPolicy, RuntimeIrohCompressionCodec, RuntimeIrohIdentityPolicy,
    RuntimeIrohRelayPolicy, RuntimeIrohTransportPolicy, RuntimeIrohX11Policy,
    external_editor_argument_contains_ascii_control,
    runtime_agent_peer_message_log_mode_from_config, runtime_audit_log_from_config,
    runtime_external_editor_config_from_config, runtime_iroh_transport_policy_from_config,
    runtime_peer_message_presentation_is_markdown, runtime_peer_message_presentation_is_visible,
    runtime_validate_key_binding_collisions,
};
use config::{
    RUNTIME_LATENCY_PREFERENCES, json_escape, optional_i32_json, runtime_active_key_preset,
    runtime_active_turn_sleep_inhibition_from_config,
    runtime_agent_action_failure_retry_limit_from_config, runtime_agent_auto_sizing_from_config,
    runtime_agent_compaction_raw_retention_percent_from_config,
    runtime_agent_custom_system_prompt_from_config, runtime_agent_enabled_actions_from_config,
    runtime_agent_loop_limit_from_config, runtime_agent_native_shell_timeout_ms_from_config,
    runtime_agent_peer_message_loop_limit_from_config,
    runtime_agent_personality_profiles_from_config, runtime_agent_root_routing_policy_from_config,
    runtime_agent_routing_from_config, runtime_agent_session_title_policy_from_config,
    runtime_agent_turn_start_hook_payload, runtime_agent_turn_timeout_ms_from_config,
    runtime_always_exposed_mcp_servers_from_config, runtime_approval_decision_name_to_kind,
    runtime_audit_config_present, runtime_blocked_approval_request,
    runtime_chord_from_binding_config_key, runtime_command_bindings_from_effective,
    runtime_config_apply_event_payload, runtime_config_method_applies_to_live_service,
    runtime_default_agent_personality_from_config, runtime_default_models_for_provider,
    runtime_fit_status_line, runtime_history_limit_from_config,
    runtime_history_rotate_lines_from_config, runtime_hook_definitions_from_config,
    runtime_hook_target_pane_id, runtime_host_clipboard_from_config,
    runtime_key_bindings_from_config, runtime_key_preset_definition_from_value,
    runtime_marker_for_action, runtime_max_concurrent_agents_from_config,
    runtime_max_queued_agent_bytes_from_config, runtime_max_queued_agent_turns_from_config,
    runtime_max_root_subagents_from_config, runtime_max_subagent_depth_from_config,
    runtime_max_subagent_panes_per_window_from_config,
    runtime_max_subagents_per_subagent_from_config, runtime_mcp_error_code,
    runtime_mcp_registry_from_config, runtime_message_recipient, runtime_model_command_args,
    runtime_model_override_scope_for_args, runtime_model_override_scope_name,
    runtime_model_profile_display, runtime_pane_frame_position_from_config,
    runtime_pane_frame_style_from_config, runtime_pane_frame_template_from_config,
    runtime_pane_frame_visible_fields_from_config, runtime_pane_frames_enabled_from_config,
    runtime_path_under_project_root, runtime_permission_decision_hook_payload,
    runtime_permission_request_hook_payload, runtime_post_mcp_hook_payload,
    runtime_post_shell_hook_payload, runtime_pre_mcp_hook_payload, runtime_pre_shell_hook_payload,
    runtime_preset_registry_from_config, runtime_project_root_param,
    runtime_project_trust_record_json, runtime_provider_auth_refresh_leeway_seconds_from_config,
    runtime_provider_error_retry_policy_from_config, runtime_provider_registry_from_config,
    runtime_random_marker_token, runtime_saved_session_retention_policy_from_config,
    runtime_shell_mode_from_config, runtime_string_array_json,
    runtime_subagent_profiles_from_config, runtime_subagent_wait_policy_from_config,
    runtime_terminal_agent_log_timestamps_from_config,
    runtime_terminal_agent_wrap_column_cap_from_config, runtime_terminal_clipboard_from_config,
    runtime_terminal_completion_attention_flashing_from_config,
    runtime_terminal_cursor_blink_from_config,
    runtime_terminal_cursor_blink_interval_ms_from_config,
    runtime_terminal_cursor_style_from_config, runtime_terminal_emoji_width_from_config,
    runtime_terminal_enhanced_keyboard_reporting_from_config,
    runtime_terminal_reduced_motion_from_config,
    runtime_terminal_render_rate_limit_fps_from_config,
    runtime_terminal_resize_debounce_ms_from_config,
    runtime_terminal_shell_output_preview_lines_from_config,
    runtime_terminal_streaming_output_from_config, runtime_terminal_term_from_config,
    runtime_terminal_zen_focus_label_duration_ms_from_config,
    runtime_terminal_zen_mode_from_config, runtime_trust_decision_name,
    runtime_trust_decision_param, runtime_user_prompt_hook_payload,
    runtime_validate_latency_preference, runtime_window_frame_position_from_config,
    runtime_window_frame_right_status_template_from_config, runtime_window_frame_style_from_config,
    runtime_window_frame_template_from_config, runtime_window_frame_visible_fields_from_config,
    runtime_window_frames_enabled_from_config,
};
pub use config::{runtime_effective_config_value, runtime_ui_theme_from_config};
pub(crate) use config::{runtime_message_recipient_decision, runtime_message_scope};

/// Builds the client machine's clipboard adapter from its local effective configuration.
pub(crate) fn runtime_client_host_clipboard_from_config(
    root: &serde_json::Value,
) -> Result<crate::host::terminal::HostClipboard> {
    config::runtime_host_clipboard_from_config(root)
}
#[cfg(test)]
use hook_support::run_external_shell_hook_command;
use hook_support::{
    RuntimeFocusedShellPaneExecutor, RuntimeMcpActionExecutor,
    focused_shell_pre_action_failed_result, focused_shell_pre_action_timeout_result,
    runtime_hook_event_for_lifecycle, runtime_hook_event_name,
};
#[cfg(test)]
pub(crate) use iroh::{
    MEZZANINE_IROH_ALPN, MEZZANINE_IROH_EVENT_STREAM_V3_PREFACE,
    MEZZANINE_IROH_EVENT_STREAM_V4_PREFACE, MEZZANINE_IROH_EVENT_STREAM_V5_PREFACE,
};
pub(crate) use iroh::{
    MEZZANINE_IROH_EVENT_STREAM_PREFACE, MEZZANINE_IROH_EVENT_STREAM_V2_PREFACE,
    RuntimeIrohBindError, RuntimeIrohConnectionGuard, RuntimeIrohConnectionQualitySnapshot,
    RuntimeIrohDiagnostics, RuntimeIrohDiagnosticsSnapshot, RuntimeIrohEndpoint,
    RuntimeIrohShutdownHandle, bind_runtime_iroh_client_endpoint, bind_runtime_iroh_endpoint,
    build_runtime_iroh_control_service, classify_runtime_iroh_connection_quality,
    serve_host_routed_iroh_event_stream,
};
pub(crate) use iroh_compression::{
    IrohCompressionBridge, IrohCompressionMetrics, IrohCompressionPolicy, IrohFrameCompressionMode,
    IrohStreamDecoder, IrohStreamEncoder,
};
pub(crate) use iroh_event_task::{IrohEventTask, merge_event_result as merge_iroh_event_result};
pub(crate) use json::current_unix_millis;
pub(crate) use json::runtime_json_rpc_error;
use json::{
    RuntimeSubagentModelProfiles, agent_shell_visibility_json_name, agent_state_control_method,
    current_unix_seconds, mouse_action_name, mux_action_command_prompt_prefill, mux_action_name,
    optional_path_json, optional_string_json, pane_navigation_direction, rendered_client_view_json,
    runtime_agent_shell_command_response_json, runtime_agent_shell_deferred_command_response_json,
    runtime_agent_shell_prompt_turn_response_json, runtime_agent_shell_stop_response_json,
    runtime_agent_turn_duration_display, runtime_agent_turn_state_json,
    runtime_agent_turn_state_name, runtime_command_outcomes_json, runtime_cooperation_mode,
    runtime_cooperation_mode_name, runtime_copy_position_for_view,
    runtime_execution_ready_for_provider_continuation, runtime_hook_execution_status_name,
    runtime_initialize_requested_observer, runtime_initialize_requested_primary,
    runtime_initialize_terminal_size, runtime_json_bool_field, runtime_json_creation_command,
    runtime_json_input_bytes, runtime_json_optional_client_size, runtime_json_optional_size_field,
    runtime_json_optional_view_offset, runtime_json_size, runtime_json_start_directory,
    runtime_json_string_field, runtime_json_terminal_step_render_if_changed, runtime_json_value,
    runtime_mezzanine_error_code, runtime_mutating_method, runtime_pane_by_id,
    runtime_pane_readiness_state_name, runtime_split_direction, runtime_subagent_placement_mode,
    runtime_subagent_spawn_request, runtime_subagent_state_json, runtime_terminal_step_result_json,
};
use mez_agent::turn_state_from_action_results as runtime_agent_turn_state_from_action_results;
use service_state::{
    BlockedAgentApprovalRef, MouseResizeDragState, MouseSelectionDragState, PaneDescriptor,
    PendingFocusedShellHookContinuation, PendingFocusedShellHookTransaction,
    PendingProgramHookContinuation, RunningShellTransactionKind, RunningShellTransactionRef,
    RuntimeAgentPersonalityProfile, RuntimeAgentPreShellHookCompletion,
    RuntimeEnvironmentEvidenceCacheKey, RuntimeHookPipelineBlock, RuntimeHookPipelineDecision,
    RuntimeHttpMcpTransportState, RuntimeMcpRetryReport, RuntimeModelProfileOverrideScope,
    RuntimePathResolutionCacheKey, RuntimeSandboxFailureAssessment, RuntimeSandboxFallbackAudit,
    RuntimeShellTransactionActionFailure,
};
pub(crate) use service_state::{RuntimeMcpTransport, RuntimeMcpTransportSet};
#[cfg(test)]
use sockets::effective_uid;
#[cfg(test)]
use sockets::unix_peer_uid;
use sockets::{ensure_absolute, ensure_no_mez_separator};

pub(crate) use service_state::{
    RuntimeConfigAffectedSubsystems, RuntimePreparedConfigReload,
    RuntimeSnapshotControlAsyncOutcome, RuntimeSnapshotControlAsyncWork,
    RuntimeSnapshotControlAsyncWorkKind, RuntimeSnapshotOwnedCreationContext,
    RuntimeSubagentPlacement,
};

/// Exposes the tests module boundary.
///
/// The nested module keeps its implementation details isolated while this
/// declaration makes the boundary available to the crate.
#[cfg(test)]
mod tests;

#[cfg(test)]
pub(crate) use tests::actions::mcp_cancellation::provider_refusal::{
    claim_counted_mcp_archive_fixture, execute_counted_fixture_call,
};
#[cfg(test)]
pub(crate) use tests::effective_uid_for_tests;

/// Exact filesystem actor/producer contracts used by host orchestration.
pub(crate) mod native_filesystem;
