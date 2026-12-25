//! Typed event and side-effect model for the async runtime boundary.
//!
//! `RuntimeSessionService` remains the serialized synchronous state owner, while
//! Tokio adapters deliver typed events and execute the ordered side effects
//! returned by transitions. Keeping this vocabulary independent of actor
//! request transport prevents ad hoc command channels and gives tests a stable
//! shape for event ordering across synchronous and asynchronous adapters.

use crate::integrations::hooks::{HookExecutionPlan, HookExecutionResult};
use crate::runtime::RuntimeRegistryUpdatePlan;
use crate::security::audit::AuditRetentionPolicy;
use crate::storage::registry::SessionRegistry;
use crate::storage::token_usage::{TokenUsageEvent, TokenUsageStore};
use crate::storage::transcript::AgentTranscriptStore;
use mez_agent::transcript::AgentSessionMetadata;
use mez_agent::{AgentTurnExecution, ModelResponse};
use mez_core::ids::{AgentId, ClientId};
use mez_mux::layout::Size;
use mez_mux::presentation::AttachedTerminalOutputModes;
use mez_mux::process::ShellInputDelivery;
use mez_terminal::TerminalStyleSpan;
use std::fmt;
use std::path::PathBuf;

/// Maximum UTF-8 payload accepted for one transient client clipboard write.
pub const MAX_CLIENT_CLIPBOARD_BYTES: usize = 8 * 1024 * 1024;

/// Writer evidence bound to the original callback membership and order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PresentationFailureEvidence {
    attempts: Box<[u64]>,
    evidence: mez_transcript_store::store::PresentationRecoveryEvidence,
}

impl PresentationFailureEvidence {
    pub(crate) fn recorded(
        attempts: &[u64],
        pending: mez_transcript_store::store::PendingRecordedPresentation,
    ) -> Self {
        Self {
            attempts: attempts.into(),
            evidence: mez_transcript_store::store::PresentationRecoveryEvidence::Recorded(pending),
        }
    }

    /// Capture the attempt order at the physical writer's result boundary.
    pub(crate) fn capture(
        attempts: &[u64],
        failure: &mez_transcript_store::store::PresentationAppendFailure,
    ) -> Option<Self> {
        Some(Self {
            evidence: failure.recovery_evidence()?,
            attempts: attempts.into(),
        })
    }

    pub(crate) fn qualify(
        self,
        attempts: &[u64],
    ) -> Option<mez_transcript_store::store::PresentationRecoveryEvidence> {
        (self.attempts.as_ref() == attempts).then_some(self.evidence)
    }
}

/// One connection-local clipboard write addressed to an exact Iroh client.
///
/// The payload deliberately has no derived `Debug` representation so terminal
/// selections cannot leak through actor diagnostics or assertion failures.
#[derive(Clone, PartialEq, Eq)]
pub struct ClientClipboardWrite {
    sequence: u64,
    content: String,
}

impl ClientClipboardWrite {
    /// Creates a bounded clipboard write, rejecting payloads above the protocol cap.
    pub(crate) fn new(sequence: u64, content: String) -> Option<Self> {
        (content.len() <= MAX_CLIENT_CLIPBOARD_BYTES).then_some(Self { sequence, content })
    }

    /// Returns the route-local monotonic transfer sequence.
    pub const fn sequence(&self) -> u64 {
        self.sequence
    }

    /// Returns the clipboard payload for transient wire encoding.
    pub fn content(&self) -> &str {
        self.content.as_str()
    }

    /// Returns the UTF-8 payload length without exposing its contents.
    pub fn byte_len(&self) -> usize {
        self.content.len()
    }
}

impl fmt::Debug for ClientClipboardWrite {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ClientClipboardWrite")
            .field("sequence", &self.sequence)
            .field("byte_len", &self.content.len())
            .finish()
    }
}

pub use mez_managed_handoff::PaneProcessInstance;

/// One I/O operation targeted to an exact adapter-owned pane process.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PaneProcessIoEffect {
    /// Acquires exclusive generated-input ownership for one shell transaction.
    AcquireShellInputLease {
        /// Opaque transaction marker that owns the lease.
        owner_id: String,
    },
    /// Releases ownership when the matching transaction settles or is revoked.
    ReleaseShellInputLease {
        /// Opaque transaction marker that must match the active owner.
        owner_id: String,
    },
    /// Write ordinary input bytes.
    WriteInput { bytes: Vec<u8> },
    /// Write typed generated shell input without losing delivery semantics.
    WriteShellInput { delivery: ShellInputDelivery },
    /// Cancel the unsent tail of one matching generated shell delivery.
    CancelShellInput {
        /// Transaction-scoped delivery identity to discard.
        delivery_id: String,
        /// Only the generation-bound worker may consume this cancellation.
        exact_process: bool,
    },
    /// Write input bytes ahead of already queued input for this instance.
    WriteInputPriority { bytes: Vec<u8> },
    /// Resize this process's PTY.
    Resize { size: Size },
    /// Observe the foreground process at a bootstrap certification boundary.
    ///
    /// At start the worker captures the persistent receiver before payload
    /// release. At completion it waits for that receiver's process group
    /// instead of returning periodic metadata that may describe the isolated
    /// bootstrap child.
    ObserveForegroundProcess {
        /// Correlation token bound to the pending runtime certification.
        observation_id: String,
        /// Process group awaited for completion certification, or `None` when
        /// capturing the persistent receiver at the start boundary.
        expected_process_group_id: Option<u32>,
    },
    /// Terminate this exact process instance.
    Terminate { force: bool },
}

impl PaneProcessIoEffect {
    /// Tests input arbitration without granting process or execution authority.
    ///
    /// Lease controls are reduced by the actor; only the matching transaction's
    /// generated input/cancellation and independent urgent process work may pass
    /// foreign input while that transaction owns the exact process lease.
    pub(crate) fn allowed_by_shell_input_lease(&self, owner: Option<&str>) -> bool {
        let Some(owner) = owner else {
            return true;
        };
        match self {
            Self::AcquireShellInputLease { .. }
            | Self::ReleaseShellInputLease { .. }
            | Self::WriteInputPriority { .. }
            | Self::Terminate { .. }
            | Self::ObserveForegroundProcess { .. } => true,
            Self::WriteShellInput { delivery } => delivery.delivery_id.as_deref() == Some(owner),
            Self::CancelShellInput { delivery_id, .. } => delivery_id == owner,
            Self::WriteInput { .. } | Self::Resize { .. } => false,
        }
    }
}

/// Result of one explicitly correlated foreground-process observation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PaneForegroundProcessObservation {
    /// Correlation token copied from the observation side effect.
    pub observation_id: String,
    /// Foreground process display name when the host supplied one.
    pub process_name: Option<String>,
    /// Last foreground process group observed before the bounded wait ended.
    pub process_group_id: Option<u32>,
    /// Foreground process current working directory when known.
    pub current_working_directory: Option<String>,
    /// Host observation failure when the PTY could not be queried.
    pub error: Option<String>,
}

/// Pane-process event carrying the instance identity assigned at handoff.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PaneProcessEvent {
    /// PTY output or completion from one pane worker.
    Pane(PaneEvent),
    /// Lifecycle output from one pane worker.
    Process(ProcessEvent),
    /// A generated shell write failed for one explicitly bound transaction.
    ShellTransactionWriteFailed {
        /// Original input-lease marker, not the pane's current owner.
        marker: String,
        /// Bounded I/O or framing diagnostic, without input bytes.
        error: String,
    },
    /// Correlated foreground metadata requested by serialized runtime state.
    ForegroundProcessObservation(PaneForegroundProcessObservation),
}

/// Source of a runtime event entering the single-owner session actor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RuntimeEvent {
    /// An attached client produced input, resized, disconnected, or changed
    /// render readiness.
    Client(ClientEvent),
    /// A pane PTY produced output or completed a pane-side I/O operation.
    Pane(PaneEvent),
    /// A process lifecycle observer reported spawn, exit, or failure state.
    Process(ProcessEvent),
    /// An adapter-owned pane process emitted an instance-scoped event.
    PaneProcess {
        /// Exact adapter ownership lifetime that emitted the event.
        instance: PaneProcessInstance,
        /// Pane or process event produced by that worker.
        event: PaneProcessEvent,
    },
    /// An agent provider task completed or failed outside the runtime actor.
    AgentProvider(AgentProviderEvent),
    /// A native shell worker completed outside the runtime actor.
    NativeShell(crate::runtime::RuntimeNativeShellOutcome),
    /// A native shell worker observed a newer bounded output preview.
    NativeShellProgress(crate::runtime::RuntimeNativeShellProgress),
    /// An approved external worker observed a newer safe semantic projection.
    ApprovedExternalActionProgress(crate::runtime::RuntimeApprovedExternalActionProgress),
    /// A model-backed conversation compaction completed or failed outside the
    /// runtime actor.
    AgentCompaction(AgentCompactionEvent),
    /// A model-backed durable memory generation task completed or failed
    /// outside the runtime actor.
    AgentRemember(AgentRememberEvent),
    /// A turn-less generated session-title request completed or failed outside
    /// the runtime actor.
    AgentSessionTitle(AgentSessionTitleEvent),
    /// A hook worker task completed or failed outside the runtime actor.
    Hook(AsyncHookEvent),
    /// A persistence worker completed or failed a write outside the runtime actor.
    Persistence(PersistenceEvent),
    /// A bounded host-clipboard worker completed outside the runtime actor.
    HostClipboard(HostClipboardEvent),
    /// A command-backed status-pill worker completed outside the runtime actor.
    StatusPill(crate::runtime::RuntimeStatusPillEvent),
    /// A sandboxed pane-scoped status provider completed outside the runtime actor.
    PaneStatusProvider(crate::runtime::RuntimePaneStatusProviderEvent),
    /// A runtime-owned timer fired.
    Timer(TimerEvent),
    /// The supervisor requested runtime shutdown.
    #[allow(
        dead_code,
        reason = "transition taxonomy is consumed by the serialized runtime actor"
    )]
    Shutdown(ShutdownEvent),
}

impl RuntimeEvent {
    /// Returns the stable event-family name used in trace output and tests.
    pub const fn family(&self) -> &'static str {
        match self {
            Self::Client(_) => "client",
            Self::Pane(_) => "pane",
            Self::Process(_) => "process",
            Self::PaneProcess { .. } => "pane_process",
            Self::AgentProvider(_) => "agent_provider",
            Self::NativeShell(_) => "native_shell",
            Self::NativeShellProgress(_) => "native_shell_progress",
            Self::ApprovedExternalActionProgress(_) => "approved_external_action_progress",
            Self::AgentCompaction(_) => "agent_compaction",
            Self::AgentRemember(_) => "agent_remember",
            Self::AgentSessionTitle(_) => "agent_session_title",
            Self::Hook(_) => "hook",
            Self::Persistence(_) => "persistence",
            Self::HostClipboard(_) => "host_clipboard",
            Self::StatusPill(_) => "status_pill",
            Self::PaneStatusProvider(_) => "pane_status_provider",
            Self::Timer(_) => "timer",
            Self::Shutdown(_) => "shutdown",
        }
    }
}

/// Event emitted by an attached primary or observer client task.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClientEvent {
    /// Raw input bytes received from a client terminal.
    #[allow(
        dead_code,
        reason = "transition taxonomy is consumed by the serialized runtime actor"
    )]
    Input {
        /// Attached client identity.
        client_id: ClientId,
        /// Input bytes in terminal order.
        bytes: Vec<u8>,
    },
    /// Client terminal size changed.
    #[allow(
        dead_code,
        reason = "transition taxonomy is consumed by the serialized runtime actor"
    )]
    Resize {
        /// Attached client identity.
        client_id: ClientId,
        /// New terminal size.
        size: Size,
    },
    /// Host terminal reported that its size may have changed.
    ResizeSignal {
        /// Attached client identity.
        client_id: ClientId,
    },
    /// Client output became writable after prior backpressure.
    #[allow(
        dead_code,
        reason = "transition taxonomy is consumed by the serialized runtime actor"
    )]
    OutputReady {
        /// Attached client identity.
        client_id: ClientId,
    },
    /// Client detached or its terminal file descriptors were closed.
    Disconnected {
        /// Attached client identity.
        client_id: ClientId,
        /// Human-readable disconnect reason.
        reason: String,
    },
}

/// Event emitted by a pane PTY driver task.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PaneEvent {
    /// A pane produced PTY output bytes.
    Output {
        /// Pane identity.
        pane_id: String,
        /// Bytes in PTY read order.
        bytes: Vec<u8>,
    },
    /// A previous pane write completed successfully.
    InputWritten {
        /// Pane identity.
        pane_id: String,
        /// Number of bytes accepted by the PTY.
        bytes: usize,
    },
    /// A pane write failed.
    WriteFailed {
        /// Pane identity.
        pane_id: String,
        /// Human-readable I/O failure.
        error: String,
    },
    /// A pane resize was applied to the PTY.
    Resized {
        /// Pane identity.
        pane_id: String,
        /// New visible PTY size.
        size: Size,
    },
    /// The pane worker observed foreground process metadata for title refresh.
    ForegroundProcess {
        /// Pane identity.
        pane_id: String,
        /// Foreground process display name.
        process_name: String,
        /// Foreground process group id.
        process_group_id: u32,
        /// Current working directory of the foreground process when known.
        current_working_directory: Option<String>,
    },
}

/// Event emitted by a process lifecycle watcher.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProcessEvent {
    /// A pane process started.
    #[allow(
        dead_code,
        reason = "transition taxonomy is consumed by the serialized runtime actor"
    )]
    Spawned {
        /// Pane identity.
        pane_id: String,
        /// Operating-system process id when known.
        pid: Option<u32>,
    },
    /// A pane process exited.
    Exited {
        /// Pane identity.
        pane_id: String,
        /// Operating-system process id for the exiting pane process when known.
        primary_pid: Option<u32>,
        /// Exit status code when available.
        exit_code: Option<i32>,
        /// Signal name or number when available.
        signal: Option<String>,
    },
    /// Process lifecycle management failed.
    Failed {
        /// Pane identity.
        pane_id: String,
        /// Human-readable failure.
        error: String,
    },
}

/// Event emitted by an async agent provider worker.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AgentProviderEvent {
    /// The issued worker observed an admission stop while summarizing failure.
    /// The original failure still owns settlement and accounting.
    SummaryStopped {
        /// Original failure, optionally carrying canonical recovery facts.
        failure: Box<AgentProviderEvent>,
    },
    /// Local checked context/request refusal, independent of display text.
    /// Only one ordinary failure or its canonical recovery wrapper is allowed;
    /// the actor still checks the exact original claim before applying it.
    LocalRequestFailure {
        /// Original failure, preserving identity, reported expense and facts.
        failure: Box<AgentProviderEvent>,
    },
    /// Worker-owned canonical recovery facts around one ordinary failure event.
    /// A wrapper never changes failure classification or claim ownership.
    CanonicalFailure {
        /// Exactly one legacy-shaped failure event, never another wrapper.
        failure: Box<AgentProviderEvent>,
        /// Immutable canonical snapshot; provider payload text cannot create it.
        recovery: Box<mez_agent::recovery_attribution::RecoveryFacts>,
        /// Cumulative observed error expense, charged only by the issued owner.
        /// It is not an adopted latest/context execution sample.
        usage: mez_agent::ModelTokenUsage,
    },
    /// One concrete provider request completed and published content-free diagnostics.
    WireRequestObserved {
        /// Request shape and exact response usage observed by the worker.
        observation: Box<crate::integrations::agent::provider::ProviderWireRequestObservation>,
    },
    /// Original successful result plus sealed descriptive budget settlement.
    /// Only one Completed or RoutingSelected is allowed inside, never another
    /// wrapper. This carries original expense/result custody, not permission.
    BudgetSettled {
        /// Exact original successful completion event.
        completion: Box<AgentProviderEvent>,
        /// Original terminal receipt and observed crossing/release snapshots.
        settlement: crate::runtime::RuntimeBudgetProviderSettlement,
    },
    /// Auto-sizing completed and awaits policy-specific runtime application.
    RoutingSelected {
        /// Routed agent identity.
        agent_id: AgentId,
        /// Routed turn identity.
        turn_id: String,
        /// Exact provider claim generation that produced the selection.
        claim_generation: u64,
        /// Provider-independent routing selection.
        selection: Box<mez_agent::AutoSizingRoutingSelection>,
    },
    /// Provider work completed outside the runtime actor and the runtime should
    /// apply the produced turn execution.
    Completed {
        /// Agent identity.
        agent_id: AgentId,
        /// Turn identity.
        turn_id: String,
        /// Exact provider claim generation that produced the execution.
        claim_generation: u64,
        /// Provider-produced turn execution to apply through actor-owned state
        /// transition logic.
        execution: Box<AgentTurnExecution>,
    },
    /// Actor-validated memory and issue persistence settled outside the actor.
    PersistenceSettled {
        /// Typed execution and persistence results ready for actor application.
        outcome: Box<crate::runtime::RuntimeAgentProviderPersistenceOutcome>,
    },
    /// Actor-validated persistence work failed before producing typed results.
    PersistenceFailed {
        /// Turn whose persistence phase failed.
        turn_id: String,
        /// Exact persistence settlement generation.
        generation: u64,
        /// Provider identity retained for failure diagnostics.
        provider_id: String,
        /// Stable runtime error kind.
        kind: String,
        /// Human-readable worker failure.
        message: String,
    },
    /// A provider stream established ordered visible `say` source progress.
    #[allow(
        dead_code,
        reason = "transition taxonomy is consumed by the serialized runtime actor"
    )]
    StreamingSay {
        /// Agent identity.
        agent_id: AgentId,
        /// Turn identity.
        turn_id: String,
        /// Pane that owns the visible agent log.
        pane_id: String,
        /// Exact provider claim generation that produced the stream event.
        claim_generation: u64,
        /// Extractor-validated action lifecycle or newly decoded source text.
        event: mez_agent::StreamingSayEvent,
    },
    /// Provider work failed before producing an execution.
    Failed {
        /// Agent identity.
        agent_id: AgentId,
        /// Turn identity.
        turn_id: String,
        /// Exact provider claim generation that produced the failure.
        claim_generation: u64,
        /// Stable failure kind for diagnostics.
        kind: String,
        /// Human-readable failure.
        message: String,
        /// Structured provider failure payload when the provider returned one.
        provider_failure_json: Option<String>,
        /// Raw provider text when the provider produced malformed output.
        provider_raw_text: Option<String>,
        /// Bounded safe state retained after provider output-token exhaustion.
        provider_output_limit_state: Option<Box<mez_agent::ProviderOutputLimitState>>,
    },
}

/// Event emitted by an async conversation compaction worker.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AgentCompactionEvent {
    /// Provider work completed with a model response containing the summary.
    Completed {
        /// Pane whose conversation was compacted.
        pane_id: String,
        /// Exact queued task generation that produced the response.
        task_generation: u64,
        /// Provider response produced by the compaction worker.
        response: Box<ModelResponse>,
    },
    /// Provider work failed before producing a summary response.
    Failed {
        /// Pane whose conversation compaction failed.
        pane_id: String,
        /// Exact queued task generation that produced the failure.
        task_generation: u64,
        /// Reported incurred usage before failure, never inferred from diagnostics.
        usage: mez_agent::ModelTokenUsage,
        /// Stable failure kind for diagnostics.
        kind: String,
        /// Human-readable failure.
        message: String,
        /// Structured provider failure payload when the provider returned one.
        provider_failure_json: Option<String>,
        /// Raw provider text when the provider produced malformed output.
        provider_raw_text: Option<String>,
    },
}

/// Event emitted by an async durable memory generation worker.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AgentRememberEvent {
    /// Provider work completed with a model response containing memories.
    Completed {
        /// Pane whose `/remember` command completed.
        pane_id: String,
        /// Exact issued memory request, independent of later pane ownership.
        observation_id: String,
        /// Provider response produced by the memory worker.
        response: Box<ModelResponse>,
    },
    /// Provider work failed before producing a memory response.
    Failed {
        /// Pane whose `/remember` command failed.
        pane_id: String,
        /// Exact issued memory request whose failure may retire its claim.
        observation_id: String,
        /// Reported incurred usage before failure, independently of content acceptance.
        usage: mez_agent::ModelTokenUsage,
        /// Stable failure kind for diagnostics.
        kind: String,
        /// Human-readable failure.
        message: String,
        /// Structured provider failure payload when the provider returned one.
        provider_failure_json: Option<String>,
        /// Raw provider text when the provider produced malformed output.
        provider_raw_text: Option<String>,
    },
}

/// Bounded result of one turn-less generated session-title request.
///
/// Provider output is untrusted display data. The worker sanitizes it under the
/// shared title bounds before the runtime actor sees it, so this outcome never
/// carries raw provider text: a rejected generation reports only a stable
/// bounded reason name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AgentSessionTitleOutcome {
    /// The provider returned one accepted, bounded, single-line display title.
    Generated(String),
    /// No usable title was produced; the value is a stable bounded reason name.
    Rejected(String),
}

/// Event emitted by an async generated session-title worker.
///
/// Title generation is a side channel: it never creates, claims, or mutates a
/// turn, and it never appends to the live transcript.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AgentSessionTitleEvent {
    /// Exact issued attempt returned bounded usage independently of title acceptance.
    WorkerSettled {
        /// Original conversation identity, never inferred from current pane focus.
        conversation_id: String,
        /// Actor-assigned attempt identity consumed once for accounting.
        attempt_id: String,
        /// Normalized incurred usage, including sanitizer-rejected responses.
        usage: mez_agent::ModelTokenUsage,
        /// Sanitized title or stable bounded rejection reason.
        outcome: AgentSessionTitleOutcome,
    },
    /// The worker produced a bounded sanitized outcome for one conversation.
    #[cfg(test)]
    Settled {
        /// Conversation whose display title was requested.
        conversation_id: String,
        /// Sanitized bounded title or the bounded failure reason name.
        outcome: AgentSessionTitleOutcome,
    },
}

/// In-process receipt shared by deliveries of one actual hook result. Only the
/// serialized actor settles it, after recording the result in the audit owner.
#[derive(Debug, Clone, Default)]
pub struct HookCompletionReceipt(std::sync::Arc<std::sync::atomic::AtomicBool>);

impl PartialEq for HookCompletionReceipt {
    fn eq(&self, other: &Self) -> bool {
        std::sync::Arc::ptr_eq(&self.0, &other.0)
    }
}

impl Eq for HookCompletionReceipt {}

impl HookCompletionReceipt {
    pub(crate) fn is_adopted(&self) -> bool {
        self.0.load(std::sync::atomic::Ordering::Relaxed)
    }

    pub(super) fn mark_adopted(&self) {
        self.0.store(true, std::sync::atomic::Ordering::Relaxed);
    }
}

/// The exact actor-owned admission phase gated by a program hook.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ProgramHookContinuation {
    Shell(crate::runtime::service_state::PendingProgramHookContinuation),
    RetainedPrompt {
        pane: String,
        conversation: String,
        command: u64,
        plan_index: usize,
    },
}

/// Event emitted by an async hook worker.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AsyncHookEvent {
    /// Program hook execution completed on an async hook worker.
    ProgramCompleted {
        /// Original delivery receipt, shared by retries of this result only.
        receipt: HookCompletionReceipt,
        /// Original hook plan used for audit and failure policy.
        plan: Box<HookExecutionPlan>,
        /// Execution result produced by the worker.
        result: Box<HookExecutionResult>,
        /// Whether the hook was triggered by a completed lifecycle event.
        triggering_event_completed: bool,
        /// Stored admission phase to resume or deny after a blocking hook.
        continuation: Option<ProgramHookContinuation>,
    },
    /// Cancellation signalled the process group and reaped the direct child.
    ProgramCancelled {
        /// Original actor-issued hook receipt.
        receipt: HookCompletionReceipt,
    },
    /// The retained prompt worker proved it did not issue a spawn.
    RetainedPromptHookNotIssued {
        /// Original actor-issued hook receipt, not a result audit ACK.
        receipt: HookCompletionReceipt,
    },
    /// Required-disabled audit revoked the offer before the worker issued a spawn.
    ProgramLaunchRefused {
        /// Original actor-issued hook receipt, not a completion ACK.
        receipt: HookCompletionReceipt,
    },
    /// The worker cannot prove retirement; this is not a completion or ACK.
    ProgramRetirementUnproven {
        /// Original actor-issued hook receipt.
        receipt: HookCompletionReceipt,
        /// Causal diagnostic, retained with the original claim.
        error: String,
    },
    /// Hook execution completed.
    #[allow(
        dead_code,
        reason = "transition taxonomy is consumed by the serialized runtime actor"
    )]
    Completed {
        /// Hook run identity.
        hook_id: String,
        /// Exit status code when available.
        exit_code: Option<i32>,
        /// Bounded stdout/stderr preview.
        output_preview: String,
    },
    /// Test diagnostic independent of an issued program-hook claim.
    #[cfg(test)]
    Failed {
        /// Hook run identity.
        hook_id: String,
        /// Human-readable failure.
        error: String,
    },
}

/// Evidence about this append attempt, not authorization to retry it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PresentationAppendFailureStage {
    /// No row write was attempted by this invocation.
    NotIssued,
    /// The attempt may have changed durable storage, but no assignment was reported.
    Uncertain,
    /// The attempt may have changed durable storage at this assigned range.
    UncertainWithAssignment {
        /// First assigned sequence, inclusive.
        first: u64,
        /// Last assigned sequence, inclusive.
        last: u64,
        /// Original store observation for the physical batch, not an individual row receipt.
        placement: Option<mez_transcript_store::store::PresentationAppendPlacement>,
    },
}

impl From<&mez_transcript_store::store::PresentationAppendFailure>
    for PresentationAppendFailureStage
{
    fn from(failure: &mez_transcript_store::store::PresentationAppendFailure) -> Self {
        use mez_transcript_store::store::PresentationAppendFailure;
        match failure {
            PresentationAppendFailure::NotIssued(_)
            | PresentationAppendFailure::Unpublished(..) => Self::NotIssued,
            PresentationAppendFailure::Uncertain {
                assigned: Some(range),
                placement,
                ..
            } => Self::UncertainWithAssignment {
                first: *range.start(),
                last: *range.end(),
                placement: placement.as_deref().copied(),
            },
            PresentationAppendFailure::Uncertain { assigned: None, .. } => Self::Uncertain,
        }
    }
}

impl PresentationAppendFailureStage {
    /// Stable diagnostic spelling, independent of the error message.
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::NotIssued => "not_issued",
            Self::Uncertain | Self::UncertainWithAssignment { .. } => "uncertain",
        }
    }

    /// Returns an assignment, not proof that any row was committed.
    pub(crate) fn assigned_sequences(self) -> Option<[u64; 2]> {
        match self {
            Self::UncertainWithAssignment { first, last, .. } => Some([first, last]),
            Self::NotIssued | Self::Uncertain => None,
        }
    }
}

/// Failure evidence for one dispatched ordinary append. Stages describe only
/// those physical calls, not effects from any earlier dispatch of the claim.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TranscriptWriteFailureEvidence {
    /// Path or claim validation failed before entering the blocking worker.
    NotDispatched,
    /// The blocking worker did not return a result; effects are unknown.
    JoinUncertain,
    /// The first store call refused receipt admission after a stable RAW
    /// overlap scan. No retry ran in this dispatch. Prior effects are separate.
    VerifiedReceiptOverlapMismatch,
    /// The store returned an error from each issued call. None denotes a stage
    /// the store did not classify, not proof of an untouched archive.
    Store {
        first: Option<mez_transcript_store::OrdinaryAppendFailureStage>,
        retry: Option<Option<mez_transcript_store::OrdinaryAppendFailureStage>>,
        /// At least one call settled an earlier RAW edit or row-origin rewrite.
        recovered_prior_history: bool,
    },
}

impl TranscriptWriteFailureEvidence {
    /// Whether this dispatch could have entered RAW reconciliation or affected
    /// earlier history through recovery. This says nothing about receipt
    /// publication or effects from earlier dispatches.
    pub(crate) fn may_have_entered_raw(self) -> bool {
        use mez_transcript_store::OrdinaryAppendFailureStage::{
            BeforeRawReconciliation, Prepare, ReceiptAdmission,
        };
        let before_raw = |stage| {
            matches!(
                stage,
                Some(Prepare | ReceiptAdmission | BeforeRawReconciliation)
            )
        };
        match self {
            Self::NotDispatched | Self::VerifiedReceiptOverlapMismatch => false,
            Self::JoinUncertain => true,
            Self::Store {
                first,
                retry,
                recovered_prior_history,
            } => {
                recovered_prior_history
                    || !before_raw(first)
                    || retry.is_some_and(|stage| !before_raw(stage))
            }
        }
    }
}

/// Event emitted by an async persistence worker.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PersistenceEvent {
    /// Actual worker receipt for one retained canonical head publication.
    ReplayEpochCompleted {
        /// Opaque original work and joined outcome, never a decoded ACK.
        completion: crate::runtime::RuntimeReplayEpochCompletion,
    },
    /// Observation of the original opaque audit receipt, never caller status.
    AuditAppendObserved {
        /// Exact allocation with actual shared physical evidence.
        receipt: crate::security::audit::AuditAppendReceipt,
    },
    /// Observation of an exact project-rule write, not a generic path notice.
    ProjectRuleWriteObserved {
        receipt: crate::runtime::persistence::ConfigWriteReceipt,
    },
    /// Opaque physically joined native renewal, requiring final actor fencing.
    ExternalSourceRenewalCompleted {
        /// Original source and exact actor admission; no caller-supplied result.
        work: crate::runtime::ExternalSourceRenewalWork,
    },
    /// Worker outcome for one exact actor-owned transcript or archive claim.
    TranscriptClaim {
        /// Nonzero identity assigned by the actor to this claim.
        claim_id: u64,
        /// Opaque in-memory dispatch witness; compatibility drains do not mint one.
        attempt: Option<std::sync::Arc<()>>,
        /// Completed or failed outcome for that claim; archives are not replayed.
        outcome: Box<PersistenceEvent>,
    },
    /// One ordered transcript append completed and can leave the in-flight view.
    TranscriptCompleted {
        /// Conversation owning the immutable append.
        conversation_id: String,
        /// First sequence of the settled append.
        first_sequence: u64,
        /// Original immutable proposal handed to the worker, including identities.
        batch: crate::storage::transcript::TranscriptAppendBatch,
        /// Destination path written by the worker.
        path: PathBuf,
        /// Number of durable bytes written.
        bytes: usize,
    },
    /// One ordered transcript append failed with an uncertain durable prefix.
    TranscriptFailed {
        /// Conversation owning the immutable append.
        conversation_id: String,
        /// First sequence of the failed append.
        first_sequence: u64,
        /// Original immutable proposal retained through uncertain completion.
        batch: crate::storage::transcript::TranscriptAppendBatch,
        /// Destination path attempted by the worker.
        path: PathBuf,
        /// Human-readable write failure.
        error: String,
        /// Observed worker stages, absent on legacy or synthetic callbacks.
        evidence: Option<TranscriptWriteFailureEvidence>,
        /// Whether a later checked attempt may repair an uncertain write.
        retryable: bool,
    },
    /// Initial fork authority was admitted durably and its exact receipt retired.
    InitialTranscriptCompleted {
        /// Complete immutable initial rows and replay projection.
        batch: crate::storage::transcript::TranscriptAppendBatch,
        /// Original archive path used for exact ownership fencing.
        path: PathBuf,
    },
    /// Initial fork receipt retirement failed without releasing its owner.
    InitialTranscriptFailed {
        /// Complete immutable initial rows and replay projection.
        batch: crate::storage::transcript::TranscriptAppendBatch,
        /// Original archive path used for exact ownership fencing.
        path: PathBuf,
        /// Diagnostic from checked whole-payload settlement.
        error: String,
        /// Whether explicit worker recovery may retry settlement.
        retryable: bool,
    },
    /// A persistence write completed.
    Completed {
        /// Persistence family that handled the write.
        target: PersistenceTarget,
        /// Destination path written by the worker.
        path: PathBuf,
        /// Number of payload bytes written.
        bytes: usize,
    },
    /// A persistence write failed without crashing the worker.
    Failed {
        /// Persistence family that handled the write.
        target: PersistenceTarget,
        /// Destination path the worker attempted to write.
        path: PathBuf,
        /// Human-readable write failure.
        error: String,
    },
    /// One generation-fenced active-session metadata checkpoint completed.
    AgentSessionMetadataCompleted {
        /// Durable Mezzanine session whose bindings were checkpointed.
        mezzanine_session_id: String,
        /// Actor-owned checkpoint generation.
        generation: u64,
        /// Destination metadata file written by the worker.
        path: PathBuf,
        /// Number of pane-session records in the immutable snapshot.
        records: usize,
        /// Number of durable bytes written.
        bytes: usize,
    },
    /// One generation-fenced active-session metadata checkpoint failed.
    AgentSessionMetadataFailed {
        /// Failed immutable checkpoint, retained for a bounded retry when current.
        effect: Box<RuntimeSideEffect>,
        /// Destination metadata file attempted by the worker.
        path: PathBuf,
        /// Human-readable write failure.
        error: String,
    },
    /// One ordered durable presentation append completed.
    /// Exact settled steering write result, independent of visible promotion.
    SteeringPresentationSettled {
        /// Conversation and occurrence originally admitted by the actor.
        conversation_id: String,
        receipt_id: String,
        /// Unique persistence attempt, never reconstructed from display text.
        generation: u64,
        /// Exact destination used by the worker.
        path: PathBuf,
        /// Positive durable acknowledgement; failure permits only bounded retry.
        success: bool,
    },
    /// One ordered durable presentation append completed.
    PresentationCompleted {
        /// Durable conversation receiving the presentation entries.
        conversation_id: String,
        /// Destination path written by the worker.
        path: PathBuf,
        /// Original actor admissions consumed by this physical append.
        attempts: Vec<u64>,
        /// Number of presentation entries settled by this append.
        entries: usize,
        /// Number of payload bytes written.
        bytes: usize,
    },
    /// One ordered durable presentation append failed.
    PresentationFailed {
        /// Durable conversation whose presentation append failed.
        conversation_id: String,
        /// Destination path the worker attempted to write.
        path: PathBuf,
        /// Original actor admissions consumed by this physical append.
        attempts: Vec<u64>,
        /// Number of entries no longer in flight; not a durability receipt.
        entries: usize,
        /// Whether the current attempt could have written rows.
        stage: PresentationAppendFailureStage,
        /// Original writer's settlement evidence, if the store reported it.
        evidence: Option<PresentationFailureEvidence>,
        /// Human-readable write failure.
        error: String,
    },
    /// One saved-session archive lifecycle operation completed.
    SessionArchiveCompleted {
        /// Durable conversation identity.
        conversation_id: String,
        /// Lifecycle operation executed by the worker.
        operation: SessionArchiveOperation,
        /// Compressed bytes installed by archive operations, otherwise zero.
        bytes: usize,
    },
    /// One saved-session archive lifecycle operation failed.
    SessionArchiveFailed {
        /// Durable conversation identity.
        conversation_id: String,
        /// Lifecycle operation attempted by the worker.
        operation: SessionArchiveOperation,
        /// Human-readable failure.
        error: String,
    },
    /// One active saved-session retention pass completed.
    SavedSessionRetentionCompleted {
        /// Age-before-count deletion and partial-failure report.
        report: crate::storage::transcript::SavedSessionRetentionReport,
        /// Whether settlement must schedule the next daily maintenance pass.
        schedule_next: bool,
    },
    /// One active saved-session retention pass failed before producing a report.
    SavedSessionRetentionFailed {
        /// Human-readable storage failure.
        error: String,
        /// Whether settlement must schedule the next daily maintenance pass.
        schedule_next: bool,
    },
}

/// Saved-session archive lifecycle work executed by the persistence worker.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(
    dead_code,
    reason = "archive operations are constructed by the dependent resume browser work"
)]
pub enum SessionArchiveOperation {
    /// Compress and archive one active saved conversation.
    Archive {
        /// Time at which the archive becomes durable.
        archived_at_unix_seconds: u64,
    },
    /// Verify and restore one archived conversation to active storage.
    Restore,
    /// Permanently delete one archived payload and its metadata.
    Delete,
}

impl SessionArchiveOperation {
    /// Returns the stable diagnostic operation name.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Archive { .. } => "archive",
            Self::Restore => "restore",
            Self::Delete => "delete",
        }
    }
}

/// Actor-owned destination retained while host clipboard acquisition runs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HostClipboardPasteTarget {
    /// Paste directly into one pane PTY.
    Pane {
        /// Primary client authorizing the paste.
        client_id: ClientId,
        /// Pane selected when the request was created.
        pane_id: String,
    },
    /// Paste into the visible text entry, or otherwise the selected pane.
    TextEntryOrPane {
        /// Primary client authorizing the paste.
        client_id: ClientId,
        /// Pane selected when the request was created.
        pane_id: String,
        /// Whether prompt persistence should be deferred to an adapter.
        queue_for_adapter: bool,
    },
    /// Paste into one pane-local agent prompt.
    AgentPrompt {
        /// Primary client authorizing the paste.
        client_id: ClientId,
        /// Pane whose prompt was active when the request was created.
        pane_id: String,
        /// Input decoded after Ctrl-V or received while acquisition was pending.
        deferred_input: Vec<u8>,
    },
}

/// Event emitted by the bounded host-clipboard worker.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HostClipboardEvent {
    /// One acquisition completed, with `None` representing any unavailable result.
    ReadCompleted {
        /// Request generation copied from the originating side effect.
        generation: u64,
        /// Valid bounded UTF-8 clipboard content when acquisition succeeded.
        content: Option<String>,
    },
}

/// Runtime timer identity.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct RuntimeTimerKey {
    /// Timer family.
    pub kind: RuntimeTimerKind,
    /// Runtime object identity the timer belongs to.
    pub owner_id: String,
    /// Monotonic generation used to ignore stale timer firings.
    pub generation: u64,
}

impl RuntimeTimerKey {
    /// Builds a runtime timer key.
    pub fn new(kind: RuntimeTimerKind, owner_id: impl Into<String>, generation: u64) -> Self {
        Self {
            kind,
            owner_id: owner_id.into(),
            generation,
        }
    }
}

/// Runtime timer family.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum RuntimeTimerKind {
    /// Shell command action timeout.
    ShellTransaction,
    /// Shell readiness probe timeout.
    ReadinessProbe,
    /// Agent bootstrap timeout.
    Bootstrap,
    /// Pane-shell canonical path-resolution timeout.
    PathResolution,
    /// Writer-granted Bubblewrap capability probe timeout.
    BudgetBubblewrapCapabilityProbe,
    /// Writer-granted pane workload timeout.
    BudgetPaneWorkload,
    /// Focused-shell hook timeout.
    FocusedShellHook,
    /// Attached terminal resize debounce.
    ResizeDebounce,
    /// Cursor blink frame update.
    CursorBlink,
    /// Right-side window status line refresh.
    StatusRefresh,
    /// Idle cleanup.
    IdleCleanup,
    /// Daily active saved-session retention maintenance.
    SavedSessionRetention,
    /// Ordinary provider dispatch wakeup for pending work.
    ProviderPoll,
    /// Dedicated periodic peer-message delivery and expiry sweep.
    ///
    /// This timer is independent of the runtime actor tick: it keeps pending
    /// peer delivery and TTL expiry progressing without a new protocol frame
    /// or local send.
    PeerMessageDelivery,
    /// Delayed provider retry after a transient provider failure.
    ProviderRetry,
    /// Timeout for a provider task claimed by an async worker.
    ProviderClaim,
    /// Timeout for a compaction task claimed by an async worker.
    CompactionClaim,
    /// Supervised backoff for an exact frozen auxiliary compaction task.
    CompactionRetry,
    /// Timeout for actor-validated memory or issue persistence settlement.
    ProviderPersistence,
    /// Short one-shot check for command-backed pane pipe completion or failure.
    PanePipeHealth,
    /// Bounded recovery for an unterminated pane synchronized-output transaction.
    SynchronizedOutput,
}

/// Event emitted when a runtime-owned timer fires.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TimerEvent {
    /// Timer identity.
    pub key: RuntimeTimerKey,
    /// Actor-local current time in milliseconds.
    pub now_ms: u64,
}

/// Supervisor-initiated shutdown event.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShutdownEvent {
    /// Human-readable shutdown reason.
    pub reason: String,
    /// Whether shutdown should interrupt live pane processes.
    pub force: bool,
    /// Whether shutdown was caused by a supervisor or critical-service failure.
    pub failed: bool,
}

/// Opaque original filesystem source offered to the provider service.
/// This descriptor grants no mutation authority and cannot be reconstructed
/// from turn/action labels. Root custody must precede its first claim poll.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct RuntimeNativeFilesystemOffer {
    /// Actual registered source including reduce-only queued cancellation.
    attempt: crate::runtime::agent::native_filesystem::NativeFilesystemAttempt,
}
impl RuntimeNativeFilesystemOffer {
    /// Wraps only an actual actor-registered original source.
    pub(crate) fn new(
        attempt: crate::runtime::agent::native_filesystem::NativeFilesystemAttempt,
    ) -> Self {
        Self { attempt }
    }
    /// Returns the opaque original source, never current mutable turn labels.
    pub(crate) fn attempt(
        &self,
    ) -> &crate::runtime::agent::native_filesystem::NativeFilesystemAttempt {
        &self.attempt
    }
}

/// Best-effort maintenance authorized by an adopted trust contraction.
/// Clones share the start latch, so a delivered copy cannot run twice.
#[derive(Debug, Clone)]
pub struct RuntimeRevokedHomeMaintenance {
    config_root: PathBuf,
    database_path: PathBuf,
    revision: crate::security::project::ProjectTrustRevision,
    roots: Vec<PathBuf>,
    source: super::service_state::RuntimePromptWorkerEpoch,
    started: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

impl PartialEq for RuntimeRevokedHomeMaintenance {
    fn eq(&self, other: &Self) -> bool {
        std::sync::Arc::ptr_eq(&self.started, &other.started)
    }
}

impl Eq for RuntimeRevokedHomeMaintenance {}

impl RuntimeRevokedHomeMaintenance {
    pub(super) fn new(
        config_root: PathBuf,
        database_path: PathBuf,
        revision: crate::security::project::ProjectTrustRevision,
        roots: Vec<PathBuf>,
        source: super::service_state::RuntimePromptWorkerEpoch,
    ) -> Self {
        Self {
            config_root,
            database_path,
            revision,
            roots,
            source,
            started: Default::default(),
        }
    }

    pub(crate) fn execute(self) -> crate::error::Result<()> {
        if self.started.swap(true, std::sync::atomic::Ordering::AcqRel) {
            return Ok(());
        }
        for root in &self.roots {
            crate::security::project::ProjectTrustStore::with_current_revision(
                &self.database_path,
                &self.revision,
                || {
                    if self.source.is_current() {
                        let _ = crate::security::sandbox::remove_bubblewrap_managed_home(
                            &self.config_root,
                            root,
                        );
                    }
                },
            )?;
        }
        Ok(())
    }
}

/// Side-effect request emitted by the runtime actor after handling events.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RuntimeSideEffect {
    /// Execute pane I/O only for the exact adapter ownership lifetime.
    PaneProcessIo {
        /// Exact pane process targeted by the operation.
        instance: PaneProcessInstance,
        /// I/O operation to execute.
        effect: PaneProcessIoEffect,
    },
    /// Write bytes to a pane PTY.
    WritePaneInput {
        /// Stores the pane id value for this data structure.
        ///
        /// The field is part of structured state exchanged across this module
        /// boundary and should remain aligned with the owning type invariant.
        pane_id: String,
        /// Stores the bytes value for this data structure.
        ///
        /// The field is part of structured state exchanged across this module
        /// boundary and should remain aligned with the owning type invariant.
        bytes: Vec<u8>,
    },
    /// Write bytes to a pane PTY ahead of already queued input for that pane.
    WritePaneInputPriority {
        /// Pane whose PTY should receive the bytes.
        pane_id: String,
        /// Bytes to write to the pane PTY.
        bytes: Vec<u8>,
    },
    /// Write typed shell input through a pane-id fallback owner.
    WritePaneShellInput {
        /// Pane whose PTY should receive the shell delivery.
        pane_id: String,
        /// Shell delivery retaining priority, pacing, and identity.
        delivery: ShellInputDelivery,
    },
    /// Resize a pane PTY.
    ResizePane {
        /// Stores the pane id value for this data structure.
        ///
        /// The field is part of structured state exchanged across this module
        /// boundary and should remain aligned with the owning type invariant.
        pane_id: String,
        /// Stores the size value for this data structure.
        ///
        /// The field is part of structured state exchanged across this module
        /// boundary and should remain aligned with the owning type invariant.
        size: Size,
    },
    /// Request pane process termination.
    TerminatePane {
        /// Stores the pane id value for this data structure.
        ///
        /// The field is part of structured state exchanged across this module
        /// boundary and should remain aligned with the owning type invariant.
        pane_id: String,
        /// Stores the force value for this data structure.
        ///
        /// The field is part of structured state exchanged across this module
        /// boundary and should remain aligned with the owning type invariant.
        force: bool,
    },
    /// Invalidate or render an attached client frame.
    RenderClient {
        /// Stores the client id value for this data structure.
        ///
        /// The field is part of structured state exchanged across this module
        /// boundary and should remain aligned with the owning type invariant.
        client_id: ClientId,
        /// Stores the reason value for this data structure.
        ///
        /// The field is part of structured state exchanged across this module
        /// boundary and should remain aligned with the owning type invariant.
        reason: RenderInvalidationReason,
    },
    /// Schedule a runtime-owned timer.
    ScheduleTimer {
        /// Stores the key value for this data structure.
        ///
        /// The field is part of structured state exchanged across this module
        /// boundary and should remain aligned with the owning type invariant.
        key: RuntimeTimerKey,
        /// Stores the delay ms value for this data structure.
        ///
        /// The field is part of structured state exchanged across this module
        /// boundary and should remain aligned with the owning type invariant.
        delay_ms: u64,
    },
    /// Schedule against an already captured monotonic deadline. Queue or worker
    /// delay must not renew the original operation's finite time allowance.
    ScheduleTimerAt {
        /// Exact generation fenced by the runtime reducer.
        key: RuntimeTimerKey,
        /// Original deadline, not a relative delay restarted by the worker.
        deadline: tokio::time::Instant,
    },
    /// Cancel a runtime-owned timer.
    CancelTimer {
        /// Stores the key value for this data structure.
        ///
        /// The field is part of structured state exchanged across this module
        /// boundary and should remain aligned with the owning type invariant.
        key: RuntimeTimerKey,
    },
    /// Read the host clipboard on a bounded external worker.
    ReadHostClipboard {
        /// Monotonic request generation used to reject stale completion.
        generation: u64,
        /// Immutable command/function plan detached from actor-owned state.
        plan: crate::host::terminal::HostClipboardReadPlan,
    },
    /// Refresh one command-backed status pill on an external worker.
    RefreshStatusPill {
        /// Immutable generation-stamped refresh plan.
        plan: crate::runtime::RuntimeStatusPillRefreshPlan,
    },
    /// Ask the serialized runtime to claim and admit due pane-status providers.
    PreparePaneStatusProviders,
    /// Refresh one admitted pane-scoped status provider on the bounded worker.
    RefreshPaneStatusProvider {
        /// Immutable sandboxed pane-provider plan.
        plan: Box<crate::runtime::RuntimePaneStatusProviderRefreshPlan>,
    },
    /// Start an agent provider request outside the actor.
    DispatchAgentProvider {
        /// Stores the agent id value for this data structure.
        ///
        /// The field is part of structured state exchanged across this module
        /// boundary and should remain aligned with the owning type invariant.
        agent_id: AgentId,
        /// Stores the turn id value for this data structure.
        ///
        /// The field is part of structured state exchanged across this module
        /// boundary and should remain aligned with the owning type invariant.
        turn_id: String,
    },
    /// Execute one approved network or MCP action outside the runtime actor.
    DispatchApprovedExternalAction {
        /// Turn that owns the action.
        turn_id: String,
        /// Approved action identity within the turn.
        action_id: String,
    },
    /// Execute one authorized native shell action outside the runtime actor.
    DispatchNativeShellAction {
        /// Turn that owns the action.
        turn_id: String,
        /// Stable action identity within the turn.
        action_id: String,
    },
    /// Register root custody before claiming this original filesystem action.
    DispatchNativeFilesystemAction {
        /// Opaque source, not an issued dispatch or mutation permission.
        offer: RuntimeNativeFilesystemOffer,
    },
    /// Start a model-backed conversation compaction outside the actor.
    DispatchAgentCompaction {
        /// Pane whose active conversation should be compacted.
        pane_id: String,
        /// Exact queued task generation that may be claimed.
        task_generation: u64,
    },
    /// Start model-backed durable memory generation outside the actor.
    DispatchAgentRemember {
        /// Pane whose active context should be memorized.
        pane_id: String,
        /// Immutable observation identity of the exact queued memory request.
        observation_id: String,
    },
    /// Start one turn-less generated session-title request outside the actor.
    DispatchAgentSessionTitle {
        /// Conversation whose display title should be generated.
        conversation_id: String,
        /// Exact unissued dispatch, independent of issued accounting attempts.
        dispatch_id: String,
    },
    /// Run one runtime slash command that touches stores, files, or the network
    /// outside the serialized actor.
    ///
    /// The prompt state, overlay registration, and presentation stay on the
    /// actor: this effect only carries the command the disposition classifier
    /// deferred, and the worker answers with an owned outcome the actor applies
    /// exactly as the inline path would.
    DispatchAgentCommand {
        /// Primary client that submitted the command.
        primary_client_id: mez_core::ids::ClientId,
        /// Pane whose agent shell prompt submitted the command.
        pane_id: String,
        /// Durable conversation that owns the command across reattachment.
        conversation_id: String,
        /// Canonical command name the disposition classifier deferred.
        command: String,
        /// Full prompt input including the command name and arguments.
        input: String,
        /// Actor-owned claim generation used to drop stale outcomes.
        ///
        /// The submitted input alone is not a unique execution identity: the
        /// same command can be resubmitted while an earlier attempt is still in
        /// flight, so the actor stamps each dispatch with a generation and the
        /// completion path applies an outcome only when its generation is still
        /// the current one for the pane.
        claim_generation: u64,
    },
    /// Rebuild one record-browser page outside the serialized actor.
    ///
    /// The overlay keeps its state, selection, and rendering on the actor: this
    /// effect only names the refresh claim, and the worker's completion installs
    /// the rebuilt page while that claim is still current.
    DispatchRecordBrowserRefresh {
        /// Overlay refresh key the claim was stamped for.
        refresh_key: String,
        /// Actor-owned refresh generation used to drop stale outcomes.
        generation: u64,
    },
    /// Rebuild one resized source-backed agent presentation outside the actor.
    DispatchAgentPresentationResize {
        /// Pane whose newest coalesced target geometry should be projected.
        pane_id: String,
        /// Delay used to coalesce rapid geometry changes before work capture.
        debounce_ms: u64,
    },
    /// Append one provider token-usage event through the persistence worker.
    PersistTokenUsage {
        /// Cloneable token-accounting repository handle.
        store: TokenUsageStore,
        /// Immutable idempotent usage event to append.
        event: TokenUsageEvent,
    },
    /// Persist one exact source-lifetime tombstone outside the actor. The sealed
    /// work retains its finite metadata permit through physical worker completion.
    PersistExternalSourceRetirement {
        /// Original source proposal and destination, never caller-selected.
        work: crate::runtime::ExternalSourceRetirementWork,
    },
    /// Renew one current native source outside the actor, with bounded custody.
    PersistExternalSourceRenewal {
        /// Opaque actor-sealed original source and immutable attempt.
        work: crate::runtime::ExternalSourceRenewalWork,
    },
    /// Settle actor-validated provider memory and issue actions on a blocking worker.
    SettleAgentProviderPersistence {
        /// Immutable repositories, action context, and execution state.
        work: Box<crate::runtime::RuntimeAgentProviderPersistenceWork>,
    },
    /// Execute a standalone program hook outside the actor.
    RunProgramHook {
        /// Original hook plan to execute.
        plan: Box<HookExecutionPlan>,
        /// Whether the hook was triggered by a completed lifecycle event.
        triggering_event_completed: bool,
        /// Stored admission phase to resume or deny after a blocking hook.
        continuation: Option<ProgramHookContinuation>,
    },
    /// Write data through a persistence worker.
    PersistConfig {
        /// Exact one-shot physical acknowledgement and immutable config bytes.
        receipt: crate::runtime::persistence::ConfigWriteReceipt,
    },
    /// Retire inactive managed homes after deferred trust adoption.
    MaintainRevokedHomes {
        /// Exact adopted revision and original maintenance targets.
        work: RuntimeRevokedHomeMaintenance,
    },
    /// Write data through a persistence worker without a revision receipt.
    Persist {
        /// Persistence family that should own the write.
        target: PersistenceTarget,
        /// Destination path for the write.
        path: PathBuf,
        /// Bytes to write.
        bytes: Vec<u8>,
        /// Write behavior to use for the destination.
        mode: PersistenceWriteMode,
    },
    /// Persist one exact tracked record in the existing ordered audit lane.
    PersistTrackedAuditLog {
        /// Immutable bytes/retention and opaque one-shot physical evidence.
        work: crate::security::audit::AuditAppendWork,
    },
    /// Append one audit JSONL record and apply retention on the persistence worker.
    PersistAuditLog {
        /// Destination audit log path.
        path: PathBuf,
        /// Encoded JSONL bytes, including the trailing newline.
        bytes: Vec<u8>,
        /// Retention policy to apply after the append completes.
        retention: AuditRetentionPolicy,
    },
    /// Append agent transcript entries through the transcript store.
    PersistTranscriptEntries {
        /// Transcript store that owns validation, paths, and permissions.
        store: AgentTranscriptStore,
        /// Destination transcript file used for diagnostics.
        path: PathBuf,
        /// Exact immutable append proposal, including original row identities.
        batch: crate::storage::transcript::TranscriptAppendBatch,
    },
    /// Admit initial fork rows and authority together, then retire its receipt.
    /// Admission completes the initial publication before this effect is released
    /// to the persistence worker. An empty tail still has a complete owner.
    PersistInitialTranscript {
        /// Store that owns the initial archive, projection and receipt.
        store: AgentTranscriptStore,
        /// Exact initial archive target used for ownership and diagnostics.
        path: PathBuf,
        /// Complete validated initial payload; must carry an initial epoch.
        batch: crate::storage::transcript::TranscriptAppendBatch,
    },
    /// Publish one frozen canonical head through the existing ordered lane.
    PersistReplayEpoch {
        /// Physical attempt guard retained through actual blocking retirement.
        attempt: crate::runtime::RuntimeReplayEpochAttempt,
    },
    /// Replace one active-session metadata checkpoint on the persistence worker.
    PersistAgentSessionMetadata {
        /// Transcript store that owns the checkpoint and action catalogs.
        store: AgentTranscriptStore,
        /// Durable Mezzanine session whose bindings are checkpointed.
        mezzanine_session_id: String,
        /// Monotonic actor-owned snapshot generation for stale-result fencing.
        generation: u64,
        /// Number of prior worker retries for this immutable checkpoint.
        retry_attempt: u8,
        /// Immutable pane-to-agent-session bindings captured by the actor.
        records: Vec<AgentSessionMetadata>,
    },
    /// Append agent presentation entries through the ordered persistence worker.
    PersistPresentationEntries {
        /// Transcript store that owns validation, paths, and permissions.
        store: AgentTranscriptStore,
        /// Destination presentation file captured at admission.
        path: PathBuf,
        /// Actor-issued identity, independent of sequence or row count.
        attempt: u64,
        /// Original live screen for ordinary output; peer receipts recover separately.
        screen_owner: Option<u64>,
        /// Unsequenced entries to append in actor enqueue order.
        entries: Vec<crate::storage::transcript::AgentPresentationEntry>,
    },
    /// Execute one saved-session archive lifecycle operation on a blocking worker.
    /// Persist one immutable settled steering occurrence with exact acknowledgement.
    PersistSteeringPresentation {
        /// Store and destination captured at initial publication.
        store: AgentTranscriptStore,
        path: PathBuf,
        /// Identity-bearing source; never pending input.
        entry: Box<crate::storage::transcript::AgentPresentationEntry>,
        /// Actor-owned attempt fence and bounded retry count.
        generation: u64,
        retry_attempt: u8,
    },
    /// Execute one saved-session archive lifecycle operation on a blocking worker.
    #[allow(
        dead_code,
        reason = "archive effects are constructed by the dependent resume browser work"
    )]
    PersistSessionArchive {
        /// Transcript store owning the active and archived payloads.
        store: AgentTranscriptStore,
        /// Durable conversation identity.
        conversation_id: String,
        /// Archive, restore, or delete operation to execute.
        operation: SessionArchiveOperation,
    },
    /// Enforce active saved-session age and count retention on a blocking worker.
    PersistSavedSessionRetention {
        /// Transcript store owning active and archived saved sessions.
        store: AgentTranscriptStore,
        /// Wall-clock time used to compute the inclusive age cutoff.
        now_unix_seconds: u64,
        /// Durable conversations protected by live pane bindings.
        protected_conversation_ids: std::collections::BTreeSet<String>,
        /// Whether settlement must schedule the next daily maintenance pass.
        schedule_next: bool,
    },
    /// Append one submitted prompt to the shared prompt-history file.
    PersistPromptHistory {
        /// Transcript store that owns the shared history rewrite.
        store: AgentTranscriptStore,
        /// Destination prompt-history file used for diagnostics.
        path: PathBuf,
        /// Conversation identity used for validation.
        conversation_id: String,
        /// Prompt text and collapsed-paste provenance to append.
        prompt: mez_mux::readline::ReadlineHistoryEntry,
    },
    /// Append one submitted command prompt entry to the shared command
    /// prompt-history file.
    PersistCommandPromptHistory {
        /// Transcript store that owns the command prompt history rewrite.
        store: AgentTranscriptStore,
        /// Destination command prompt-history file used for diagnostics.
        path: PathBuf,
        /// Command text and collapsed-paste provenance to append.
        command: mez_mux::readline::ReadlineHistoryEntry,
    },
    /// Apply a session registry update through the persistence worker.
    PersistRegistry {
        /// Filesystem-backed session registry handle.
        registry: SessionRegistry,
        /// Registry mutation derived from current actor-owned session state.
        update: RuntimeRegistryUpdatePlan,
    },
    /// Flush styled output to an attached client.
    FlushClientOutput {
        /// Stores the client id value for this data structure.
        ///
        /// The field is part of structured state exchanged across this module
        /// boundary and should remain aligned with the owning type invariant.
        client_id: ClientId,
        /// Focus-label presentation IDs painted into this exact frame.
        presentation_ids: Vec<u64>,
        /// Stores the lines value for this data structure.
        ///
        /// The field is part of structured state exchanged across this module
        /// boundary and should remain aligned with the owning type invariant.
        lines: Vec<String>,
        /// Stores the line style spans value for this data structure.
        ///
        /// The field is part of structured state exchanged across this module
        /// boundary and should remain aligned with the owning type invariant.
        line_style_spans: Vec<Vec<TerminalStyleSpan>>,
        /// Stores the modes value for this data structure.
        ///
        /// The field is part of structured state exchanged across this module
        /// boundary and should remain aligned with the owning type invariant.
        modes: AttachedTerminalOutputModes,
    },
}

/// Reason a client render was invalidated.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RenderInvalidationReason {
    /// Pane output changed visible content.
    PaneOutput,
    /// Layout geometry changed.
    Layout,
    /// Client size changed.
    Resize,
    /// Agent prompt or display state changed.
    AgentPrompt,
    /// Command, help, or copy-mode overlay changed.
    Overlay,
    /// Runtime theme or presentation settings changed.
    #[allow(
        dead_code,
        reason = "render invalidation taxonomy is handled by presentation workers"
    )]
    Configuration,
    /// An active pane divider moved without exposing resized pane content.
    ResizeDrag,
    /// Cursor blink phase changed and clients should repaint the cursor.
    CursorBlink,
    /// Runtime status-line fields changed.
    StatusLine,
    /// A full repaint is required after mode exit or presentation recovery.
    FullRedraw,
}

/// Persistence worker target.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PersistenceTarget {
    /// Audit JSONL.
    AuditLog,
    /// Agent transcript storage.
    Transcript,
    /// Durable provider token accounting.
    TokenUsage,
    /// Snapshot repository.
    #[allow(
        dead_code,
        reason = "persistence taxonomy is handled by effect workers"
    )]
    Snapshot,
    /// Configuration file.
    Config,
    /// Session registry file.
    Registry,
    /// Project-local configuration file.
    ProjectConfig,
    /// Project instruction scaffold file.
    ProjectInstruction,
    /// File-backed pane pipe output.
    PanePipe,
}

impl PersistenceTarget {
    /// Returns the stable target name used in runtime diagnostics.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::AuditLog => "audit_log",
            Self::Transcript => "transcript",
            Self::TokenUsage => "token_usage",
            Self::Snapshot => "snapshot",
            Self::Config => "config",
            Self::Registry => "registry",
            Self::ProjectConfig => "project_config",
            Self::ProjectInstruction => "project_instruction",
            Self::PanePipe => "pane_pipe",
        }
    }
}

/// Persistence worker file-write behavior.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PersistenceWriteMode {
    /// Append bytes to the end of the file, creating it when absent.
    Append,
    /// Replace the file contents, creating it when absent.
    Replace,
    /// Create a new file and fail if the destination already exists.
    CreateNew,
}

/// Maximum events submitted to the actor in one ingress batch.
///
/// The actor applies one batch per request without draining other work in
/// between, so oversized producer batches are split into chunks of this size
/// before submission instead of delaying every other request behind them.
pub const MAX_RUNTIME_EVENT_BATCH_EVENTS: usize = 32;

/// Ordered batch of runtime events received from one async wakeup.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RuntimeEventBatch {
    /// Events in delivery order.
    pub events: Vec<RuntimeEvent>,
}

impl RuntimeEventBatch {
    /// Creates an empty event batch.
    pub fn new() -> Self {
        Self::default()
    }

    /// Appends one event to the batch.
    pub fn push(&mut self, event: RuntimeEvent) {
        self.events.push(event);
    }

    /// Splits this batch into bounded chunks in actor application order.
    ///
    /// The actor applies one batch per request without draining other work in
    /// between, so oversized producer batches are chunked before submission.
    /// Chunking happens after `prioritized_events` so the documented priority
    /// ordering is preserved across chunks rather than only inside each one.
    pub fn into_bounded_chunks(self, max_events: usize) -> Vec<RuntimeEventBatch> {
        let max_events = max_events.max(1);
        let mut chunks = Vec::new();
        let mut chunk = RuntimeEventBatch::new();
        for event in self.prioritized_events() {
            chunk.push(event);
            if chunk.events.len() >= max_events {
                chunks.push(std::mem::take(&mut chunk));
            }
        }
        if !chunk.events.is_empty() {
            chunks.push(chunk);
        }
        chunks
    }

    /// Returns events in actor application order while preserving FIFO order
    /// inside each priority class.
    ///
    /// Actor ingress keeps lifecycle-sensitive events ahead of ordinary work,
    /// moves interactive pane completions before timer maintenance, and leaves
    /// unrelated event families in their arrival order. This prevents a ready
    /// PTY output event from sitting behind timer work when both events were
    /// collected by the same async wakeup.
    pub fn prioritized_events(self) -> Vec<RuntimeEvent> {
        let mut indexed_events: Vec<(usize, RuntimeEvent)> =
            self.events.into_iter().enumerate().collect();
        indexed_events
            .sort_by_key(|(index, event)| (runtime_event_application_priority(event), *index));
        indexed_events.into_iter().map(|(_, event)| event).collect()
    }

    /// Returns stable event-family names in delivery order.
    pub fn families(&self) -> Vec<&'static str> {
        self.events.iter().map(RuntimeEvent::family).collect()
    }

    /// Builds an actor ingress report without mutating runtime state.
    pub fn ingress_report(&self) -> RuntimeEventIngressReport {
        RuntimeEventIngressReport {
            accepted: self.events.len(),
            applied: 0,
            side_effects: 0,
            families: self.families(),
        }
    }
}

/// Returns the actor application priority for one runtime event.
const fn runtime_event_application_priority(event: &RuntimeEvent) -> u8 {
    match event {
        RuntimeEvent::Shutdown(_) | RuntimeEvent::Process(_) => 0,
        RuntimeEvent::PaneProcess {
            event: PaneProcessEvent::Process(_),
            ..
        } => 0,
        RuntimeEvent::Pane(PaneEvent::Output { .. })
        | RuntimeEvent::Pane(PaneEvent::InputWritten { .. })
        | RuntimeEvent::Pane(PaneEvent::Resized { .. })
        | RuntimeEvent::PaneProcess {
            event:
                PaneProcessEvent::Pane(
                    PaneEvent::Output { .. }
                    | PaneEvent::InputWritten { .. }
                    | PaneEvent::Resized { .. },
                ),
            ..
        } => 1,
        RuntimeEvent::Timer(_) => 3,
        RuntimeEvent::Client(_)
        | RuntimeEvent::Pane(_)
        | RuntimeEvent::PaneProcess { .. }
        | RuntimeEvent::AgentProvider(_)
        | RuntimeEvent::NativeShell(_)
        | RuntimeEvent::NativeShellProgress(_)
        | RuntimeEvent::ApprovedExternalActionProgress(_)
        | RuntimeEvent::AgentCompaction(_)
        | RuntimeEvent::AgentRemember(_)
        | RuntimeEvent::AgentSessionTitle(_)
        | RuntimeEvent::Hook(_)
        | RuntimeEvent::Persistence(_)
        | RuntimeEvent::HostClipboard(_)
        | RuntimeEvent::StatusPill(_)
        | RuntimeEvent::PaneStatusProvider(_) => 2,
    }
}

/// Report returned after the actor accepts an async runtime event batch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuntimeEventIngressReport {
    /// Number of events accepted by the actor.
    pub accepted: usize,
    /// Number of events applied to live runtime state by the actor.
    pub applied: usize,
    /// Number of actor side effects queued while applying the batch.
    pub side_effects: usize,
    /// Stable event-family names in delivery order.
    pub families: Vec<&'static str>,
}

/// Result of applying one transport-neutral runtime transition.
///
/// The transition records whether domain state changed and the ordered effects
/// an adapter must execute. It contains no Tokio handles or transport state, so
/// synchronous tests and asynchronous actors can share the same contract.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct RuntimeTransition {
    /// Whether the event changed authoritative runtime state.
    pub(crate) applied: bool,
    /// Ordered external work emitted by the state transition.
    pub(crate) side_effects: Vec<RuntimeSideEffect>,
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Verifies oversized batches split into bounded chunks that preserve the
    /// batch's actor application order.
    ///
    /// The actor applies one batch per request, so an oversized producer batch
    /// must be chunked after prioritization; otherwise a high-priority event
    /// that arrived late in the batch could apply after lower-priority work
    /// from an earlier chunk.
    #[test]
    fn oversized_batches_split_into_bounded_prioritized_chunks() {
        let client = mez_core::ids::ClientId::opaque("client-bounded-chunks".to_string()).unwrap();
        let mut batch = RuntimeEventBatch::new();
        // A low-priority client signal arrives first and a higher-priority pane
        // output event arrives last, so chunking must sort before splitting.
        batch.push(RuntimeEvent::Client(ClientEvent::ResizeSignal {
            client_id: client.clone(),
        }));
        batch.push(RuntimeEvent::Pane(PaneEvent::Output {
            pane_id: "%1".to_string(),
            bytes: vec![b'x'],
        }));
        batch.push(RuntimeEvent::Client(ClientEvent::ResizeSignal {
            client_id: client.clone(),
        }));
        batch.push(RuntimeEvent::Client(ClientEvent::ResizeSignal {
            client_id: client,
        }));
        let expected = batch.clone().prioritized_events();
        let chunks = batch.into_bounded_chunks(2);
        assert_eq!(chunks.len(), 2);
        assert!(
            chunks.iter().all(|chunk| chunk.events.len() <= 2),
            "{chunks:?}"
        );
        assert!(
            matches!(
                chunks[0].events[0],
                RuntimeEvent::Pane(PaneEvent::Output { .. })
            ),
            "prioritization must happen before chunking: {chunks:?}"
        );
        let flattened = chunks
            .into_iter()
            .flat_map(|chunk| chunk.events)
            .collect::<Vec<_>>();
        assert_eq!(flattened, expected);
    }
}
