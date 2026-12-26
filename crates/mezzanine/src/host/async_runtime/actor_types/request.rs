//! The complete command envelope accepted by the async runtime actor.

use super::{
    AgentId, AsyncClientRenderToken, AsyncControlInputResult, AsyncMessageFanout,
    AsyncMessageInputResult, AsyncRenderedClientFlush, AsyncRenderedClientFrame,
    AsyncRuntimeActorMetrics, AsyncTerminalClientConfigInput, AsyncTerminalClientConfigSnapshot,
    AttachedClientStepApplication, AttachedTerminalClientStepPlan, ClientId, ClientStatusLine,
    ClientViewRole, ControlConnectionState, MessageConnection, PaneProcess, PaneResizeUpdate,
    RenderedClientView, Result, RuntimeAgentCompactionDispatch, RuntimeAgentProviderDispatch,
    RuntimeAgentProviderTask, RuntimeAgentRememberDispatch, RuntimeAgentSessionTitleDispatch,
    RuntimeApprovedExternalActionDispatch, RuntimeApprovedExternalActionOutcome, RuntimeEventBatch,
    RuntimeEventIngressReport, RuntimeEventWakeup, RuntimeLifecycleState,
    RuntimeProviderInfoRefreshOutcome, RuntimeSideEffect, RuntimeSnapshotControlAsyncOutcome,
    RuntimeSnapshotControlAsyncWork, Size, SnapshotRepository, TerminalClientLoopConfig, oneshot,
};
use crate::runtime::PaneProcessInstance;
use crate::runtime::RuntimeAgentPromptProviderInfoRefresh;
use crate::runtime::RuntimeNativeShellDispatch;
#[cfg(test)]
use crate::runtime::{PaneInputDispatch, RuntimeEventConnectionTable};
use crate::runtime::{RuntimeAgentProviderPreparationOutcome, RuntimeAgentProviderPreparationWork};
use std::time::Instant;

/// Exact post-claim dispatch, never an instruction to reacquire a lease.
#[derive(Debug)]
pub(in crate::host::async_runtime) enum BudgetPersistenceDispatch {
    Provider(Box<crate::runtime::RuntimeAgentProviderPersistenceWork>),
    Fork(Box<crate::runtime::RuntimeOrderedForkWork>),
}

/// Actor disposition for external delivery, independent of storage.
pub(in crate::host::async_runtime) enum ExternalActionCompletion {
    Applied(bool),
    RetainedAuditRefusal(crate::MezError),
}

/// Original producer reply retained while its transcript receipts are synced.
pub(in crate::host::async_runtime) enum TranscriptReceiptReply {
    /// Startup transfer has no caller, but still gates the worker lane.
    Startup,
    /// One of a bounded set of independently admitted ordinary receipts.
    Group(std::sync::Arc<std::sync::Mutex<TranscriptReceiptGroup>>),
    /// Test recovery observes the result of retry admission.
    #[cfg(test)]
    Recovery(oneshot::Sender<Result<usize>>, usize),
    /// Resume a later control frame only after the preceding frame's receipt settles.
    ControlContinuation(Box<AsyncRuntimeRequest>),
    /// A control response whose applied transcript rows must be recoverable.
    Control(
        oneshot::Sender<Result<AsyncControlInputResult>>,
        Box<Result<AsyncControlInputResult>>,
    ),
    /// A terminal or agent-shell command response.
    Command(oneshot::Sender<Result<String>>, Result<String>),
    /// Textual status work whose preceding sequence mutations need receipts.
    TerminalStatus(
        Box<crate::runtime::RuntimeTerminalStatusWork>,
        oneshot::Sender<Result<String>>,
    ),
    /// Framed status work and its ordered reply continuation after receipts.
    StatusControl(
        Option<Box<crate::runtime::StatusControlWork>>,
        Box<AsyncRuntimeRequest>,
    ),
    /// Original command prefix receipts must settle before its selected I/O.
    TerminalLayout {
        sequence: Box<crate::runtime::RuntimeTerminalSequence>,
        work: Box<crate::runtime::RuntimeTerminalSequenceWork>,
        reply: Box<TranscriptReceiptReply>,
    },
    /// Final sequence effects precede any buffered attached actions or reply.
    TerminalLayoutTail(Box<super::super::actor::terminal_layout::TerminalLayoutPublication>),
    /// A settled asynchronous action or command result.
    Applied(oneshot::Sender<Result<bool>>, Result<bool>),
    /// External delivery, including a retained negative disposition.
    ExternalAction(
        oneshot::Sender<Result<ExternalActionCompletion>>,
        Result<ExternalActionCompletion>,
    ),
    /// Interactive terminal step whose transcript effects require a receipt.
    TerminalStep(
        oneshot::Sender<Result<AttachedClientStepApplication>>,
        Result<AttachedClientStepApplication>,
    ),
    /// Event ingress report for a service-owned transition.
    Event(
        oneshot::Sender<Result<RuntimeEventIngressReport>>,
        RuntimeEventIngressReport,
    ),
    /// Partial event failure can leave already-applied transcript work queued.
    EventError(
        oneshot::Sender<Result<RuntimeEventIngressReport>>,
        crate::error::MezError,
    ),
    /// The actor keeps any application error independently of this reply.
    /// A worker records failure before ingress, never success or authority.
    HookEvent(
        oneshot::Sender<Result<RuntimeEventIngressReport>>,
        Result<RuntimeEventIngressReport>,
        std::sync::Arc<std::sync::OnceLock<crate::MezError>>,
    ),
    /// Number of accepted direct side effects.
    SideEffects(oneshot::Sender<Result<usize>>, usize),
}

impl TranscriptReceiptReply {
    /// Group membership binds this observation to the same producer even
    /// when a follower is dispatched much later than its predecessor.
    pub(in crate::host::async_runtime) fn observe_hook_failure(
        &self,
        results: &[(u64, Result<TranscriptReceiptAcceptance>)],
    ) {
        let Some(error) = results.iter().find_map(|(_, result)| result.as_ref().err()) else {
            return;
        };
        let record = |reply: &Self| {
            if let Self::HookEvent(_, _, failure) = reply {
                let _ = failure.set(error.clone());
            }
        };
        if let Self::Group(group) = self {
            if let Some(reply) = group
                .lock()
                .expect("actor-owned receipt reply group")
                .reply
                .as_ref()
            {
                record(reply);
            }
        } else {
            record(self);
        }
    }
}

impl std::fmt::Debug for TranscriptReceiptReply {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("TranscriptReceiptReply { .. }")
    }
}

/// Actor-owned reply state shared by the completion envelopes. Workers never
/// mutate it. The lowest claim ID preserves the producer's first error order.
pub(in crate::host::async_runtime) struct TranscriptReceiptGroup {
    pub remaining: std::collections::BTreeSet<u64>,
    pub reply: Option<TranscriptReceiptReply>,
    pub failure: Option<(u64, bool, crate::MezError)>,
    #[cfg(test)]
    pub admitted: usize,
}

/// One original journal selection and its descriptor reservation. Clones of
/// the enclosing Arc share the permit until both actor and worker release it.
#[derive(Debug)]
pub(in crate::host::async_runtime) struct LiveTranscriptReceipt {
    pub selection: mez_transcript_store::receipts::OrdinaryReceiptSelection,
    pub _permit: std::sync::Arc<tokio::sync::OwnedSemaphorePermit>,
}

/// Only typed initial receipts succeed without an ordinary journal selection.
pub(in crate::host::async_runtime) type TranscriptReceiptAcceptance =
    Option<std::sync::Arc<LiveTranscriptReceipt>>;

/// Timestamped command envelope accepted by the serialized runtime actor.
pub(in crate::host::async_runtime) struct AsyncRuntimeRequestEnvelope {
    /// Fixed request family captured without allocating a dynamic label.
    pub(in crate::host::async_runtime) family:
        crate::host::async_runtime::AsyncRuntimeRequestFamily,
    /// Fixed bounded-fair scheduling lane independent of metric attribution.
    pub(in crate::host::async_runtime) lane: crate::host::async_runtime::AsyncRuntimeRequestLane,
    /// Whether this command contributes actor queue and handler observations.
    pub(in crate::host::async_runtime) record_actor_latency: bool,
    /// Monotonic enqueue timestamp used to measure dequeue latency.
    pub(in crate::host::async_runtime) enqueued_at: Instant,
    /// Typed actor command payload.
    pub(in crate::host::async_runtime) request: AsyncRuntimeRequest,
}

impl std::fmt::Debug for AsyncRuntimeRequestEnvelope {
    /// Formats scheduling metadata without requiring request payloads to expose their contents.
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("AsyncRuntimeRequestEnvelope")
            .field("family", &self.family)
            .field("lane", &self.lane)
            .field("record_actor_latency", &self.record_actor_latency)
            .finish_non_exhaustive()
    }
}

impl AsyncRuntimeRequestEnvelope {
    /// Captures one request's fixed family and monotonic enqueue timestamp.
    pub(in crate::host::async_runtime) fn new(request: AsyncRuntimeRequest) -> Self {
        Self {
            family: request.family(),
            lane: request.scheduling_lane(),
            record_actor_latency: request.records_actor_latency(),
            enqueued_at: Instant::now(),
            request,
        }
    }
}

/// Carries Async Runtime Request state for this subsystem.
///
/// The type keeps related data explicit so callers can inspect and move
/// structured runtime state without parsing display text.
pub(in crate::host::async_runtime) enum AsyncRuntimeRequest {
    /// Panics in the serialized actor for isolated runtime-ownership tests only.
    #[cfg(test)]
    PanicForTests {
        /// Remains unanswered so the actual caller observes actor transport loss.
        reply: oneshot::Sender<()>,
    },
    /// Seeds an ordinary append through the service-owned fixture producer.
    #[cfg(test)]
    QueueServiceTranscriptForTests {
        effect: RuntimeSideEffect,
        reply: oneshot::Sender<Result<usize>>,
    },
    /// Read-only exact actor claim observation, never persistence acceptance.
    #[cfg(test)]
    OwnsTranscriptClaimForTests {
        batch: crate::storage::transcript::TranscriptAppendBatch,
        path: std::path::PathBuf,
        reply: oneshot::Sender<bool>,
    },
    /// Observes matching work in the next writer drain without claiming it.
    #[cfg(test)]
    HasReadyTranscriptAppendForTests {
        limit: usize,
        matches: Box<dyn Fn(&mez_agent::transcript::TranscriptEntry) -> bool + Send>,
        reply: oneshot::Sender<bool>,
    },
    /// Installs the shared diagnostics registry for one host-routed Iroh connection.
    SetHostRoutedIrohDiagnostics {
        /// Privacy-safe registry populated by the host-owned path sampler.
        diagnostics: crate::runtime::RuntimeIrohDiagnostics,
        /// Confirms that the serialized runtime mutation completed.
        reply: oneshot::Sender<()>,
    },
    /// Represents the Lifecycle State case for this enumeration.
    ///
    /// Callers use this variant to describe one explicit state or command path
    /// without relying on stringly typed status values.
    LifecycleState {
        /// Stores the reply value for this data structure.
        ///
        /// The field is part of structured state exchanged across this module
        /// boundary and should remain aligned with the owning type invariant.
        reply: oneshot::Sender<RuntimeLifecycleState>,
    },
    /// Returns the bounded power-inhibition projection owned by the runtime.
    PowerInhibitionStatus {
        /// Receives configured policy plus the latest desired and confirmed state.
        reply: oneshot::Sender<Option<crate::runtime::RuntimePowerInhibitionStatus>>,
    },
    /// Captures and persists one actor-consistent host checkpoint.
    CreateHostCheckpoint {
        /// Repository receiving the immutable checkpoint payload and manifest.
        snapshots: SnapshotRepository,
        /// Stable checkpoint identity selected by the host coordinator.
        snapshot_id: String,
        /// Optional operator-facing checkpoint label.
        name: Option<String>,
        /// Receives the committed snapshot metadata after asynchronous I/O.
        reply: oneshot::Sender<Result<crate::storage::snapshot::SnapshotState>>,
    },
    /// Represents the Metrics case for this enumeration.
    ///
    /// Callers use this variant to describe one explicit state or command path
    /// without relying on stringly typed status values.
    #[allow(
        dead_code,
        reason = "typed actor request retained for complete host service API"
    )]
    Metrics {
        /// Stores the reply value for this data structure.
        ///
        /// The field is part of structured state exchanged across this module
        /// boundary and should remain aligned with the owning type invariant.
        reply: oneshot::Sender<AsyncRuntimeActorMetrics>,
    },
    /// Records one fixed worker-phase latency without a dynamic label.
    RecordLatencyPhase {
        /// Fixed phase receiving this observation.
        phase: crate::host::async_runtime::AsyncRuntimeLatencyPhase,
        /// Saturated elapsed milliseconds for the phase.
        elapsed_ms: u64,
    },
    /// Sends bytes directly to one process-owned pane for boundary tests.
    #[cfg(test)]
    WriteInputToPane {
        /// Primary client authorizing the pane input.
        primary_client_id: ClientId,
        /// Pane whose process terminal receives the bytes.
        pane_id: String,
        /// Exact bytes to write to the pane process.
        input: Vec<u8>,
        /// Receives the queued pane-input dispatch metadata.
        reply: oneshot::Sender<Result<PaneInputDispatch>>,
    },
    /// Reads the managed-shell child and restoration lifecycle for boundary tests.
    #[cfg(test)]
    ManagedShellLifecycleState {
        /// Pane whose managed-shell handoff is observed.
        pane_id: String,
        /// Receives child-active, bootstrap-pending, and restoration-pending flags.
        reply: oneshot::Sender<(bool, bool, bool)>,
    },
    /// Reads semantic bootstrap-certification state for boundary tests.
    #[cfg(test)]
    PaneCertificationSnapshot {
        /// Pane whose certification state is observed.
        pane_id: String,
        /// Receives one internally consistent actor-owned state snapshot.
        reply: oneshot::Sender<crate::host::async_runtime::AsyncPaneCertificationSnapshot>,
    },
    /// Reads the retained process presentation during a managed-shell handoff.
    #[cfg(test)]
    ManagedShellProcessScreenText {
        /// Pane whose retained process screen is observed.
        pane_id: String,
        /// Receives the current normal-screen content joined by newlines.
        reply: oneshot::Sender<String>,
    },
    /// Reads whether the managed Zsh adapter completed startup admission.
    #[cfg(test)]
    ManagedZshAdmissionReady {
        /// Pane whose managed Zsh adapter is observed.
        pane_id: String,
        /// Receives whether the current process installed a usable trigger.
        reply: oneshot::Sender<bool>,
    },
    /// Represents the Render Client View case for this enumeration.
    ///
    /// Callers use this variant to describe one explicit state or command path
    /// without relying on stringly typed status values.
    #[allow(
        dead_code,
        reason = "typed actor request retained for complete host service API"
    )]
    RenderClientView {
        /// Stores the role value for this data structure.
        ///
        /// The field is part of structured state exchanged across this module
        /// boundary and should remain aligned with the owning type invariant.
        role: ClientViewRole,
        /// Stores the client size value for this data structure.
        ///
        /// The field is part of structured state exchanged across this module
        /// boundary and should remain aligned with the owning type invariant.
        client_size: Size,
        /// Stores the config value for this data structure.
        ///
        /// The field is part of structured state exchanged across this module
        /// boundary and should remain aligned with the owning type invariant.
        config: TerminalClientLoopConfig,
        /// Stores the reply value for this data structure.
        ///
        /// The field is part of structured state exchanged across this module
        /// boundary and should remain aligned with the owning type invariant.
        reply: oneshot::Sender<Result<Option<RenderedClientView>>>,
    },
    /// Represents the Render Client Frame case for this enumeration.
    ///
    /// Callers use this variant to describe one explicit state or command path
    /// without relying on stringly typed status values.
    RenderClientFrame {
        /// Exact attached client whose presentation is rendered.
        client_id: ClientId,
        /// Stores the role value for this data structure.
        ///
        /// The field is part of structured state exchanged across this module
        /// boundary and should remain aligned with the owning type invariant.
        role: ClientViewRole,
        /// Stores the client size value for this data structure.
        ///
        /// The field is part of structured state exchanged across this module
        /// boundary and should remain aligned with the owning type invariant.
        client_size: Size,
        /// Stores the config value for this data structure.
        ///
        /// The field is part of structured state exchanged across this module
        /// boundary and should remain aligned with the owning type invariant.
        config: AsyncTerminalClientConfigInput,
        /// Stores the render value for this data structure.
        ///
        /// The field is part of structured state exchanged across this module
        /// boundary and should remain aligned with the owning type invariant.
        render: bool,
        /// Stores the reply value for this data structure.
        ///
        /// The field is part of structured state exchanged across this module
        /// boundary and should remain aligned with the owning type invariant.
        reply: oneshot::Sender<Result<AsyncRenderedClientFrame>>,
    },
    /// Captures immutable inputs for one exact attached-client base frame.
    CaptureClientRenderWork {
        /// Exact attached client whose presentation is captured.
        client_id: ClientId,
        /// Render role selected by the caller.
        role: ClientViewRole,
        /// Client viewport used by the pure renderer.
        client_size: Size,
        /// Configuration reused only while its generation remains current.
        config: AsyncTerminalClientConfigInput,
        /// Receives immutable worker-owned render inputs.
        reply: oneshot::Sender<Result<super::AsyncClientRenderWork>>,
    },
    /// Completes one worker-composed base frame after generation validation.
    CompleteClientRenderWork {
        /// Actor-captured render ownership and immutable source metadata.
        work: Box<super::AsyncClientRenderWork>,
        /// Base frame composed without borrowing runtime state.
        view: Option<RenderedClientView>,
        /// Receives the accepted frame or a stale-generation error.
        reply: oneshot::Sender<Result<AsyncRenderedClientFrame>>,
    },
    /// Captures immutable inputs for one exact Iroh client render snapshot.
    CaptureIrohClientRenderWork {
        /// Exact attached primary or observer whose view is captured.
        client_id: ClientId,
        /// Receives immutable worker-owned render inputs, or no work after detach.
        reply: oneshot::Sender<Result<Option<super::AsyncClientRenderWork>>>,
    },
    /// Finalizes one worker-composed Iroh client render snapshot.
    CompleteIrohClientRenderWork {
        /// Actor-captured render ownership and immutable source metadata.
        work: Box<super::AsyncClientRenderWork>,
        /// Base frame composed without borrowing runtime state.
        view: Option<RenderedClientView>,
        /// Whether the transport must discard its retained output base.
        invalidate_output: bool,
        /// Receives the exact current snapshot or a stale-generation error.
        reply: oneshot::Sender<Result<Option<super::AsyncIrohRenderSnapshot>>>,
    },
    /// Arms focus labels after their frame reaches a transport commit boundary.
    AcknowledgeZenFocusLabelPresentations {
        /// Exact attached client whose projected labels were presented.
        client_id: ClientId,
        /// Generation identities painted into the committed frame.
        presentation_ids: Vec<u64>,
        /// Wall-clock presentation instant used to start each lifetime.
        presented_at_ms: u64,
        /// Reports the number of render timers scheduled after arming.
        reply: oneshot::Sender<Result<usize>>,
    },
    /// Represents the Render Client Side Effect case for this enumeration.
    ///
    /// Callers use this variant to describe one explicit state or command path
    /// without relying on stringly typed status values.
    #[allow(
        dead_code,
        reason = "typed actor request retained for complete host service API"
    )]
    RenderClientSideEffect {
        /// Stores the client id value for this data structure.
        ///
        /// The field is part of structured state exchanged across this module
        /// boundary and should remain aligned with the owning type invariant.
        client_id: ClientId,
        /// Invalidation cause that selected this render side effect.
        reason: crate::runtime::RenderInvalidationReason,
        /// Stores the config value for this data structure.
        ///
        /// The field is part of structured state exchanged across this module
        /// boundary and should remain aligned with the owning type invariant.
        config: TerminalClientLoopConfig,
        /// Stores the status value for this data structure.
        ///
        /// The field is part of structured state exchanged across this module
        /// boundary and should remain aligned with the owning type invariant.
        status: Option<ClientStatusLine>,
        /// Stores the cursor blink elapsed ms value for this data structure.
        ///
        /// The field is part of structured state exchanged across this module
        /// boundary and should remain aligned with the owning type invariant.
        cursor_blink_elapsed_ms: u64,
        /// Stores the reply value for this data structure.
        ///
        /// The field is part of structured state exchanged across this module
        /// boundary and should remain aligned with the owning type invariant.
        reply: oneshot::Sender<Result<Option<AsyncRenderedClientFlush>>>,
    },
    /// Represents the Ensure Client Render Timers case for this enumeration.
    ///
    /// Callers use this variant to describe one explicit state or command path
    /// without relying on stringly typed status values.
    EnsureClientRenderTimers {
        /// Stores the client id value for this data structure.
        ///
        /// The field is part of structured state exchanged across this module
        /// boundary and should remain aligned with the owning type invariant.
        client_id: ClientId,
        /// Stores the reply value for this data structure.
        ///
        /// The field is part of structured state exchanged across this module
        /// boundary and should remain aligned with the owning type invariant.
        reply: oneshot::Sender<Result<usize>>,
    },
    /// Resolves or refreshes a shared terminal configuration snapshot.
    ///
    /// Callers use this variant to describe one explicit state or command path
    /// without relying on stringly typed status values.
    TerminalClientLoopConfigSnapshot {
        /// Stores the config value for this data structure.
        ///
        /// The field is part of structured state exchanged across this module
        /// boundary and should remain aligned with the owning type invariant.
        config: AsyncTerminalClientConfigInput,
        /// Stores the reply value for this data structure.
        ///
        /// The field is part of structured state exchanged across this module
        /// boundary and should remain aligned with the owning type invariant.
        reply: oneshot::Sender<Result<AsyncTerminalClientConfigSnapshot>>,
    },
    /// Represents the Handle Control Input case for this enumeration.
    ///
    /// Callers use this variant to describe one explicit state or command path
    /// without relying on stringly typed status values.
    HandleControlInput {
        /// Retains attachment cleanup across routed initialization handoff.
        retain_connection_cleanup: bool,
        /// The public caller, independently of any frame-local reply channel.
        caller_lifetime: Option<tokio::sync::watch::Receiver<()>>,
        /// Stores the input value for this data structure.
        ///
        /// The field is part of structured state exchanged across this module
        /// boundary and should remain aligned with the owning type invariant.
        input: Vec<u8>,
        /// Stores the max content length value for this data structure.
        ///
        /// The field is part of structured state exchanged across this module
        /// boundary and should remain aligned with the owning type invariant.
        max_content_length: usize,
        /// Stores the connection value for this data structure.
        ///
        /// The field is part of structured state exchanged across this module
        /// boundary and should remain aligned with the owning type invariant.
        connection: ControlConnectionState,
        /// Stores the reply value for this data structure.
        ///
        /// The field is part of structured state exchanged across this module
        /// boundary and should remain aligned with the owning type invariant.
        reply: oneshot::Sender<Result<AsyncControlInputResult>>,
    },
    /// Settles a captured status query and resumes the remaining control frames.
    CompleteStatusControlInput {
        /// Lifecycle before preparation, retained even when capture fails.
        previous_lifecycle: RuntimeLifecycleState,
        /// Authorized acceptance snapshot and exact command lease.
        work: Option<Box<crate::runtime::StatusControlWork>>,
        /// Rendered report or bounded worker error.
        result: Result<String>,
        /// Original authenticated connection.
        connection: ControlConnectionState,
        /// Responses already encoded before this frame.
        output_prefix: Vec<u8>,
        /// Bytes consumed through this report frame.
        consumed_prefix: usize,
        /// Later frames retained in original order.
        remaining_input: Vec<u8>,
        /// Original framing bound.
        max_content_length: usize,
        /// Optional repository context for subsequent frames.
        snapshots: Option<SnapshotRepository>,
        /// Original plain caller's lifetime carried into successor frames.
        caller_lifetime: Option<tokio::sync::watch::Receiver<()>>,
        /// Original protocol reply owner.
        reply: oneshot::Sender<Result<AsyncControlInputResult>>,
    },
    /// Settles one bounded native enrollment observation on the actor.
    CompleteExternalEnrollmentInput {
        /// Immutable root, origin, metadata and admission reservation.
        /// Heap-owned so namespace metadata cannot inflate every actor request.
        work: Box<crate::runtime::ExternalEnrollmentWork>,
        /// Bounded native ancestry outcome, never a caller-supplied proof.
        result: Result<()>,
        /// Exact retained connection, never initialized by enrollment.
        connection: ControlConnectionState,
        /// Prior responses on the captured control continuation.
        output_prefix: Vec<u8>,
        /// Bytes consumed through the admitted frame.
        consumed: usize,
        /// Original reply owner, possibly disconnected while observation ran.
        reply: oneshot::Sender<Result<AsyncControlInputResult>>,
    },
    /// Releases one classic Copilot verification slot after the worker returns.
    #[cfg(target_os = "linux")]
    CompleteCopilotClassicObservation {
        observation: crate::runtime::ClassicObservation,
        result: Result<crate::runtime::ClassicCommit>,
        connection: ControlConnectionState,
        output_prefix: Vec<u8>,
        consumed: usize,
        reply: oneshot::Sender<Result<AsyncControlInputResult>>,
    },
    /// Settles exact durable source-end proof before publishing its reply.
    CompleteExternalSourceEndInput {
        /// Exact finite reply reservation and sealed historical retirement.
        work: Box<crate::runtime::ExternalSourceEndWork>,
        /// Worker result, independently backed by the work's stored proof.
        result: Result<()>,
        /// Original uninitialized producer connection.
        connection: ControlConnectionState,
        /// Already accepted preceding replies.
        output_prefix: Vec<u8>,
        /// Bytes consumed through the original frame.
        consumed: usize,
        /// Original reply owner, retained despite disconnection.
        reply: oneshot::Sender<Result<AsyncControlInputResult>>,
    },
    /// Completes an actor-admitted external usage commit without replaying work.
    CompleteExternalUsageInput {
        /// Immutable credential-free attribution captured before storage work.
        work: crate::runtime::ExternalUsageWork,
        /// Durable result, including absolute checkpoint on identical replay.
        result: Result<crate::storage::token_usage::ExternalUsageCommit>,
        /// Original hook connection, which acquires no ordinary client role.
        connection: ControlConnectionState,
        /// Encoded replies already accepted before this report.
        output_prefix: Vec<u8>,
        /// Number of bytes consumed from the admitted input.
        consumed: usize,
        /// Original response owner, retained even if the transport disconnects.
        reply: oneshot::Sender<Result<AsyncControlInputResult>>,
    },
    /// Settles one producer-bound request-origin persistence operation.
    CompleteExternalUsageBeginInput {
        /// Immutable metadata admission and original native binding identity.
        work: Box<crate::runtime::ExternalUsageBeginWork>,
        /// Worker-published durable origin, never a report/expense result.
        result: Result<crate::storage::token_usage::ExternalRequestOrigin>,
        /// Original capability-only native connection.
        connection: ControlConnectionState,
        /// Prior encoded replies in the exact control continuation.
        output_prefix: Vec<u8>,
        /// Original frame consumption boundary.
        consumed: usize,
        /// Reply owner retained after transport loss to finish reservation cleanup.
        reply: oneshot::Sender<Result<AsyncControlInputResult>>,
    },
    /// Represents the Handle Control Input With Snapshots case for this enumeration.
    ///
    /// Callers use this variant to describe one explicit state or command path
    /// without relying on stringly typed status values.
    HandleControlInputWithSnapshots {
        /// Stores the input value for this data structure.
        ///
        /// The field is part of structured state exchanged across this module
        /// boundary and should remain aligned with the owning type invariant.
        input: Vec<u8>,
        /// Encoded responses accumulated from earlier frames in this batch.
        output_prefix: Vec<u8>,
        /// Input bytes consumed by earlier frames in this batch.
        consumed_prefix: usize,
        /// Whether this continuation should record metrics for the full batch.
        record_metrics: bool,
        /// Stores the max content length value for this data structure.
        ///
        /// The field is part of structured state exchanged across this module
        /// boundary and should remain aligned with the owning type invariant.
        max_content_length: usize,
        /// Stores the connection value for this data structure.
        ///
        /// The field is part of structured state exchanged across this module
        /// boundary and should remain aligned with the owning type invariant.
        connection: ControlConnectionState,
        /// Stores the snapshots value for this data structure.
        ///
        /// The field is part of structured state exchanged across this module
        /// boundary and should remain aligned with the owning type invariant.
        snapshots: SnapshotRepository,
        /// Stores the reply value for this data structure.
        ///
        /// The field is part of structured state exchanged across this module
        /// boundary and should remain aligned with the owning type invariant.
        reply: oneshot::Sender<Result<AsyncControlInputResult>>,
    },
    /// Represents the Complete Snapshot Control Input case for this enumeration.
    ///
    /// Callers use this variant to describe one explicit state or command path
    /// without relying on stringly typed status values.
    CompleteSnapshotControlInput {
        /// Only the retained actor continuation may complete after its original drain.
        message_restore_drained: bool,
        /// Total input bytes consumed through the completed frame.
        consumed_prefix: usize,
        /// Encoded responses accumulated through earlier frames.
        output_prefix: Vec<u8>,
        /// Unprocessed framed input that follows the completed snapshot frame.
        remaining_input: Vec<u8>,
        /// Maximum accepted content length for subsequent frames.
        max_content_length: usize,
        /// Repository authority, retained only for snapshot-aware ingress.
        snapshots: Option<SnapshotRepository>,
        /// Preserve the plain transport's connection cleanup lease.
        retain_connection_cleanup: bool,
        /// Original plain caller, even when the reply belongs to a frame aggregator.
        caller_lifetime: Option<tokio::sync::watch::Receiver<()>>,
        /// Stores the connection value for this data structure.
        ///
        /// The field is part of structured state exchanged across this module
        /// boundary and should remain aligned with the owning type invariant.
        connection: ControlConnectionState,
        /// Stores the work value for this data structure.
        ///
        /// The field is part of structured state exchanged across this module
        /// boundary and should remain aligned with the owning type invariant.
        work: RuntimeSnapshotControlAsyncWork,
        /// Stores the outcome value for this data structure.
        ///
        /// The field is part of structured state exchanged across this module
        /// boundary and should remain aligned with the owning type invariant.
        outcome: Box<RuntimeSnapshotControlAsyncOutcome>,
        /// Stores the reply value for this data structure.
        ///
        /// The field is part of structured state exchanged across this module
        /// boundary and should remain aligned with the owning type invariant.
        reply: oneshot::Sender<Result<AsyncControlInputResult>>,
    },
    /// Selected terminal I/O completed; original sequence and reply remain owned.
    CompleteTerminalLayout {
        sequence: Box<crate::runtime::RuntimeTerminalSequence>,
        work: Box<crate::runtime::RuntimeTerminalSequenceWork>,
        outcome: Box<super::super::actor::terminal_layout::TerminalLayoutOutcome>,
        reply: Box<TranscriptReceiptReply>,
    },
    /// Buffered attached actions completed after their original layout command.
    CompleteTerminalLayoutReply {
        publication: Box<super::super::actor::terminal_layout::TerminalLayoutPublication>,
        tail: Result<AttachedClientStepApplication>,
    },
    /// Represents the Handle Message Input case for this enumeration.
    ///
    /// Callers use this variant to describe one explicit state or command path
    /// without relying on stringly typed status values.
    HandleMessageInput {
        /// Shared with the socket until this frame is consumed or discarded.
        admission: Option<std::sync::Arc<tokio::sync::OwnedSemaphorePermit>>,
        /// Stores the input value for this data structure.
        ///
        /// The field is part of structured state exchanged across this module
        /// boundary and should remain aligned with the owning type invariant.
        input: Vec<u8>,
        /// Stores the max content length value for this data structure.
        ///
        /// The field is part of structured state exchanged across this module
        /// boundary and should remain aligned with the owning type invariant.
        max_content_length: usize,
        /// Stores the connection value for this data structure.
        ///
        /// The field is part of structured state exchanged across this module
        /// boundary and should remain aligned with the owning type invariant.
        connection: MessageConnection,
        /// Stores the now ms value for this data structure.
        ///
        /// The field is part of structured state exchanged across this module
        /// boundary and should remain aligned with the owning type invariant.
        now_ms: u64,
        /// Stores the reply value for this data structure.
        ///
        /// The field is part of structured state exchanged across this module
        /// boundary and should remain aligned with the owning type invariant.
        reply: oneshot::Sender<Result<AsyncMessageInputResult>>,
        /// Socket-local identity handoff before replying; absent for fixtures.
        owner: Option<tokio::sync::watch::Sender<Option<AgentId>>>,
    },
    /// Retires the unique observational identity allocated by a raw hello.
    /// Raw transports cannot bind an existing identity; pane registrations
    /// remain independently owned and are never retired by this command.
    RetireMessageConnection {
        /// Fresh hello identity belonging to the closing connection.
        agent_id: AgentId,
        /// Cleanup completion; actor ingress failures remain critical.
        reply: oneshot::Sender<Result<()>>,
    },
    /// Represents the Message Fanout Ready For case for this enumeration.
    ///
    /// Callers use this variant to describe one explicit state or command path
    /// without relying on stringly typed status values.
    MessageFanoutReadyFor {
        /// Stores the recipient value for this data structure.
        ///
        /// The field is part of structured state exchanged across this module
        /// boundary and should remain aligned with the owning type invariant.
        recipient: AgentId,
        /// Last sequence written on this socket, if any. Unsettled offers
        /// through this sequence hold automatic fanout.
        written_through: Option<u64>,
        /// Stores the now ms value for this data structure.
        ///
        /// The field is part of structured state exchanged across this module
        /// boundary and should remain aligned with the owning type invariant.
        now_ms: u64,
        /// Stores the limit value for this data structure.
        ///
        /// The field is part of structured state exchanged across this module
        /// boundary and should remain aligned with the owning type invariant.
        limit: usize,
        /// Stores the reply value for this data structure.
        ///
        /// The field is part of structured state exchanged across this module
        /// boundary and should remain aligned with the owning type invariant.
        reply: oneshot::Sender<Result<Option<AsyncMessageFanout>>>,
    },
    /// Represents the Acknowledge Message Fanout case for this enumeration.
    ///
    /// Callers use this variant to describe one explicit state or command path
    /// without relying on stringly typed status values.
    #[cfg(test)]
    AcknowledgeMessageFanout {
        /// Stores the batch value for this data structure.
        ///
        /// The field is part of structured state exchanged across this module
        /// boundary and should remain aligned with the owning type invariant.
        batch: mez_agent::messaging::FanoutBatch,
        /// Stores the reply value for this data structure.
        ///
        /// The field is part of structured state exchanged across this module
        /// boundary and should remain aligned with the owning type invariant.
        reply: oneshot::Sender<Result<mez_agent::messaging::DeliveryCursor>>,
    },
    /// Represents the Event Wakeups case for this enumeration.
    ///
    /// Callers use this variant to describe one explicit state or command path
    /// without relying on stringly typed status values.
    #[cfg(test)]
    EventWakeups {
        /// Stores the connections value for this data structure.
        ///
        /// The field is part of structured state exchanged across this module
        /// boundary and should remain aligned with the owning type invariant.
        connections: RuntimeEventConnectionTable,
        /// Stores the limit per connection value for this data structure.
        ///
        /// The field is part of structured state exchanged across this module
        /// boundary and should remain aligned with the owning type invariant.
        limit_per_connection: usize,
        /// Stores the reply value for this data structure.
        ///
        /// The field is part of structured state exchanged across this module
        /// boundary and should remain aligned with the owning type invariant.
        reply: oneshot::Sender<Result<Vec<RuntimeEventWakeup>>>,
    },
    /// Resolves one live control client current event audience and bounded wakeups.
    EventWakeupsForClient {
        /// Initialized session client bound to the owning control connection.
        caller_client_id: ClientId,
        /// Stable event-stream identity within the owning QUIC connection.
        connection_id: String,
        /// Last event id acknowledged by the stream writer.
        last_delivered_event_id: u64,
        /// Maximum projected events returned in one actor response.
        limit_per_connection: usize,
        /// Authorized visible events or a current-role authorization failure.
        reply: oneshot::Sender<Result<Vec<RuntimeEventWakeup>>>,
    },
    /// Registers one authenticated Iroh v2 primary as an exact effect route.
    RegisterClientClipboardRoute {
        /// Exact interactive primary owning the live event stream.
        client_id: ClientId,
        /// Generation assigned to this route ownership lifetime.
        reply: oneshot::Sender<u64>,
    },
    /// Removes one exact route and discards any unsent sensitive payload.
    UnregisterClientClipboardRoute {
        /// Exact interactive primary whose event route ended.
        client_id: ClientId,
        /// Event-stream generation requesting cleanup.
        generation: u64,
        /// Confirms whether a live route was removed.
        reply: oneshot::Sender<bool>,
    },
    /// Coalesces one bounded clipboard payload into an exact live route.
    #[cfg(test)]
    EnqueueClientClipboardWrite {
        /// Exact initiating client selected by copy dispatch.
        client_id: ClientId,
        /// Sensitive clipboard contents retained only in transient actor state.
        content: String,
        /// Reports whether an eligible route accepted the bounded payload.
        reply: oneshot::Sender<bool>,
    },
    /// Takes the next unsent clipboard write for one exact route.
    TakeClientClipboardWrite {
        /// Exact event writer draining its connection-local route.
        client_id: ClientId,
        /// Event-stream generation authorized to drain the route.
        generation: u64,
        /// Pending write, if the route is live and currently has one.
        reply: oneshot::Sender<Option<crate::runtime::ClientClipboardWrite>>,
    },
    /// Consumes one short-lived Unix event binding credential.
    ConsumeUnixEventBinding {
        /// Raw bearer credential received only from the event initialization frame.
        token: String,
        /// Authenticated Unix peer uid for the event socket.
        peer_uid: u32,
        /// Exact initialized client bound to the consumed credential.
        reply: oneshot::Sender<Result<ClientId>>,
    },
    /// Represents the Apply Attached Terminal Step case for this enumeration.
    ///
    /// Callers use this variant to describe one explicit state or command path
    /// without relying on stringly typed status values.
    ApplyAttachedTerminalStep {
        /// Stores the primary client id value for this data structure.
        ///
        /// The field is part of structured state exchanged across this module
        /// boundary and should remain aligned with the owning type invariant.
        primary_client_id: ClientId,
        /// Render identity used to fence coordinate-derived actions.
        render_token: Option<AsyncClientRenderToken>,
        /// Stores the step value for this data structure.
        ///
        /// The field is part of structured state exchanged across this module
        /// boundary and should remain aligned with the owning type invariant.
        step: AttachedTerminalClientStepPlan,
        /// Stores the reply value for this data structure.
        ///
        /// The field is part of structured state exchanged across this module
        /// boundary and should remain aligned with the owning type invariant.
        reply: oneshot::Sender<Result<AttachedClientStepApplication>>,
    },
    /// Represents the Resize Attached Primary Terminal case for this enumeration.
    ///
    /// Callers use this variant to describe one explicit state or command path
    /// without relying on stringly typed status values.
    ResizeAttachedPrimaryTerminal {
        /// Stores the primary client id value for this data structure.
        ///
        /// The field is part of structured state exchanged across this module
        /// boundary and should remain aligned with the owning type invariant.
        primary_client_id: ClientId,
        /// Stores the size value for this data structure.
        ///
        /// The field is part of structured state exchanged across this module
        /// boundary and should remain aligned with the owning type invariant.
        size: Size,
        /// Stores the reply value for this data structure.
        ///
        /// The field is part of structured state exchanged across this module
        /// boundary and should remain aligned with the owning type invariant.
        reply: oneshot::Sender<Result<Vec<PaneResizeUpdate>>>,
    },
    /// Represents the Execute Terminal Command case for this enumeration.
    ///
    /// Callers use this variant to describe one explicit state or command path
    /// without relying on stringly typed status values.
    #[allow(
        dead_code,
        reason = "typed actor request retained for complete host service API"
    )]
    ExecuteTerminalCommand {
        /// Stores the primary client id value for this data structure.
        ///
        /// The field is part of structured state exchanged across this module
        /// boundary and should remain aligned with the owning type invariant.
        primary_client_id: ClientId,
        /// Stores the input value for this data structure.
        ///
        /// The field is part of structured state exchanged across this module
        /// boundary and should remain aligned with the owning type invariant.
        input: String,
        /// Stores the reply value for this data structure.
        ///
        /// The field is part of structured state exchanged across this module
        /// boundary and should remain aligned with the owning type invariant.
        reply: oneshot::Sender<Result<String>>,
    },
    /// Completed textual status sequence, returned only after exact-owner settlement.
    CompleteTerminalStatusCommand {
        /// Acceptance-owned sequence and command leases.
        work: Box<crate::runtime::RuntimeTerminalStatusWork>,
        /// Off-actor rendered response or bounded worker failure.
        result: Result<String>,
        /// Original textual caller, never an overlay delivery capability.
        reply: oneshot::Sender<Result<String>>,
    },
    /// Represents the Refresh Provider Info case for this enumeration.
    ///
    /// Callers use this variant to refresh cached provider metadata without
    /// routing through a terminal-command string.
    RefreshProviderInfo {
        /// Stores the reply value for this data structure.
        ///
        /// The field is part of structured state exchanged across this module
        /// boundary and should remain aligned with the owning type invariant.
        reply: oneshot::Sender<Result<String>>,
    },
    /// Applies provider catalog results after worker-owned HTTP completes.
    CompleteProviderInfoRefresh {
        /// Provider catalog worker outcome to install in actor-owned cache state.
        outcome: RuntimeProviderInfoRefreshOutcome,
        /// Original caller waiting for the rendered refresh report.
        reply: oneshot::Sender<Result<String>>,
    },
    /// Represents the Show Primary Display Overlay case for this enumeration.
    ///
    /// Callers use this variant to describe one explicit state or command path
    /// without relying on stringly typed status values.
    #[allow(
        dead_code,
        reason = "typed actor request retained for complete host service API"
    )]
    ShowPrimaryDisplayOverlay {
        /// Stores the lines value for this data structure.
        ///
        /// The field is part of structured state exchanged across this module
        /// boundary and should remain aligned with the owning type invariant.
        lines: Vec<String>,
        /// Stores the reply value for this data structure.
        ///
        /// The field is part of structured state exchanged across this module
        /// boundary and should remain aligned with the owning type invariant.
        reply: oneshot::Sender<Result<()>>,
    },
    /// Represents the Show Primary Error Overlay case for this enumeration.
    ///
    /// Callers use this variant to describe one explicit state or command path
    /// without relying on stringly typed status values.
    ShowPrimaryErrorOverlay {
        /// Stores the lines value for this data structure.
        ///
        /// The field is part of structured state exchanged across this module
        /// boundary and should remain aligned with the owning type invariant.
        lines: Vec<String>,
        /// Stores the reply value for this data structure.
        ///
        /// The field is part of structured state exchanged across this module
        /// boundary and should remain aligned with the owning type invariant.
        reply: oneshot::Sender<Result<()>>,
    },
    /// Represents the Execute Agent Shell Command case for this enumeration.
    ///
    /// Callers use this variant to describe one explicit state or command path
    /// without relying on stringly typed status values.
    #[allow(
        dead_code,
        reason = "typed actor request retained for complete host service API"
    )]
    ExecuteAgentShellCommand {
        /// Stores the primary client id value for this data structure.
        ///
        /// The field is part of structured state exchanged across this module
        /// boundary and should remain aligned with the owning type invariant.
        primary_client_id: ClientId,
        /// Stores the input value for this data structure.
        ///
        /// The field is part of structured state exchanged across this module
        /// boundary and should remain aligned with the owning type invariant.
        input: String,
        /// Stores the reply value for this data structure.
        ///
        /// The field is part of structured state exchanged across this module
        /// boundary and should remain aligned with the owning type invariant.
        reply: oneshot::Sender<Result<String>>,
    },
    /// Applies MCP discovery before completing an actor-owned `/list-mcp` command.
    CompleteAgentShellMcpDiscovery {
        /// Primary client that submitted the command.
        primary_client_id: ClientId,
        /// Original shell command input.
        input: String,
        /// MCP-only discovery result returned by the worker.
        preparation: RuntimeAgentProviderPreparationOutcome,
        /// Original caller waiting for the command response.
        reply: oneshot::Sender<Result<String>>,
    },
    /// Applies provider catalog results before completing a shell refresh command.
    CompleteAgentShellProviderInfoRefresh {
        /// Primary client that submitted the command.
        primary_client_id: ClientId,
        /// Original shell command input.
        input: String,
        /// Provider catalog worker outcome.
        outcome: RuntimeProviderInfoRefreshOutcome,
        /// Original caller waiting for the command response.
        reply: oneshot::Sender<Result<String>>,
    },
    /// Applies a provider refresh submitted through an interactive prompt.
    CompleteAgentPromptProviderInfoRefresh {
        /// Prompt submission captured before worker-owned provider I/O.
        refresh: RuntimeAgentPromptProviderInfoRefresh,
        /// Provider catalog worker outcome.
        outcome: RuntimeProviderInfoRefreshOutcome,
    },
    /// Checks prepared overlay policy before admitting hooks and history.
    CompleteAgentPromptOverlayPreparation {
        dispatch: Box<crate::runtime::RuntimeAgentPromptOverlayDispatch>,
        outcome: Box<Result<crate::runtime::RuntimePreparedPromptOverlay>>,
        /// Time inside the blocking closure, absent if it failed to return.
        worker_elapsed_ms: Option<u64>,
    },
    /// Commits one interactive prompt after worker-owned transcript preparation.
    CompleteAgentPromptHistoryPreparation {
        /// Actor-captured prompt identity and immutable history work.
        dispatch: crate::runtime::RuntimeAgentPromptHistoryDispatch,
        /// Canonical history epoch prepared without accessing live actor state.
        history: Result<crate::runtime::RuntimeAgentTranscriptContext>,
        /// Execution time inside the blocking closure, absent if no timing returned.
        worker_elapsed_ms: Option<u64>,
    },
    /// Starts the pinned internal reuse iteration after its original source read.
    CompleteLoopContinuationSource {
        /// Exact internal controller/predecessor claim and physical source owner.
        work: crate::runtime::LoopSourceWork,
        /// Opaque result from that original source worker.
        result: Box<Result<crate::runtime::LoopSourceRead>>,
    },
    /// Adopts exact manual compaction source work without replaying command input.
    CompleteManualCompactionPreparation {
        /// Captured preparation identity and finite worker ownership.
        work: crate::runtime::RuntimeManualCompactionPreparation,
        /// Worker-decoded durable source and captured history projection.
        result: Box<Result<crate::runtime::RuntimeAgentTranscriptSnapshot>>,
    },
    /// Adopts immutable compactor request rendering under its original owner.
    CompleteManualCompactionRequest {
        /// Frozen request inputs retaining finite preparation capacity.
        work: Box<crate::runtime::RuntimeManualCompactionRequestWork>,
        /// Existing compactor task built without live runtime access.
        result: Box<Result<crate::runtime::RuntimeAgentCompactionTask>>,
    },
    /// Admits checked chronology retained before terminal turn cleanup.
    CompleteBookkeepingCandidate {
        /// Exact candidate generation and captured conversation history owner.
        work: crate::runtime::RuntimeBookkeepingCandidateWork,
        /// Worker-checked turn rows and next store sequence.
        history: Result<(Vec<mez_agent::TranscriptEntry>, u64)>,
    },
    /// Represents the Pending Agent Provider Tasks case for this enumeration.
    ///
    /// Callers use this variant to describe one explicit state or command path
    /// without relying on stringly typed status values.
    #[allow(
        dead_code,
        reason = "typed actor request retained for complete host service API"
    )]
    PendingAgentProviderTasks {
        /// Stores the reply value for this data structure.
        ///
        /// The field is part of structured state exchanged across this module
        /// boundary and should remain aligned with the owning type invariant.
        reply: oneshot::Sender<Result<Vec<RuntimeAgentProviderTask>>>,
    },
    /// Checks whether a turn is still live before a provider worker keeps
    /// allocating provider response state for it.
    AgentTurnIsRunning {
        /// Stores the turn id value for this data structure.
        ///
        /// The field is part of structured state exchanged across this module
        /// boundary and should remain aligned with the owning type invariant.
        turn_id: String,
        /// Stores the reply value for this data structure.
        ///
        /// The field is part of structured state exchanged across this module
        /// boundary and should remain aligned with the owning type invariant.
        reply: oneshot::Sender<Result<bool>>,
    },
    /// Inspect the exact original unissued pane slot without advancing it.
    #[cfg(test)]
    RetainsPaneActionForTests {
        turn_id: String,
        pane_id: String,
        expected: Box<mez_agent::AgentTurnExecution>,
        reply: oneshot::Sender<bool>,
    },
    /// Reads the full retained normal-screen history of one presented pane.
    #[cfg(test)]
    PaneScreenTextForTests {
        pane_id: String,
        reply: oneshot::Sender<String>,
    },
    /// Captures a bounded root-policy read without doing actor filesystem I/O.
    PrepareBudgetActivityRead {
        turn_id: String,
        reply: oneshot::Sender<crate::runtime::RuntimeBudgetActivityPreparation>,
    },
    #[cfg(test)]
    BudgetActivityHasOnlyNumericHoldForTests {
        turn_id: String,
        reply: oneshot::Sender<bool>,
    },
    #[cfg(test)]
    SweepParkedProviderBudgetActivityForTests {
        member: crate::storage::token_usage::budget::membership::BudgetMembership,
        reply: oneshot::Sender<bool>,
    },
    #[cfg(test)]
    BudgetActivityObservedLimitsForTests {
        turn_id: String,
        reply: oneshot::Sender<Option<mez_agent::token_budget::BudgetLimits>>,
    },
    #[cfg(test)]
    NativeShellJoinPendingForTests {
        root: (String, String),
        reply: oneshot::Sender<bool>,
    },
    #[cfg(test)]
    BudgetCapabilityLiftEvidenceForTests {
        turn_id: String,
        reply: oneshot::Sender<(bool, bool)>,
    },
    #[cfg(test)]
    BudgetTurnDeadlineForTests {
        turn_id: String,
        reply: oneshot::Sender<Option<u64>>,
    },
    #[cfg(test)]
    ProviderTurnStateAndOwnershipForTests {
        turn_id: String,
        reply: oneshot::Sender<(Option<mez_agent::AgentTurnState>, (bool, bool))>,
    },
    #[cfg(test)]
    SchedulerReacquiringForTests {
        turn_id: String,
        reply: oneshot::Sender<bool>,
    },
    #[cfg(test)]
    ExternalPublicationHeldForTests {
        key: (String, String, String),
        reply: oneshot::Sender<bool>,
    },
    #[cfg(test)]
    QueuedProviderTurnsForTests { reply: oneshot::Sender<Vec<String>> },
    /// One paced observation of an existing budget-held provider source.
    PrepareHeldProviderBudgetActivity {
        reply: oneshot::Sender<Option<Box<crate::runtime::RuntimeBudgetActivityWork>>>,
    },
    /// One generated probe for a retained pane action, not a provider offer.
    PrepareBudgetActionReadiness {
        reply: oneshot::Sender<Option<Box<crate::runtime::RuntimeBudgetNativeClaimWork>>>,
    },
    FinishBudgetActionReadiness {
        claim: Box<crate::runtime::RuntimeBudgetNativeClaim>,
        reply: oneshot::Sender<Result<()>>,
    },
    #[cfg(test)]
    FillBudgetReadinessTimerLaneForTests { reply: oneshot::Sender<()> },
    #[cfg(test)]
    ReplaceBudgetReadinessCommandForTests {
        turn_id: String,
        command: String,
        reply: oneshot::Sender<String>,
    },
    #[cfg(test)]
    RedispatchStoredShellForTests {
        turn_id: String,
        reply: oneshot::Sender<Result<bool>>,
    },
    /// Fixture-only binding loss; does not clear the original pending phase.
    #[cfg(test)]
    ReplacePersistenceBindingForTests {
        pane: String,
        conversation: String,
        reply: oneshot::Sender<Result<()>>,
    },
    /// Adopts only the original live read; never grants an effect.
    ApplyBudgetActivityRead {
        read: Box<crate::runtime::RuntimeBudgetActivityRead>,
        wake_provider: bool,
        reply: oneshot::Sender<Result<bool>>,
    },
    /// Deny-only policy hint; actual authorization remains writer-ordered.
    NoticeBudgetPolicyChange {
        notice: crate::runtime::RuntimeBudgetPolicyNotice,
        reply: oneshot::Sender<Result<()>>,
    },
    #[cfg(test)]
    DeferBudgetPersistenceReofferForTests {
        turn_id: String,
        reply: oneshot::Sender<()>,
    },
    /// Retains a joined reader failure under its exact original allocation/token.
    FailBudgetActivityRead {
        failure: crate::runtime::RuntimeBudgetActivityFailure,
        reply: oneshot::Sender<bool>,
    },
    /// Captures one exact native offer without doing actor storage I/O.
    PrepareBudgetPersistenceClaim {
        work: Box<crate::runtime::RuntimeAgentProviderPersistenceWork>,
        reply: oneshot::Sender<crate::runtime::RuntimeBudgetNativeClaimPreparation>,
    },
    /// Returns only the original retained work after sealed writer admission.
    FinishBudgetPersistenceClaim {
        claim: Box<crate::runtime::RuntimeBudgetNativeClaim>,
        reply: oneshot::Sender<Result<Option<BudgetPersistenceDispatch>>>,
    },
    /// Acknowledges exact publication while destructive custody stays with the writer.
    AdoptOrderedFork {
        turn: String,
        issuance: crate::runtime::RuntimeProviderPersistenceIssuance,
        child: Box<crate::runtime::RuntimePreparedOrderedFork>,
        result: Result<()>,
        reply: oneshot::Sender<crate::runtime::RuntimeOrderedForkDecision>,
    },
    /// Captures one exact native offer without doing actor storage I/O.
    PrepareBudgetNativeClaim {
        turn_id: String,
        action_id: String,
        reply: oneshot::Sender<crate::runtime::RuntimeBudgetNativeClaimPreparation>,
    },
    /// Transfers only a sealed writer-ordered claim, never a snapshot grant.
    FinishBudgetNativeClaim {
        claim: Box<crate::runtime::RuntimeBudgetNativeClaim>,
        reply: oneshot::Sender<Result<Option<crate::runtime::RuntimeNativeShellDispatch>>>,
    },
    /// Captures the original approved-external allocation, not transport state.
    PrepareBudgetExternalClaim {
        turn_id: String,
        action_id: String,
        reply: oneshot::Sender<Result<crate::runtime::RuntimeBudgetNativeClaimPreparation>>,
    },
    FinishBudgetExternalClaim {
        claim: Box<crate::runtime::RuntimeBudgetNativeClaim>,
        reply:
            oneshot::Sender<Result<Option<crate::runtime::RuntimeApprovedExternalActionDispatch>>>,
    },
    #[cfg(test)]
    DetachedExternalReceiptForTests {
        key: (String, String, String),
        root: (String, String),
        reply: oneshot::Sender<Option<(bool, bool)>>,
    },
    #[cfg(test)]
    BudgetMcpSchemaProbeForTests {
        turn: String,
        action: String,
        server: String,
        refresh: bool,
        reply: oneshot::Sender<Result<(bool, bool)>>,
    },
    /// Installs a real required-disabled audit fault or observes exact custody.
    #[cfg(test)]
    ProviderPersistenceAuditProbeForTests {
        expected: Box<crate::runtime::RuntimeAgentProviderPersistenceOutcome>,
        audit_path: Option<std::path::PathBuf>,
        reply: oneshot::Sender<bool>,
    },
    #[cfg(test)]
    InjectBudgetActivityFault {
        turn_id: String,
        panic_reader: bool,
        reply: oneshot::Sender<()>,
    },
    /// Read-only acceptance observation; not a production task or authority port.
    #[cfg(test)]
    BudgetTitleClaimIsQuiescent {
        conversation: String,
        reply: oneshot::Sender<Result<bool>>,
    },
    #[cfg(test)]
    BudgetRememberClaimIsQuiescent {
        pane: String,
        reply: oneshot::Sender<Result<bool>>,
    },
    #[cfg(test)]
    BudgetCompactionClaimIsQuiescent {
        pane: String,
        generation: u64,
        reply: oneshot::Sender<Result<bool>>,
    },
    /// Parks a positively nonwriting original auxiliary without inventing a turn.
    ParkBudgetAuxiliaryClaim {
        capture: crate::runtime::RuntimeBudgetHeldAttempt,
        waiter: std::sync::Weak<()>,
        reply: oneshot::Sender<Result<bool>>,
    },
    /// Revalidates the exact auxiliary claim before the original future resumes.
    ResumeBudgetAuxiliaryClaim {
        capture: crate::runtime::RuntimeBudgetHeldAttempt,
        reply: oneshot::Sender<Result<bool>>,
    },
    /// Orders a live held reconsideration; never authorizes transport or resume.
    SelectBudgetReconsideration {
        capture: crate::runtime::RuntimeBudgetHeldAttempt,
        future: std::sync::Weak<()>,
        window: std::sync::Weak<()>,
        reply: oneshot::Sender<Result<bool>>,
    },
    /// Describes older same-root ordering custody, without native authorization.
    BudgetInitialAdmissionContended {
        work: crate::runtime::RuntimeBudgetAttemptWork,
        reply: oneshot::Sender<Result<bool>>,
    },
    /// Parks the original positively held provider claim. False means bounded
    /// timer capacity is unavailable before any wait mutation, not success.
    ParkBudgetProviderClaim {
        agent_id: AgentId,
        turn_id: String,
        generation: u64,
        capture: crate::runtime::RuntimeBudgetProviderCapture,
        reply: oneshot::Sender<Result<bool>>,
    },
    /// Fairly reacquires the same claim and adopts its timer before true. False
    /// retains the original wait; neither result is native send authority.
    ReacquireBudgetProviderClaim {
        agent_id: AgentId,
        turn_id: String,
        generation: u64,
        capture: crate::runtime::RuntimeBudgetProviderCapture,
        reply: oneshot::Sender<Result<bool>>,
    },
    /// Checks an already issued compaction claim without claiming or dispatching
    /// new work. A stopped/replaced generation must not keep its producer alive.
    AgentCompactionClaimIsCurrent {
        /// Original pane, never the currently focused pane.
        pane_id: String,
        /// Exact issued task generation whose conversation must still match.
        task_generation: u64,
        /// Read-only liveness result; not authority to publish a summary.
        reply: oneshot::Sender<Result<bool>>,
    },
    /// Represents the Queue Provider Poll Timer If Needed case for this enumeration.
    ///
    /// Callers use this variant to describe one explicit state or command path
    /// without relying on stringly typed status values.
    QueueProviderPollTimerIfNeeded {
        /// Stores the generation value for this data structure.
        ///
        /// The field is part of structured state exchanged across this module
        /// boundary and should remain aligned with the owning type invariant.
        generation: u64,
        /// Stores the delay ms value for this data structure.
        ///
        /// The field is part of structured state exchanged across this module
        /// boundary and should remain aligned with the owning type invariant.
        delay_ms: u64,
        /// Stores the reply value for this data structure.
        ///
        /// The field is part of structured state exchanged across this module
        /// boundary and should remain aligned with the owning type invariant.
        reply: oneshot::Sender<Result<bool>>,
    },
    /// Returns immutable external preparation work before a provider task is claimed.
    ///
    /// Credential refresh and MCP discovery run outside the serialized actor.
    /// The later claim request applies the outcome and revalidates turn state.
    PrepareConfiguredAgentProviderTask {
        /// Agent identity to validate before preparing this dispatch.
        agent_id: AgentId,
        /// Exact turn whose pane determines native integration admission.
        turn_id: String,
        /// Returns admitted preparation inputs, or no work for a stale/deferred
        /// dispatch or a turn-local preparation failure already settled.
        reply: oneshot::Sender<Result<Option<RuntimeAgentProviderPreparationWork>>>,
    },
    /// Represents the Claim Configured Agent Provider Task case for this enumeration.
    ///
    /// Callers use this variant to describe one explicit state or command path
    /// without relying on stringly typed status values.
    ClaimConfiguredAgentProviderTask {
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
        /// External preparation outcome to apply before claiming the turn.
        preparation: RuntimeAgentProviderPreparationOutcome,
        /// Stores the reply value for this data structure.
        ///
        /// The field is part of structured state exchanged across this module
        /// boundary and should remain aligned with the owning type invariant.
        reply: oneshot::Sender<Result<Option<RuntimeAgentProviderDispatch>>>,
    },
    /// Installs a deterministic provider claim for actor-level regression tests.
    #[cfg(test)]
    RecordClaimedAgentProviderTaskForTests {
        /// Turn that owns the synthetic claim.
        turn_id: String,
        /// Exact claim generation to install.
        generation: u64,
        /// Reports whether the synthetic claim was installed.
        reply: oneshot::Sender<Result<()>>,
    },
    /// Claims one approved network or MCP action for execution outside the actor.
    ClaimApprovedExternalAction {
        /// Turn that owns the approved action.
        turn_id: String,
        /// Stable action identity within the turn.
        action_id: String,
        /// Returns immutable worker inputs when the queued action is claimable.
        reply: oneshot::Sender<Result<Option<RuntimeApprovedExternalActionDispatch>>>,
    },
    /// Claims one authorized native shell action for execution outside the actor.
    ClaimNativeShellAction {
        /// Turn that owns the action.
        turn_id: String,
        /// Stable action identity within the turn.
        action_id: String,
        /// Returns immutable worker input when the queued action is claimable.
        reply: oneshot::Sender<Result<Option<RuntimeNativeShellDispatch>>>,
    },
    /// Recovers original filesystem source custody for the sole provider driver.
    RecoverNativeFilesystemProducers {
        /// Actual registered allocations, or opaque original unclaimed tokens.
        reply: oneshot::Sender<
            Vec<(
                crate::runtime::RuntimeNativeFilesystemOffer,
                Option<crate::runtime::native_filesystem::NativeFilesystemProducer>,
            )>,
        >,
    },
    /// Installs filesystem dispatch in retained producer custody before replying.
    ClaimNativeFilesystemProducer {
        /// Shared registration retained before this claim can be polled.
        producer: crate::runtime::native_filesystem::NativeFilesystemProducer,
        /// Acceptance only; sole dispatch custody never crosses this reply.
        reply: oneshot::Sender<Result<crate::runtime::RuntimeBudgetFilesystemClaimPreparation>>,
    },
    /// Transfers a sealed writer claim into the original retained producer.
    FinishBudgetFilesystemClaim {
        producer: crate::runtime::native_filesystem::NativeFilesystemProducer,
        claim: Box<crate::runtime::RuntimeBudgetNativeClaim>,
        reply: oneshot::Sender<Result<bool>>,
    },
    /// Captures positive original no-dispatch provenance without issuing work.
    RefuseNativeFilesystemProducer {
        /// Actual enrolled root, already closed with no dispatch/worker.
        producer: crate::runtime::native_filesystem::NativeFilesystemProducer,
        /// Busy is pending; immutable refusal is not a joined outcome.
        reply: oneshot::Sender<
            Result<Option<crate::runtime::native_filesystem::NativeFilesystemRefusal>>,
        >,
    },
    /// Accepts exact canonical/storage no-dispatch handoff before replying.
    TransferRefusedNativeFilesystemProducer {
        /// Actual original allocation, not a same-label replacement.
        producer: crate::runtime::native_filesystem::NativeFilesystemProducer,
        /// Actual checked original storage/no-save gate.
        storage: crate::runtime::native_filesystem::NativeFilesystemArchiveSettlement,
        /// Cached historical acceptance, distinct from worker-joined transfer.
        reply: oneshot::Sender<
            Result<Option<crate::runtime::native_filesystem::NativeFilesystemRefusalTransfer>>,
        >,
    },
    /// Commits exact source/observed-producer transfer before replying.
    TransferNativeFilesystemProducer {
        /// Original root allocation, never a reconstructed equal attempt owner.
        producer: crate::runtime::native_filesystem::NativeFilesystemProducer,
        /// Actual original checked storage gate or explicit no-save policy.
        storage: crate::runtime::native_filesystem::NativeFilesystemArchiveSettlement,
        /// Historical ack retained before owner removal; lost replies may retry.
        reply: oneshot::Sender<
            Result<Option<crate::runtime::native_filesystem::NativeFilesystemTransfer>>,
        >,
    },
    /// Observes only original registered verifier evidence; no caller status.
    ObserveNativeFilesystemArchiveStorage {
        /// Original logical source, including stale source for error attribution.
        source: crate::runtime::native_filesystem::NativeFilesystemArchiveAcceptance,
        /// Actor-qualified storage observation; never producer-release authority.
        reply: oneshot::Sender<
            Result<crate::runtime::native_filesystem::NativeFilesystemArchiveObservation>,
        >,
    },
    /// Rechecks qualified original source/storage without executing I/O.
    ValidateNativeFilesystemArchiveSettlement {
        /// Opaque original observed gate, never reconstructible metadata.
        settlement: crate::runtime::native_filesystem::NativeFilesystemArchiveSettlement,
        /// Freshness only; the root retains custody independently.
        reply: oneshot::Sender<Result<bool>>,
    },
    /// Rechecks canonical source behind an opaque archive gate; no I/O/release.
    ValidateNativeFilesystemArchive {
        /// Actual original gate, never matching labels or a caller success bit.
        acceptance: crate::runtime::native_filesystem::NativeFilesystemArchiveAcceptance,
        /// Source freshness only; false leaves both original owners retained.
        reply: oneshot::Sender<Result<bool>>,
    },
    /// Observes exact original checked archive admission; never releases custody.
    PrepareNativeFilesystemArchive {
        /// Original actor attempt, not turn/action labels reconstructed by caller.
        attempt: crate::runtime::native_filesystem::NativeFilesystemAttempt,
        /// If joined, project the exact producer before preparing in this turn.
        producer: Option<crate::runtime::native_filesystem::NativeFilesystemProducer>,
        /// Pending is None; a retained audit failure cannot admit a source.
        reply: oneshot::Sender<
            Result<
                crate::runtime::native_filesystem::NativeFilesystemProjection<
                    Option<crate::runtime::native_filesystem::NativeFilesystemArchiveAcceptance>,
                >,
            >,
        >,
    },
    /// Best-effort cumulative post-commit display data; custody stays in producer.
    NativeFilesystemProgress {
        /// Opaque registered producer and original receipt allocations.
        delivery: crate::runtime::native_filesystem::NativeFilesystemProgress,
    },
    /// Resolves typed preparation grants for one original filesystem attempt.
    NativeFilesystemScopes {
        /// Opaque exact actor allocation and attempt identity.
        attempt: crate::runtime::native_filesystem::NativeFilesystemAttempt,
        /// Original semantic identity, shared without per-request patch copies.
        identity: std::sync::Arc<mez_agent::native_action::NativeCommitIdentity>,
        /// Bounded preparation phase, never an implicit publication grant.
        phase: mez_agent::native_action::NativePatchPhase,
        /// Exact authored touched path, checked against accepted semantics.
        path: String,
        /// Current clipped preparation scopes only.
        reply: oneshot::Sender<Result<mez_agent::permissions::PathScopes>>,
    },
    /// Admits an exact filesystem endpoint with a short actor-owned write lease.
    NativeFilesystemCommit {
        /// Exact actor attempt, not reconstructed public labels.
        attempt: crate::runtime::native_filesystem::NativeFilesystemAttempt,
        /// Original accepted semantic generation and patch identity.
        identity: std::sync::Arc<mez_agent::native_action::NativeCommitIdentity>,
        /// Bounded proposal shared with the actual worker capture.
        proposal: std::sync::Arc<crate::runtime::native_filesystem::NativePatchCommitProposal>,
        /// Noncloneable admission; dropped delivery releases its guard.
        reply: oneshot::Sender<Result<crate::runtime::native_filesystem::NativePatchCommitLease>>,
    },
    /// Retains original raw filesystem evidence, without canonical acknowledgement.
    #[cfg(test)]
    RetainNativeFilesystemOutcome {
        /// Original opaque attempt whose evidence must survive presentation.
        attempt: crate::runtime::native_filesystem::NativeFilesystemAttempt,
        /// Original immutable producer outcome; never reconstructed on retry.
        outcome: std::sync::Arc<crate::runtime::native_filesystem::NativePatchWorkerOutcome>,
        /// Raw custody acknowledgement only, not durable or worker-join proof.
        reply: oneshot::Sender<Result<bool>>,
    },
    /// Projects original filesystem facts into canonical execution/context only.
    ProjectNativeFilesystemCompletion {
        /// Exact raw-owning opaque actor attempt.
        attempt: crate::runtime::native_filesystem::NativeFilesystemAttempt,
        /// Actual joined allocation, if the caller is observing a producer.
        producer: Option<crate::runtime::native_filesystem::NativeFilesystemProducer>,
        /// Projection or retained failure, never archive/durable transfer.
        reply:
            oneshot::Sender<Result<crate::runtime::native_filesystem::NativeFilesystemProjection>>,
    },
    /// Applies one approved external-action worker result inside the actor.
    CompleteApprovedExternalAction {
        /// Worker result, including any MCP transport returning to actor ownership.
        outcome: RuntimeApprovedExternalActionOutcome,
        /// Reports application or exact retained refusal, not a durable ACK.
        reply: oneshot::Sender<Result<ExternalActionCompletion>>,
    },
    /// Delivers the original budget exchange after the host observes its join.
    CompleteJoinedBudgetExternalAction {
        key: (String, String, String),
        custody: crate::runtime::RuntimeExternalBudgetCustody,
        /// The reducer has returned; this is not a transcript admission or append ACK.
        adopted: oneshot::Sender<()>,
        reply: oneshot::Sender<Result<ExternalActionCompletion>>,
    },
    /// Rechecks an original detached action after off-actor stdio cleanup.
    ObserveBudgetExternalStdioRetirement {
        key: (String, String, String),
        custody: crate::runtime::RuntimeExternalBudgetCustody,
        reply: oneshot::Sender<bool>,
    },
    /// Claims one queued deferred slash command for off-actor execution.
    ClaimAgentCommandWork {
        /// Primary client that submitted the command.
        primary_client_id: mez_core::ids::ClientId,
        /// Pane whose agent shell prompt submitted the command.
        pane_id: String,
        /// Canonical command name the disposition classifier deferred.
        command: String,
        /// Full prompt input including the command name and arguments.
        input: String,
        /// Actor-owned claim generation stamped when the command was dispatched.
        claim_generation: u64,
        /// Durable conversation that owns the command across reattachment.
        conversation_id: String,
        /// Claimed owned work, or `None` when the claim is stale or unusable.
        reply: oneshot::Sender<Result<Option<crate::runtime::RuntimeAgentCommandAsyncWork>>>,
    },
    /// Applies one settled deferred slash command outcome inside the actor.
    CompleteAgentCommandWork {
        /// Work item the outcome belongs to.
        work: Box<crate::runtime::RuntimeAgentCommandAsyncWork>,
        /// Worker outcome to apply.
        outcome: Box<crate::runtime::RuntimeAgentCommandAsyncOutcome>,
        /// Reports whether the actor applied the outcome instead of dropping it.
        reply: oneshot::Sender<Result<bool>>,
    },
    /// Claims one queued record-browser refresh for off-actor execution.
    ClaimRecordBrowserRefresh {
        /// Overlay refresh key the claim was stamped for.
        refresh_key: String,
        /// Actor-owned refresh generation stamped when the refresh was claimed.
        generation: u64,
        /// Claimed owned work, or `None` when the claim is stale or unusable.
        reply: oneshot::Sender<Result<Option<crate::runtime::RuntimeRecordBrowserRefreshWork>>>,
    },
    /// Applies one settled record-browser refresh inside the actor.
    CompleteRecordBrowserRefresh {
        /// Work item the outcome belongs to.
        work: Box<crate::runtime::RuntimeRecordBrowserRefreshWork>,
        /// Worker outcome to apply.
        outcome: Box<crate::runtime::RuntimeRecordBrowserRefreshOutcome>,
        /// Reports whether the actor installed the rebuilt page.
        reply: oneshot::Sender<Result<bool>>,
    },
    /// Captures membership work for an exact existing auxiliary descriptor.
    PrepareAuxiliaryBudget {
        source: crate::runtime::RuntimeBudgetAuxiliarySource,
        reply: oneshot::Sender<Result<Option<RuntimeAgentProviderPreparationWork>>>,
    },
    /// Claims a queued model-backed conversation compaction task.
    ClaimAgentCompactionTask {
        /// Pane whose queued compaction should be claimed.
        pane_id: String,
        /// Exact task generation requested by the dispatch side effect.
        task_generation: u64,
        /// Original worker result, applied before any provider construction.
        budget_preparation: Result<Option<RuntimeAgentProviderPreparationOutcome>>,
        /// Stores the reply value for this data structure.
        ///
        /// The field is part of structured state exchanged across this module
        /// boundary and should remain aligned with the owning type invariant.
        reply: oneshot::Sender<Result<Option<RuntimeAgentCompactionDispatch>>>,
    },
    /// Claims a queued model-backed durable memory task.
    ClaimAgentRememberTask {
        /// Pane whose queued memory generation should be claimed.
        pane_id: String,
        /// Existing observation identity captured by the dispatch descriptor.
        observation_id: String,
        /// Original worker result, applied before any provider construction.
        budget_preparation: Result<Option<RuntimeAgentProviderPreparationOutcome>>,
        /// Stores the reply value for this data structure.
        ///
        /// The field is part of structured state exchanged across this module
        /// boundary and should remain aligned with the owning type invariant.
        reply: oneshot::Sender<Result<Option<RuntimeAgentRememberDispatch>>>,
    },
    /// Claims a queued turn-less generated session-title task.
    ClaimAgentSessionTitleTask {
        /// Conversation whose queued title generation should be claimed.
        conversation_id: String,
        /// Exact pending dispatch offered to this worker.
        dispatch_id: String,
        /// Original worker result, applied before any provider construction.
        budget_preparation: Result<Option<RuntimeAgentProviderPreparationOutcome>>,
        /// Stores the reply value for this data structure.
        ///
        /// The field is part of structured state exchanged across this module
        /// boundary and should remain aligned with the owning type invariant.
        reply: oneshot::Sender<Result<Option<RuntimeAgentSessionTitleDispatch>>>,
    },
    /// Captures immutable cumulative streaming-say projection work.
    TakeStreamingSayProjectionWork {
        /// Pane whose newest cumulative source should be projected.
        pane_id: String,
        /// Provider turn that owns the source-backed presentation.
        turn_id: String,
        /// Returns generation-stamped worker input when projection is ready.
        reply: oneshot::Sender<Result<Option<crate::runtime::RuntimeStreamingSayProjectionWork>>>,
    },
    /// Captures the newest coalesced agent-presentation resize generation.
    TakeAgentPresentationResizeWork {
        /// Pane whose durable presentation should be rebuilt.
        pane_id: String,
        /// Returns immutable worker input without reading presentation history.
        reply: oneshot::Sender<Result<Option<crate::runtime::RuntimeAgentPresentationResizeWork>>>,
    },
    /// A pane expedites first settlement; None polls due recorded work.
    ClaimResizePresentationIndexRecovery {
        pane_id: Option<String>,
        reply: oneshot::Sender<Option<crate::runtime::PresentationIndexRecoveryClaim>>,
    },
    /// Adopts a positive result only against its original retained batch.
    AdoptResizePresentationIndexRecovery {
        completion: crate::runtime::PresentationIndexRecoveryCompletion,
        reply: oneshot::Sender<bool>,
    },
    /// Atomically installs one worker-rendered streaming generation.
    ApplyStreamingSayProjection {
        /// Generation-stamped atomic candidate returned by the worker.
        result: crate::runtime::RuntimeStreamingSayProjectionResult,
        /// Reports screen replacement/redraw, not acceptance: unchanged accepted
        /// and rejected candidates both return false.
        reply: oneshot::Sender<Result<bool>>,
    },
    /// Atomically installs one worker-rendered presentation resize generation.
    ApplyAgentPresentationResize {
        /// Generation-stamped canonical resize candidate returned by the worker.
        result: Box<crate::runtime::RuntimeAgentPresentationResizeResult>,
        /// Reports whether current actor-owned state accepted the candidate.
        reply: oneshot::Sender<Result<bool>>,
    },
    /// Represents the Submit Runtime Events case for this enumeration.
    ///
    /// Callers use this variant to describe one explicit state or command path
    /// without relying on stringly typed status values.
    SubmitRuntimeEvents {
        /// Stores the batch value for this data structure.
        ///
        /// The field is part of structured state exchanged across this module
        /// boundary and should remain aligned with the owning type invariant.
        batch: RuntimeEventBatch,
        /// The supervised reader may transfer a blocked follow-up to actor
        /// custody. Its reply then acknowledges adoption, not durability.
        release_reader_on_history_fence: bool,
        /// Stores the reply value for this data structure.
        ///
        /// The field is part of structured state exchanged across this module
        /// boundary and should remain aligned with the owning type invariant.
        reply: oneshot::Sender<Result<RuntimeEventIngressReport>>,
    },
    /// Represents the Drain Runtime Side Effects case for this enumeration.
    ///
    /// Callers use this variant to describe one explicit state or command path
    /// without relying on stringly typed status values.
    #[cfg(test)]
    DrainRuntimeSideEffects {
        /// Stores the limit value for this data structure.
        ///
        /// The field is part of structured state exchanged across this module
        /// boundary and should remain aligned with the owning type invariant.
        limit: usize,
        /// Stores the reply value for this data structure.
        ///
        /// The field is part of structured state exchanged across this module
        /// boundary and should remain aligned with the owning type invariant.
        reply: oneshot::Sender<Result<Vec<RuntimeSideEffect>>>,
    },
    /// Represents the Queue Runtime Side Effects case for this enumeration.
    ///
    /// Callers use this variant to describe one explicit state or command path
    /// without relying on stringly typed status values.
    QueueRuntimeSideEffects {
        /// Stores the side effects value for this data structure.
        ///
        /// The field is part of structured state exchanged across this module
        /// boundary and should remain aligned with the owning type invariant.
        side_effects: Vec<RuntimeSideEffect>,
        /// Stores the reply value for this data structure.
        ///
        /// The field is part of structured state exchanged across this module
        /// boundary and should remain aligned with the owning type invariant.
        reply: oneshot::Sender<Result<usize>>,
    },
    /// Reports the exact receipts attempted by one off-actor worker.
    CompleteTranscriptReceipts {
        /// Exact queued claims whose receipts were attempted in order.
        results: Vec<(u64, Result<TranscriptReceiptAcceptance>)>,
        /// Live dispatch shared by this worker's results. An empty reply
        /// continuation has no receipt authority and carries no token.
        dispatch: Option<std::sync::Arc<()>>,
        /// Dependency wait and blocking pool round-trip in milliseconds, once per worker.
        elapsed_ms: Option<(u64, u64)>,
        /// Producer acknowledgment held until all receipts are settled.
        reply: TranscriptReceiptReply,
    },
    /// Represents the Drain Agent Provider Dispatch Side Effects case for this enumeration.
    ///
    /// Callers use this variant to describe one explicit state or command path
    /// without relying on stringly typed status values.
    DrainAgentProviderDispatchSideEffects {
        /// Stores the limit value for this data structure.
        ///
        /// The field is part of structured state exchanged across this module
        /// boundary and should remain aligned with the owning type invariant.
        limit: usize,
        /// The driver stops the batch at an inference offer that can fence admission.
        for_driver: bool,
        /// Stores the reply value for this data structure.
        ///
        /// The field is part of structured state exchanged across this module
        /// boundary and should remain aligned with the owning type invariant.
        reply: oneshot::Sender<Result<Vec<RuntimeSideEffect>>>,
    },
    /// Drains deferred interactive command dispatches from their dedicated lane.
    DrainAgentCommandDispatchSideEffects {
        /// Maximum command dispatches to claim.
        limit: usize,
        /// Receives the bounded command dispatch batch.
        reply: oneshot::Sender<Result<Vec<RuntimeSideEffect>>>,
    },
    /// Represents the Drain Render Side Effects case for this enumeration.
    ///
    /// Callers use this variant to describe one explicit state or command path
    /// without relying on stringly typed status values.
    #[allow(
        dead_code,
        reason = "typed actor request retained for complete host service API"
    )]
    DrainRenderSideEffects {
        /// Stores the limit value for this data structure.
        ///
        /// The field is part of structured state exchanged across this module
        /// boundary and should remain aligned with the owning type invariant.
        limit: usize,
        /// Stores the reply value for this data structure.
        ///
        /// The field is part of structured state exchanged across this module
        /// boundary and should remain aligned with the owning type invariant.
        reply: oneshot::Sender<Result<Vec<RuntimeSideEffect>>>,
    },
    /// Represents the Drain Render Side Effects For Client case for this enumeration.
    ///
    /// Callers use this variant to describe one explicit state or command path
    /// without relying on stringly typed status values.
    DrainRenderSideEffectsForClient {
        /// Stores the client id value for this data structure.
        ///
        /// The field is part of structured state exchanged across this module
        /// boundary and should remain aligned with the owning type invariant.
        client_id: ClientId,
        /// Stores the limit value for this data structure.
        ///
        /// The field is part of structured state exchanged across this module
        /// boundary and should remain aligned with the owning type invariant.
        limit: usize,
        /// Stores the reply value for this data structure.
        ///
        /// The field is part of structured state exchanged across this module
        /// boundary and should remain aligned with the owning type invariant.
        reply: oneshot::Sender<Result<Vec<RuntimeSideEffect>>>,
    },
    /// Represents the Drain Client Output Flush Side Effects case for this enumeration.
    ///
    /// Callers use this variant to describe one explicit state or command path
    /// without relying on stringly typed status values.
    DrainClientOutputFlushSideEffects {
        /// Stores the client id value for this data structure.
        ///
        /// The field is part of structured state exchanged across this module
        /// boundary and should remain aligned with the owning type invariant.
        client_id: Option<ClientId>,
        /// Stores the limit value for this data structure.
        ///
        /// The field is part of structured state exchanged across this module
        /// boundary and should remain aligned with the owning type invariant.
        limit: usize,
        /// Stores the reply value for this data structure.
        ///
        /// The field is part of structured state exchanged across this module
        /// boundary and should remain aligned with the owning type invariant.
        reply: oneshot::Sender<Result<Vec<RuntimeSideEffect>>>,
    },
    /// Represents the Drain Timer Side Effects case for this enumeration.
    ///
    /// Callers use this variant to describe one explicit state or command path
    /// without relying on stringly typed status values.
    DrainTimerSideEffects {
        /// Stores the limit value for this data structure.
        ///
        /// The field is part of structured state exchanged across this module
        /// boundary and should remain aligned with the owning type invariant.
        limit: usize,
        /// Stores the reply value for this data structure.
        ///
        /// The field is part of structured state exchanged across this module
        /// boundary and should remain aligned with the owning type invariant.
        reply: oneshot::Sender<Result<Vec<RuntimeSideEffect>>>,
    },
    /// Represents the Drain Persistence Side Effects case for this enumeration.
    ///
    /// Callers use this variant to describe one explicit state or command path
    /// without relying on stringly typed status values.
    #[allow(
        dead_code,
        reason = "compatibility and test callers use the untagged drain"
    )]
    DrainPersistenceSideEffects {
        /// Stores the limit value for this data structure.
        ///
        /// The field is part of structured state exchanged across this module
        /// boundary and should remain aligned with the owning type invariant.
        limit: usize,
        /// Stores the reply value for this data structure.
        ///
        /// The field is part of structured state exchanged across this module
        /// boundary and should remain aligned with the owning type invariant.
        reply: oneshot::Sender<Result<Vec<RuntimeSideEffect>>>,
    },
    /// Observes the bounded queued prefix without consuming any writer authority.
    #[cfg(test)]
    InspectQueuedPersistenceForTests {
        limit: usize,
        reply: oneshot::Sender<Vec<RuntimeSideEffect>>,
    },
    /// Drains ordered persistence work with its exact transcript claim identity.
    #[cfg(test)]
    DrainPersistenceClaims {
        /// Maximum number of effects to claim.
        limit: usize,
        /// Claim IDs are present only for transcript appends.
        reply: oneshot::Sender<Result<Vec<super::super::actor::routes::PersistenceClaim>>>,
    },
    /// Production drain carrying one fresh physical witness per transcript attempt.
    DrainPersistenceAttempts {
        limit: usize,
        separate_bookkeeping: bool,
        parallel_append_only: bool,
        ordered_writer: bool,
        final_drain: bool,
        audit_batch_finished: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
        reply: oneshot::Sender<Result<super::super::actor::routes::PersistenceDrain>>,
    },
    /// Takes one dependency-free terminal read for the supervised reader.
    TakeProviderBookkeeping {
        reply: oneshot::Sender<Option<Box<crate::runtime::RuntimeAgentProviderPersistenceWork>>>,
    },
    /// Collects an exact optional cache receipt and reserves at most one
    /// physical mirror job, independently of essential persistence effects.
    PollObjectiveMirror {
        /// Shutdown collects receipts without starting more optional writes.
        allow_claim: bool,
        /// The job guard retains its physical reservation through completion.
        reply: oneshot::Sender<Option<crate::runtime::RuntimeObjectiveMirrorWork>>,
    },
    /// Test observer for recovery of unacknowledged transcript work.
    #[cfg(test)]
    RecoverClaimedTranscripts {
        /// Number of exact append effects returned to the ordered worker queue.
        reply: oneshot::Sender<Result<usize>>,
    },
    /// Restores original claims and schedules receipt retries without awaiting disk I/O.
    StartTranscriptWriter { reply: oneshot::Sender<Result<()>> },
    /// Represents the Drain Hook Side Effects case for this enumeration.
    ///
    /// Callers use this variant to describe one explicit state or command path
    /// without relying on stringly typed status values.
    #[cfg(test)]
    DrainHookSideEffects {
        /// Stores the limit value for this data structure.
        ///
        /// The field is part of structured state exchanged across this module
        /// boundary and should remain aligned with the owning type invariant.
        limit: usize,
        /// Stores the reply value for this data structure.
        ///
        /// The field is part of structured state exchanged across this module
        /// boundary and should remain aligned with the owning type invariant.
        reply: oneshot::Sender<Result<Vec<RuntimeSideEffect>>>,
    },
    /// Transfer one reserved program-hook offer to the dedicated worker.
    OfferProgramHook {
        /// A dropped unstarted offer cannot execute the hook.
        reply: oneshot::Sender<
            Result<Option<crate::host::async_runtime::actor::routes::ProgramHookOffer>>,
        >,
    },
    /// Validate the original retained prompt immediately before hook issuance.
    AuthorizeRetainedPromptHook {
        receipt: crate::runtime::HookCompletionReceipt,
        reply: oneshot::Sender<Result<Option<std::sync::Arc<std::sync::atomic::AtomicBool>>>>,
    },
    /// Return the bounded policy read to the actor that owns the hook offer.
    CompleteRetainedPromptHookAuthorization {
        receipt: crate::runtime::HookCompletionReceipt,
        observation: Box<Result<crate::runtime::RuntimePromptHistoryPolicyObservation>>,
        reply: oneshot::Sender<Result<Option<std::sync::Arc<std::sync::atomic::AtomicBool>>>>,
    },
    /// Requalify the original continuation after its outcome was audited.
    CompleteRetainedPromptHookContinuation {
        event: Box<crate::runtime::AsyncHookEvent>,
        observation: Box<Result<crate::runtime::RuntimePromptHistoryPolicyObservation>>,
    },
    /// Requalify the trust publication after its original audit joined.
    CompleteRetainedTrustObservation {
        pane: String,
        permit: std::sync::Arc<tokio::sync::OwnedSemaphorePermit>,
        receipt: crate::security::audit::AuditAppendReceipt,
        observation: Box<Result<crate::runtime::RuntimePromptHistoryPolicyObservation>>,
    },
    /// Drains bounded host-clipboard read requests for the external worker.
    DrainHostClipboardSideEffects {
        /// Maximum effects returned in one request.
        limit: usize,
        /// Completion channel for the drained effects.
        reply: oneshot::Sender<Result<Vec<RuntimeSideEffect>>>,
    },
    /// Drains command-backed status-pill refreshes for the external worker.
    DrainStatusPillSideEffects {
        /// Maximum effects returned in one request.
        limit: usize,
        /// Completion channel for the drained effects.
        reply: oneshot::Sender<Result<Vec<RuntimeSideEffect>>>,
    },
    /// Represents the Drain Pane Io Side Effects case for this enumeration.
    ///
    /// Callers use this variant to describe one explicit state or command path
    /// without relying on stringly typed status values.
    DrainPaneIoSideEffects {
        /// Stores the pane id value for this data structure.
        ///
        /// The field is part of structured state exchanged across this module
        /// boundary and should remain aligned with the owning type invariant.
        pane_id: String,
        /// Stores the limit value for this data structure.
        ///
        /// The field is part of structured state exchanged across this module
        /// boundary and should remain aligned with the owning type invariant.
        limit: usize,
        /// Stores the reply value for this data structure.
        ///
        /// The field is part of structured state exchanged across this module
        /// boundary and should remain aligned with the owning type invariant.
        reply: oneshot::Sender<Result<Vec<RuntimeSideEffect>>>,
    },
    /// Drains pane I/O effects for one exact adapter-owned process instance.
    DrainPaneProcessIoSideEffects {
        /// Exact process ownership lifetime whose effects may be drained.
        instance: PaneProcessInstance,
        /// Maximum effects returned in one request.
        limit: usize,
        /// Completion channel for the drained effects.
        reply: oneshot::Sender<Result<Vec<RuntimeSideEffect>>>,
    },
    /// Observes a clean native wait and PTY closure after the supervisor join.
    AcceptJoinedNativePaneRetirement {
        receipt: crate::host::async_runtime::pane_io::JoinedNativePaneRetirement,
        reply: oneshot::Sender<()>,
    },
    /// Consumes only cancellation for one marked exact-process delivery.
    TakeExactShellInputCancellation {
        /// Original worker target, including its generation.
        instance: PaneProcessInstance,
        /// Exact marked delivery being checked before a bounded write.
        marker: String,
        /// Whether the matching cancellation was taken.
        reply: oneshot::Sender<Result<bool>>,
    },
    /// Represents the Take Running Pane Processes For Async Owner case for this enumeration.
    ///
    /// Callers use this variant to describe one explicit state or command path
    /// without relying on stringly typed status values.
    TakeRunningPaneProcessesForAdapter {
        /// Stores the limit value for this data structure.
        ///
        /// The field is part of structured state exchanged across this module
        /// boundary and should remain aligned with the owning type invariant.
        limit: usize,
        /// Stores the reply value for this data structure.
        ///
        /// The field is part of structured state exchanged across this module
        /// boundary and should remain aligned with the owning type invariant.
        reply: oneshot::Sender<Result<Vec<(PaneProcessInstance, PaneProcess)>>>,
    },
    /// Represents the Shutdown case for this enumeration.
    ///
    /// Callers use this variant to describe one explicit state or command path
    /// without relying on stringly typed status values.
    Shutdown {
        /// Stores the reply value for this data structure.
        ///
        /// The field is part of structured state exchanged across this module
        /// boundary and should remain aligned with the owning type invariant.
        reply: oneshot::Sender<Result<RuntimeLifecycleState>>,
    },
}

impl AsyncRuntimeRequest {
    /// Maps request semantics to one bounded-fair actor scheduling lane.
    const fn scheduling_lane(&self) -> crate::host::async_runtime::AsyncRuntimeRequestLane {
        use crate::host::async_runtime::AsyncRuntimeRequestLane as Lane;

        match self {
            Self::Shutdown { .. } => Lane::Urgent,
            Self::Metrics { .. } | Self::RecordLatencyPhase { .. } => Lane::Maintenance,
            _ => match self.family() {
                crate::host::async_runtime::AsyncRuntimeRequestFamily::Terminal
                | crate::host::async_runtime::AsyncRuntimeRequestFamily::Control => {
                    Lane::Interactive
                }
                crate::host::async_runtime::AsyncRuntimeRequestFamily::Render
                | crate::host::async_runtime::AsyncRuntimeRequestFamily::SideEffect => {
                    Lane::Maintenance
                }
                crate::host::async_runtime::AsyncRuntimeRequestFamily::Lifecycle
                | crate::host::async_runtime::AsyncRuntimeRequestFamily::Message
                | crate::host::async_runtime::AsyncRuntimeRequestFamily::Provider
                | crate::host::async_runtime::AsyncRuntimeRequestFamily::Event => Lane::Normal,
            },
        }
    }

    /// Returns whether this command should observe its own actor latency.
    const fn records_actor_latency(&self) -> bool {
        !matches!(self, Self::Metrics { .. } | Self::RecordLatencyPhase { .. })
    }

    /// Maps every command to one fixed, allocation-free diagnostics family.
    pub(super) const fn family(&self) -> crate::host::async_runtime::AsyncRuntimeRequestFamily {
        use crate::host::async_runtime::AsyncRuntimeRequestFamily as Family;

        match self {
            Self::LifecycleState { .. }
            | Self::PowerInhibitionStatus { .. }
            | Self::Metrics { .. }
            | Self::Shutdown { .. } => Family::Lifecycle,
            // Phase observations retain their metric-family attribution while
            // scheduling independently as bounded maintenance work.
            Self::RecordLatencyPhase { .. } => Family::Lifecycle,
            Self::RenderClientView { .. }
            | Self::RenderClientFrame { .. }
            | Self::CaptureClientRenderWork { .. }
            | Self::CompleteClientRenderWork { .. }
            | Self::CaptureIrohClientRenderWork { .. }
            | Self::CompleteIrohClientRenderWork { .. }
            | Self::AcknowledgeZenFocusLabelPresentations { .. }
            | Self::RenderClientSideEffect { .. }
            | Self::EnsureClientRenderTimers { .. }
            | Self::TerminalClientLoopConfigSnapshot { .. } => Family::Render,
            #[cfg(target_os = "linux")]
            Self::CompleteCopilotClassicObservation { .. } => Family::Control,
            Self::SetHostRoutedIrohDiagnostics { .. }
            | Self::HandleControlInput { .. }
            | Self::HandleControlInputWithSnapshots { .. }
            | Self::CompleteStatusControlInput { .. }
            | Self::CompleteTerminalStatusCommand { .. }
            | Self::CompleteExternalEnrollmentInput { .. }
            | Self::CompleteExternalSourceEndInput { .. }
            | Self::CompleteExternalUsageInput { .. }
            | Self::CompleteExternalUsageBeginInput { .. }
            | Self::CompleteSnapshotControlInput { .. }
            | Self::CreateHostCheckpoint { .. } => Family::Control,
            #[cfg(test)]
            Self::EventWakeups { .. } | Self::AcknowledgeMessageFanout { .. } => Family::Message,
            Self::HandleMessageInput { .. }
            | Self::RetireMessageConnection { .. }
            | Self::MessageFanoutReadyFor { .. }
            | Self::EventWakeupsForClient { .. }
            | Self::RegisterClientClipboardRoute { .. }
            | Self::UnregisterClientClipboardRoute { .. }
            | Self::TakeClientClipboardWrite { .. }
            | Self::ConsumeUnixEventBinding { .. } => Family::Message,
            #[cfg(test)]
            Self::EnqueueClientClipboardWrite { .. } => Family::Message,
            #[cfg(test)]
            Self::WriteInputToPane { .. }
            | Self::ManagedShellLifecycleState { .. }
            | Self::PaneCertificationSnapshot { .. }
            | Self::ManagedShellProcessScreenText { .. }
            | Self::ManagedZshAdmissionReady { .. } => Family::Terminal,
            Self::CompleteTerminalLayout { .. }
            | Self::CompleteTerminalLayoutReply { .. }
            | Self::ApplyAttachedTerminalStep { .. }
            | Self::ResizeAttachedPrimaryTerminal { .. }
            | Self::ExecuteTerminalCommand { .. }
            | Self::ShowPrimaryDisplayOverlay { .. }
            | Self::ShowPrimaryErrorOverlay { .. }
            | Self::AcceptJoinedNativePaneRetirement { .. }
            | Self::TakeRunningPaneProcessesForAdapter { .. } => Family::Terminal,
            #[cfg(test)]
            Self::BudgetActivityHasOnlyNumericHoldForTests { .. }
            | Self::SweepParkedProviderBudgetActivityForTests { .. }
            | Self::BudgetActivityObservedLimitsForTests { .. }
            | Self::NativeShellJoinPendingForTests { .. }
            | Self::BudgetCapabilityLiftEvidenceForTests { .. }
            | Self::BudgetTurnDeadlineForTests { .. }
            | Self::ProviderTurnStateAndOwnershipForTests { .. }
            | Self::SchedulerReacquiringForTests { .. }
            | Self::ExternalPublicationHeldForTests { .. }
            | Self::QueuedProviderTurnsForTests { .. }
            | Self::DeferBudgetPersistenceReofferForTests { .. }
            | Self::FillBudgetReadinessTimerLaneForTests { .. }
            | Self::ReplaceBudgetReadinessCommandForTests { .. }
            | Self::RedispatchStoredShellForTests { .. }
            | Self::ReplacePersistenceBindingForTests { .. } => Family::Provider,
            Self::ApplyBudgetActivityRead { .. }
            | Self::PrepareHeldProviderBudgetActivity { .. }
            | Self::PrepareBudgetActionReadiness { .. }
            | Self::FinishBudgetActionReadiness { .. }
            | Self::RefreshProviderInfo { .. }
            | Self::CompleteProviderInfoRefresh { .. }
            | Self::ExecuteAgentShellCommand { .. }
            | Self::CompleteAgentShellMcpDiscovery { .. }
            | Self::CompleteAgentShellProviderInfoRefresh { .. }
            | Self::CompleteAgentPromptProviderInfoRefresh { .. }
            | Self::CompleteAgentPromptOverlayPreparation { .. }
            | Self::CompleteAgentPromptHistoryPreparation { .. }
            | Self::CompleteLoopContinuationSource { .. }
            | Self::CompleteManualCompactionPreparation { .. }
            | Self::CompleteManualCompactionRequest { .. }
            | Self::CompleteBookkeepingCandidate { .. }
            | Self::PendingAgentProviderTasks { .. }
            | Self::AgentTurnIsRunning { .. }
            | Self::NoticeBudgetPolicyChange { .. }
            | Self::PrepareBudgetActivityRead { .. }
            | Self::FailBudgetActivityRead { .. }
            | Self::PrepareBudgetPersistenceClaim { .. }
            | Self::FinishBudgetPersistenceClaim { .. }
            | Self::AdoptOrderedFork { .. }
            | Self::PrepareBudgetNativeClaim { .. }
            | Self::FinishBudgetNativeClaim { .. }
            | Self::PrepareBudgetExternalClaim { .. }
            | Self::FinishBudgetExternalClaim { .. }
            | Self::ParkBudgetAuxiliaryClaim { .. }
            | Self::ResumeBudgetAuxiliaryClaim { .. }
            | Self::SelectBudgetReconsideration { .. }
            | Self::BudgetInitialAdmissionContended { .. }
            | Self::ParkBudgetProviderClaim { .. }
            | Self::ReacquireBudgetProviderClaim { .. }
            | Self::AgentCompactionClaimIsCurrent { .. }
            | Self::QueueProviderPollTimerIfNeeded { .. }
            | Self::PrepareConfiguredAgentProviderTask { .. }
            | Self::PrepareAuxiliaryBudget { .. }
            | Self::ClaimConfiguredAgentProviderTask { .. }
            | Self::ClaimApprovedExternalAction { .. }
            | Self::ClaimNativeShellAction { .. }
            | Self::RecoverNativeFilesystemProducers { .. }
            | Self::ClaimNativeFilesystemProducer { .. }
            | Self::FinishBudgetFilesystemClaim { .. }
            | Self::RefuseNativeFilesystemProducer { .. }
            | Self::TransferRefusedNativeFilesystemProducer { .. }
            | Self::TransferNativeFilesystemProducer { .. }
            | Self::ObserveNativeFilesystemArchiveStorage { .. }
            | Self::ValidateNativeFilesystemArchiveSettlement { .. }
            | Self::ValidateNativeFilesystemArchive { .. }
            | Self::PrepareNativeFilesystemArchive { .. }
            | Self::NativeFilesystemProgress { .. }
            | Self::NativeFilesystemScopes { .. }
            | Self::NativeFilesystemCommit { .. }
            | Self::ProjectNativeFilesystemCompletion { .. }
            | Self::CompleteApprovedExternalAction { .. }
            | Self::CompleteJoinedBudgetExternalAction { .. }
            | Self::ObserveBudgetExternalStdioRetirement { .. }
            | Self::ClaimAgentCommandWork { .. }
            | Self::CompleteAgentCommandWork { .. }
            | Self::ClaimRecordBrowserRefresh { .. }
            | Self::CompleteRecordBrowserRefresh { .. }
            | Self::ClaimAgentCompactionTask { .. }
            | Self::ClaimAgentRememberTask { .. }
            | Self::ClaimAgentSessionTitleTask { .. }
            | Self::TakeStreamingSayProjectionWork { .. }
            | Self::TakeAgentPresentationResizeWork { .. }
            | Self::ClaimResizePresentationIndexRecovery { .. }
            | Self::AdoptResizePresentationIndexRecovery { .. }
            | Self::ApplyStreamingSayProjection { .. }
            | Self::ApplyAgentPresentationResize { .. } => Family::Provider,
            #[cfg(test)]
            Self::RetainNativeFilesystemOutcome { .. } => Family::Provider,
            #[cfg(test)]
            Self::PanicForTests { .. } => Family::Control,
            #[cfg(test)]
            Self::OwnsTranscriptClaimForTests { .. }
            | Self::QueueServiceTranscriptForTests { .. }
            | Self::InspectQueuedPersistenceForTests { .. }
            | Self::DrainPersistenceClaims { .. }
            | Self::RecoverClaimedTranscripts { .. }
            | Self::HasReadyTranscriptAppendForTests { .. } => Family::SideEffect,
            #[cfg(test)]
            Self::RecordClaimedAgentProviderTaskForTests { .. } => Family::Provider,
            #[cfg(test)]
            Self::BudgetTitleClaimIsQuiescent { .. } => Family::Provider,
            #[cfg(test)]
            Self::InjectBudgetActivityFault { .. } => Family::Provider,
            #[cfg(test)]
            Self::DetachedExternalReceiptForTests { .. } => Family::Provider,
            #[cfg(test)]
            Self::BudgetMcpSchemaProbeForTests { .. } => Family::Provider,
            #[cfg(test)]
            Self::RetainsPaneActionForTests { .. } => Family::Provider,
            #[cfg(test)]
            Self::PaneScreenTextForTests { .. } => Family::Terminal,
            #[cfg(test)]
            Self::ProviderPersistenceAuditProbeForTests { .. } => Family::Provider,
            #[cfg(test)]
            Self::BudgetRememberClaimIsQuiescent { .. } => Family::Provider,
            #[cfg(test)]
            Self::BudgetCompactionClaimIsQuiescent { .. } => Family::Provider,
            Self::SubmitRuntimeEvents { .. } => Family::Event,
            #[cfg(test)]
            Self::DrainRuntimeSideEffects { .. } | Self::DrainHookSideEffects { .. } => {
                Family::SideEffect
            }
            Self::QueueRuntimeSideEffects { .. }
            | Self::CompleteTranscriptReceipts { .. }
            | Self::DrainAgentProviderDispatchSideEffects { .. }
            | Self::DrainAgentCommandDispatchSideEffects { .. }
            | Self::DrainRenderSideEffects { .. }
            | Self::DrainRenderSideEffectsForClient { .. }
            | Self::DrainClientOutputFlushSideEffects { .. }
            | Self::DrainTimerSideEffects { .. }
            | Self::DrainPersistenceSideEffects { .. }
            | Self::DrainPersistenceAttempts { .. }
            | Self::TakeProviderBookkeeping { .. }
            | Self::PollObjectiveMirror { .. }
            | Self::StartTranscriptWriter { .. }
            | Self::OfferProgramHook { .. }
            | Self::AuthorizeRetainedPromptHook { .. }
            | Self::CompleteRetainedPromptHookAuthorization { .. }
            | Self::CompleteRetainedPromptHookContinuation { .. }
            | Self::CompleteRetainedTrustObservation { .. }
            | Self::DrainHostClipboardSideEffects { .. }
            | Self::DrainStatusPillSideEffects { .. }
            | Self::DrainPaneIoSideEffects { .. }
            | Self::DrainPaneProcessIoSideEffects { .. }
            | Self::TakeExactShellInputCancellation { .. } => Family::SideEffect,
        }
    }
}
