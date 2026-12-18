//! Async Runtime Config implementation.
//!
//! This module owns the async runtime config boundary for Mezzanine. It keeps related
//! state transitions and helper routines localized so neighboring modules
//! interact through typed APIs instead of duplicating subsystem details.

use super::actor::routes::RuntimeSideEffectRouter;
use super::actor_types::AsyncClientRenderToken;
use super::{
    AgentId, Arc, AsyncRuntimeRequestEnvelope, ClientId, ClientStatusLine, ControlConnectionState,
    DEFAULT_ASYNC_CONTROL_MAX_CONTENT_LENGTH, DEFAULT_ASYNC_EVENT_LIMIT_PER_CONNECTION,
    DEFAULT_ASYNC_RUNTIME_COMMAND_BUFFER, Duration, FanoutBatch, HashMap, HashSet,
    MessageConnection, MezError, Mutex, Notify, OwnedSemaphorePermit, PaneProcessInstance, Result,
    RuntimeEvent, RuntimeLifecycleState, RuntimeSessionService, RuntimeSideEffect, RuntimeTimerKey,
    Semaphore, TerminalClientLoopConfig, UnixListener, VecDeque, current_effective_uid, mpsc,
    watch,
};
use crate::storage::snapshot::SnapshotRepository;
use std::sync::atomic::{AtomicBool, Ordering};

// Async runtime, daemon, connection, and client configuration.

/// Actor-owned MMP connection lifetime and delivery wake state.
/// Exact raw owners remain actor-local and never derive from registration
/// shape. The notifier is the same allocation shared with session handles;
/// boxing this cohesive state keeps connection bookkeeping out of the actor's
/// inline footprint without adding a second heap owner or synchronization.
#[derive(Debug)]
pub(super) struct AsyncRuntimeMessageState {
    /// Socket-admitted identities not yet proven retired, including failures
    /// retained for critical final shutdown reporting.
    pub(super) raw_identities: HashSet<AgentId>,
    pub(super) leases: super::actor::delivery_lease::DeliveryLeases,
    /// Admission accounting belongs to the actor even without a disk root.
    pub(super) send_reader: Option<super::actor::message_custody::StoredSendBudgetReader>,
    pub(super) send_failure: Option<MezError>,
    pub(super) send_shutdown: Option<tokio::sync::oneshot::Sender<Result<RuntimeLifecycleState>>>,
    /// Shared signal for all message-delivery waiters; never replaced on hello.
    pub(super) delivery_notify: Arc<Notify>,
    /// Final cleanup evidence survives a dropped shutdown reply.
    pub(super) shutdown_result: Option<crate::Result<RuntimeLifecycleState>>,
    #[cfg(test)]
    pub(super) shutdown_storage_error: Option<MezError>,
}

/// Actor-owned cancellation cleanup emitted synchronously by transport leases.
#[derive(Debug)]
pub(super) enum ClientClipboardRouteCleanup {
    /// Generation-fenced clipboard route retirement.
    Clipboard {
        client_id: ClientId,
        generation: u64,
    },
    /// Exact attachment and X11 teardown, optionally acknowledged to its owner.
    Connection {
        connection: Box<ControlConnectionState>,
        route_result: Result<()>,
        reply: Option<tokio::sync::oneshot::Sender<Result<()>>>,
    },
}

/// Sole disconnect owner spanning routed initialization and control serving.
/// Drop transfers teardown synchronously to the actor cancellation queue.
#[derive(Debug)]
pub(crate) struct ControlConnectionCleanupLease {
    pub(super) cleanup_tx: mpsc::UnboundedSender<ClientClipboardRouteCleanup>,
    pub(super) connection: Option<Box<ControlConnectionState>>,
}

impl ControlConnectionCleanupLease {
    /// Transfers sole disconnect ownership away from the control-loop copy.
    /// X11 leases remain shared exact-route handles and deactivation is idempotent.
    pub(crate) fn own_disconnect(&self, connection: &mut ControlConnectionState) {
        let _ = connection.take_disconnect_client_id();
    }

    /// Sends teardown before awaiting bounded acknowledgement, so cancellation
    /// cannot lose the cleanup event. Errors never authorize replay or reattach.
    pub(crate) async fn close(mut self, timeout: Duration) -> Result<()> {
        let Some(mut connection) = self.connection.take() else {
            return Ok(());
        };
        let route_result = connection.deactivate_x11_route().map(|_| ());
        let (reply, response) = tokio::sync::oneshot::channel();
        self.cleanup_tx
            .send(ClientClipboardRouteCleanup::Connection {
                connection,
                route_result,
                reply: Some(reply),
            })
            .map_err(|_| MezError::invalid_state("attachment cleanup actor is unavailable"))?;
        tokio::time::timeout(timeout, response)
            .await
            .map_err(|_| MezError::invalid_state("attachment cleanup acknowledgement timed out"))?
            .map_err(|_| {
                MezError::invalid_state("attachment cleanup acknowledgement was dropped")
            })?
    }
}

impl Drop for ControlConnectionCleanupLease {
    fn drop(&mut self) {
        if let Some(mut connection) = self.connection.take() {
            let route_result = connection.deactivate_x11_route().map(|_| ());
            if self
                .cleanup_tx
                .send(ClientClipboardRouteCleanup::Connection {
                    connection,
                    route_result,
                    reply: None,
                })
                .is_err()
            {
                eprintln!("mez: attachment cleanup actor is unavailable");
            }
        }
    }
}

/// Exact clipboard-route ownership for one live Iroh event stream.
#[derive(Debug)]
pub(crate) struct ClientClipboardRouteLease {
    pub(super) handle: AsyncRuntimeSessionHandle,
    pub(super) client_id: ClientId,
    pub(super) generation: u64,
    pub(super) armed: bool,
}

/// Carries Async Runtime Actor Config state for this subsystem.
///
/// The type keeps related data explicit so callers can inspect and move
/// structured runtime state without parsing display text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AsyncRuntimeActorConfig {
    /// Stores the command buffer value for this data structure.
    ///
    /// The field is part of the structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub command_buffer: usize,
    /// Stores the side effect buffer value for this data structure.
    ///
    /// The field is part of structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub side_effect_buffer: usize,
}

/// Fixed bounded-fair lanes used independently of request-family metrics.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AsyncRuntimeRequestLane {
    /// Terminal lifecycle work that must preempt ordinary requests.
    Urgent,
    /// Direct terminal and control interaction.
    Interactive,
    /// Events, messaging, and provider state transitions.
    Normal,
    /// Rendering and best-effort diagnostic work.
    Maintenance,
}

impl Default for AsyncRuntimeActorConfig {
    /// Runs the default operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    fn default() -> Self {
        Self {
            command_buffer: DEFAULT_ASYNC_RUNTIME_COMMAND_BUFFER,
            side_effect_buffer: DEFAULT_ASYNC_RUNTIME_COMMAND_BUFFER,
        }
    }
}

/// Snapshot of async runtime actor counters used for migration diagnostics.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuntimeHistogramBucket {
    /// Inclusive upper bound represented by this bucket.
    pub upper_bound: u64,
    /// Number of observations recorded in this bucket.
    pub count: u64,
}
/// Bounded histogram used by async runtime metrics snapshots.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuntimeHistogram {
    /// Number of recorded observations.
    pub observations: u64,
    /// Sum of all recorded values.
    pub sum: u64,
    /// Minimum observed value.
    pub min: Option<u64>,
    /// Maximum observed value.
    pub max: Option<u64>,
    /// Fixed-width buckets that accumulate observations by upper bound.
    pub buckets: Vec<RuntimeHistogramBucket>,
}
impl Default for RuntimeHistogram {
    /// Builds the default bounded histogram buckets used by runtime metrics.
    fn default() -> Self {
        Self {
            observations: 0,
            sum: 0,
            min: None,
            max: None,
            buckets: [
                0,
                1,
                2,
                4,
                8,
                16,
                32,
                64,
                128,
                256,
                512,
                1024,
                4096,
                16384,
                u64::MAX,
            ]
            .into_iter()
            .map(|upper_bound| RuntimeHistogramBucket {
                upper_bound,
                count: 0,
            })
            .collect(),
        }
    }
}
impl RuntimeHistogram {
    /// Records one observation in the histogram using saturating arithmetic.
    pub fn record(&mut self, value: u64) {
        self.observations = self.observations.saturating_add(1);
        self.sum = self.sum.saturating_add(value);
        self.min = Some(self.min.map_or(value, |current| current.min(value)));
        self.max = Some(self.max.map_or(value, |current| current.max(value)));
        if let Some(bucket) = self
            .buckets
            .iter_mut()
            .find(|bucket| value <= bucket.upper_bound)
        {
            bucket.count = bucket.count.saturating_add(1);
        }
    }
}
/// Fixed, allocation-free actor request families used for latency attribution.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(usize)]
pub enum AsyncRuntimeRequestFamily {
    /// Lifecycle probes, metrics snapshots, and shutdown.
    Lifecycle,
    /// Client view, frame, and render-timer work.
    Render,
    /// Framed control dispatch and asynchronous control settlement.
    Control,
    /// Message ingress, fanout, acknowledgements, and event wakeups.
    Message,
    /// Attached-terminal mutation and terminal command work.
    Terminal,
    /// Provider, approval, compaction, and durable-memory work.
    Provider,
    /// Typed runtime event batch application.
    Event,
    /// Runtime side-effect queue and drain work.
    SideEffect,
}

impl AsyncRuntimeRequestFamily {
    /// Every request family in stable diagnostics order.
    pub const ALL: [Self; 8] = [
        Self::Lifecycle,
        Self::Render,
        Self::Control,
        Self::Message,
        Self::Terminal,
        Self::Provider,
        Self::Event,
        Self::SideEffect,
    ];

    /// Returns this fixed family index without allocating a label.
    const fn index(self) -> usize {
        self as usize
    }

    /// Returns the stable diagnostics label for this family.
    pub const fn name(self) -> &'static str {
        match self {
            Self::Lifecycle => "lifecycle",
            Self::Render => "render",
            Self::Control => "control",
            Self::Message => "message",
            Self::Terminal => "terminal",
            Self::Provider => "provider",
            Self::Event => "event",
            Self::SideEffect => "side_effect",
        }
    }
}

/// Queue-wait and handler-duration histograms for one actor request family.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AsyncRuntimeRequestLatency {
    /// Milliseconds from enqueue until the actor starts handling the request.
    pub queue_wait_ms: RuntimeHistogram,
    /// Milliseconds spent handling the request on the serialized actor.
    pub handler_duration_ms: RuntimeHistogram,
}

/// Fixed runtime phases used for bounded latency attribution.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(usize)]
pub enum AsyncRuntimeLatencyPhase {
    /// Applying one prioritized runtime event batch.
    EventBatchApply,
    /// Once-per-batch runtime reconciliation.
    EventReconciliation,
    /// Composing a rendered client view.
    RenderComposition,
    /// Encoding a composed view into styled presentation lines.
    RenderEncoding,
    /// Time until the first decoded provider progress chunk.
    ProviderTtfb,
    /// Time between decoded provider progress chunks.
    ProviderChunkInterval,
    /// Total provider worker execution time.
    ProviderTotal,
    /// One persistence operation or compatible audit batch.
    PersistenceOperation,
    /// One drained persistence worker batch.
    PersistenceBatch,
    /// One bounded attached-terminal output flush attempt.
    OutputFlush,
    /// Age of the current continuously non-empty side-effect queue generation.
    SideEffectQueueAge,
    /// Canonical prompt history preparation inside the blocking worker, excluding queue wait.
    PromptHistoryWorker,
    /// Actor application of a prompt history outcome, including refusal or stale retirement.
    PromptHistoryApply,
    /// Project overlay preparation inside the blocking worker, excluding queue wait.
    PromptOverlayWorker,
    /// Actor application of an overlay outcome, including freshness and submit checks.
    PromptOverlayApply,
    /// Receipt admission dispatch through completion of its dependency waits.
    TranscriptReceiptDependencyWait,
    /// Receipt admission blocking-pool submission through worker join.
    TranscriptReceiptBlocking,
}

impl AsyncRuntimeLatencyPhase {
    /// Every phase in stable diagnostics order.
    pub const ALL: [Self; 17] = [
        Self::EventBatchApply,
        Self::EventReconciliation,
        Self::RenderComposition,
        Self::RenderEncoding,
        Self::ProviderTtfb,
        Self::ProviderChunkInterval,
        Self::ProviderTotal,
        Self::PersistenceOperation,
        Self::PersistenceBatch,
        Self::OutputFlush,
        Self::SideEffectQueueAge,
        Self::PromptHistoryWorker,
        Self::PromptHistoryApply,
        Self::PromptOverlayWorker,
        Self::PromptOverlayApply,
        Self::TranscriptReceiptDependencyWait,
        Self::TranscriptReceiptBlocking,
    ];

    /// Returns this fixed phase index without allocating a label.
    const fn index(self) -> usize {
        self as usize
    }

    /// Returns the stable diagnostics label for this phase.
    pub const fn name(self) -> &'static str {
        match self {
            Self::EventBatchApply => "event_batch_apply_ms",
            Self::EventReconciliation => "event_reconciliation_ms",
            Self::RenderComposition => "render_composition_ms",
            Self::RenderEncoding => "render_encoding_ms",
            Self::ProviderTtfb => "provider_ttfb_ms",
            Self::ProviderChunkInterval => "provider_chunk_interval_ms",
            Self::ProviderTotal => "provider_total_ms",
            Self::PersistenceOperation => "persistence_operation_ms",
            Self::PersistenceBatch => "persistence_batch_ms",
            Self::OutputFlush => "output_flush_ms",
            Self::SideEffectQueueAge => "side_effect_queue_age_ms",
            Self::PromptHistoryWorker => "prompt_history_worker_ms",
            Self::PromptHistoryApply => "prompt_history_apply_ms",
            Self::PromptOverlayWorker => "prompt_overlay_worker_ms",
            Self::PromptOverlayApply => "prompt_overlay_apply_ms",
            Self::TranscriptReceiptDependencyWait => "transcript_receipt_dependency_wait_ms",
            Self::TranscriptReceiptBlocking => "transcript_receipt_blocking_ms",
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AsyncRuntimeActorMetrics {
    /// Bounded optional cache ownership and content-free degradation snapshot.
    pub objective_mirror: crate::runtime::RuntimeObjectiveMirrorStatus,
    /// Number of actor requests processed in serialized order.
    pub commands_processed: u64,
    /// Current envelopes buffered before fixed-lane admission.
    pub actor_ingress_queue_depth: usize,
    /// Age of the oldest locally admitted scheduler request in milliseconds.
    pub actor_oldest_local_queue_wait_ms: u64,
    /// Current urgent lifecycle request depth in the bounded actor scheduler.
    pub actor_urgent_queue_depth: usize,
    /// Current interactive terminal and control request depth in the bounded actor scheduler.
    pub actor_interactive_queue_depth: usize,
    /// Current normal state and event request depth in the bounded actor scheduler.
    pub actor_normal_queue_depth: usize,
    /// Current ready exact-process pane-output producer count in the normal lane.
    pub pane_output_ready_processes: usize,
    /// Maximum ready exact-process pane-output producer count observed since startup.
    pub pane_output_ready_processes_high_water: usize,
    /// Current render and worker-maintenance request depth in the bounded actor scheduler.
    pub actor_maintenance_queue_depth: usize,
    /// Number of normal requests forced through after an interactive burst.
    pub actor_normal_fairness_services: u64,
    /// Number of maintenance requests forced through after normal work progressed.
    pub actor_maintenance_fairness_services: u64,
    /// Number of direct actor requests for a rendered client view.
    pub render_client_view_requests: u64,
    /// Number of direct actor frame requests that included a rendered view.
    pub render_client_frame_requests: u64,
    /// Number of unchanged pane-output side effects suppressed before composition.
    pub render_compositions_skipped: u64,
    /// Number of `terminal/step` control requests observed by the actor.
    pub terminal_step_control_requests: u64,
    /// Number of `terminal/view` control requests observed by the actor.
    pub terminal_view_control_requests: u64,
    /// Number of typed runtime event batches accepted by the actor.
    pub runtime_event_batches: u64,
    /// Number of typed runtime events accepted by the actor.
    pub runtime_events_accepted: u64,
    /// Number of typed runtime events applied to mutable runtime state.
    pub runtime_events_applied: u64,
    /// Number of once-per-batch global reconciliation passes performed.
    pub runtime_event_reconciliation_passes: u64,
    /// Number of applied event batches that required only exact-client presentation work.
    pub runtime_event_global_reconciliation_skipped: u64,
    /// Histogram of accepted event counts per runtime event batch.
    pub runtime_event_batch_sizes: RuntimeHistogram,
    /// Number of runtime side effects queued by event application.
    pub runtime_side_effects_queued: u64,
    /// Number of runtime side effects drained by supervised workers.
    pub runtime_side_effects_drained: u64,
    /// Number of droppable repaint side effects dropped under queue pressure.
    pub runtime_side_effects_evicted: u64,
    /// Committed admissions that installed work while transient occupancy was
    /// above the configured lane capacity. Counted per admission call, after
    /// coalescing and eviction, not per queued effect or per event batch.
    pub runtime_side_effects_admitted_over_capacity: u64,
    /// Number of queued render invalidations dropped under queue pressure.
    pub render_client_side_effects_evicted: u64,
    /// Number of queued client-output flushes dropped under queue pressure.
    pub flush_client_output_side_effects_evicted: u64,
    /// Histogram of queued side-effect counts per enqueue pass.
    pub runtime_side_effect_enqueue_sizes: RuntimeHistogram,
    /// Histogram of drained side-effect counts per drain pass.
    pub runtime_side_effect_drain_sizes: RuntimeHistogram,
    /// Number of pane output chunks applied through typed runtime events.
    pub pane_output_chunks: u64,
    /// Number of pane output bytes applied through typed runtime events.
    pub pane_output_bytes: u64,
    /// Number of exact-process pane-output submissions selected by round-robin ingress.
    pub pane_output_round_robin_services: u64,
    /// Histogram of pane output chunk sizes in bytes.
    pub pane_output_chunk_bytes: RuntimeHistogram,
    /// Number of redundant render invalidations merged by render side-effect drains.
    pub render_invalidations_coalesced: u64,
    /// Number of runtime timer schedule side effects queued through the actor.
    pub runtime_timer_schedules_queued: u64,
    /// Number of runtime timer cancellation side effects queued through the actor.
    pub runtime_timer_cancellations_queued: u64,
    /// Number of generation-checked runtime timer events ignored as stale.
    pub runtime_timer_events_ignored: u64,
    /// Current side-effect queue depth.
    pub side_effect_queue_depth: usize,
    /// Age in milliseconds and content-free receipt state of the ordered persistence head.
    pub persistence_queue_head: Option<(u64, &'static str)>,
    /// Maximum side-effect queue depth observed since actor startup.
    pub side_effect_queue_high_water: usize,
    /// Histogram of sampled side-effect queue depths.
    pub side_effect_queue_depth_samples: RuntimeHistogram,
    /// Message-delivery notifications emitted by actor mutations.
    pub message_delivery_notifications: u64,
    /// Event-delivery notifications emitted by actor mutations.
    pub event_delivery_notifications: u64,
    /// Side-effect-delivery notifications emitted by actor mutations.
    pub side_effect_delivery_notifications: u64,
    /// Lifecycle-state notifications emitted by actor mutations.
    pub lifecycle_state_notifications: u64,
    /// Heap-owned fixed request-family latency histograms in stable enum order.
    ///
    /// Keeping this cold diagnostics payload behind one pointer prevents actor
    /// and daemon construction futures from inheriting the full histogram
    /// storage in their stack frames.
    request_latencies: Box<[AsyncRuntimeRequestLatency; 8]>,
    /// Heap-owned fixed runtime-phase latency histograms in stable enum order.
    ///
    /// Phase storage follows the same layout rule as request-family storage so
    /// cloning or moving actor metrics does not inflate async worker frames.
    phase_latencies: Box<[RuntimeHistogram; AsyncRuntimeLatencyPhase::ALL.len()]>,
}

impl AsyncRuntimeActorMetrics {
    /// Returns latency histograms for one fixed request family.
    pub fn request_latency(
        &self,
        family: AsyncRuntimeRequestFamily,
    ) -> &AsyncRuntimeRequestLatency {
        &self.request_latencies[family.index()]
    }

    /// Records one actor queue-wait and handler-duration observation.
    pub(crate) fn record_request_latency(
        &mut self,
        family: AsyncRuntimeRequestFamily,
        queue_wait_ms: u64,
        handler_duration_ms: u64,
    ) {
        let latency = &mut self.request_latencies[family.index()];
        latency.queue_wait_ms.record(queue_wait_ms);
        latency.handler_duration_ms.record(handler_duration_ms);
    }

    /// Returns the latency histogram for one fixed runtime phase.
    pub fn phase_latency(&self, phase: AsyncRuntimeLatencyPhase) -> &RuntimeHistogram {
        &self.phase_latencies[phase.index()]
    }

    /// Records one fixed runtime-phase latency observation.
    pub(crate) fn record_phase_latency(
        &mut self,
        phase: AsyncRuntimeLatencyPhase,
        elapsed_ms: u64,
    ) {
        self.phase_latencies[phase.index()].record(elapsed_ms);
    }

    /// Clears latency histograms while preserving counters and volume metrics.
    #[cfg(test)]
    pub fn reset_latency_histograms(&mut self) {
        *self.request_latencies = Default::default();
        *self.phase_latencies = Default::default();
    }
}

/// Adapter-owned desired and active runtime timer state.
///
/// The tracker centralizes timer generations without moving domain transition
/// decisions out of `RuntimeSessionService`. Tokio workers still execute the
/// emitted schedule and cancellation effects.
#[derive(Debug, Default)]
pub(super) struct RuntimeTimerTracker {
    pub(super) shell_transactions: HashSet<RuntimeTimerKey>,
    pub(super) resize_debounce: HashMap<String, RuntimeTimerKey>,
    pub(super) next_resize_debounce_generation: u64,
    pub(super) cursor_blink: HashMap<String, RuntimeTimerKey>,
    pub(super) status_refresh: HashMap<String, RuntimeTimerKey>,
    pub(super) provider_poll: Option<RuntimeTimerKey>,
    pub(super) peer_message_delivery: Option<RuntimeTimerKey>,
    pub(super) next_peer_message_delivery_generation: u64,
    pub(super) provider_retry: HashMap<String, RuntimeTimerKey>,
    /// One committed retry deadline per turn, retained until actual worker offer.
    /// Only the exact service reducer's TimerPending attempt may enroll here.
    pub(super) pending_provider_retry: HashMap<String, (RuntimeTimerKey, tokio::time::Instant)>,
    pub(super) provider_claim: HashMap<String, RuntimeTimerKey>,
    pub(super) next_provider_claim_generation: u64,
    pub(super) compaction_claim: HashSet<RuntimeTimerKey>,
    pub(super) compaction_retry: HashSet<RuntimeTimerKey>,
    /// One active allowance across a response's consecutive persistence phases.
    /// Only a positively unissued numeric hold excludes time; generations and
    /// timer reoffers cannot renew it. Terminal cancellation removes the owner.
    pub(super) provider_persistence:
        HashMap<String, super::actor::provider_persistence_deadline::PersistenceDeadline>,
    pub(super) pane_pipe_health: HashMap<String, RuntimeTimerKey>,
    pub(super) synchronized_output: HashMap<String, RuntimeTimerKey>,
    /// One not-yet-offered recovery deadline per actual synchronized pane epoch.
    /// Kept through queue admission so waiting cannot restart its clock.
    pub(super) pending_synchronized_output:
        HashMap<String, (RuntimeTimerKey, tokio::time::Instant)>,
    pub(super) next_pane_pipe_health_generation: u64,
    pub(super) idle_cleanup: Option<RuntimeTimerKey>,
    /// Highest admitted idle generation, including display-only recovery wakes.
    pub(super) last_idle_cleanup_generation: u64,
    pub(super) saved_session_retention: Option<RuntimeTimerKey>,
}

/// Heap-owned bounded queues and counters for fair actor request scheduling.
///
/// Keeping these queues behind one pointer prevents the serialized actor's
/// construction and polling futures from inheriting every lane allocation in
/// their stack frames.
#[derive(Debug, Default)]
pub(super) struct AsyncRuntimeRequestScheduler {
    /// Consecutive interactive requests handled since normal work last progressed.
    pub(super) interactive_request_burst: u8,
    /// Monotonic start of the current interactive burst.
    pub(super) interactive_request_burst_started_at: Option<std::time::Instant>,
    /// Consecutive normal requests handled since maintenance work last progressed.
    pub(super) normal_request_burst: u8,
    /// Monotonic start of the current normal burst.
    pub(super) normal_request_burst_started_at: Option<std::time::Instant>,
    /// Requests handled since the last cancellation-safe clipboard route cleanup.
    pub(super) requests_since_clipboard_cleanup: u8,
}

/// Lane-specific admission port governed by fixed configured reservations.
#[derive(Debug, Clone)]
pub(super) struct AsyncRuntimeRequestSender {
    pub(super) ingress: Arc<Mutex<AsyncRuntimeRequestIngress>>,
    pub(super) ingress_notify: Arc<Notify>,
    pub(super) closed: Arc<AtomicBool>,
    pub(super) urgent_admission: Arc<Semaphore>,
    pub(super) interactive_admission: Arc<Semaphore>,
    pub(super) normal_admission: Arc<Semaphore>,
    pub(super) maintenance_admission: Arc<Semaphore>,
}

impl AsyncRuntimeRequestSender {
    /// Closes every admission lane and wakes callers waiting for capacity.
    pub(super) fn close(&self) {
        {
            let mut ingress = self
                .ingress
                .lock()
                .expect("actor request ingress lock must not be poisoned");
            if self.closed.swap(true, Ordering::AcqRel) {
                return;
            }
            ingress.urgent_requests.clear();
            ingress.interactive_requests.clear();
            ingress.normal_requests.clear();
            ingress.normal_pane_output_requests.clear();
            ingress.normal_pane_output_ready.clear();
            ingress.maintenance_requests.clear();
        }
        self.urgent_admission.close();
        self.interactive_admission.close();
        self.normal_admission.close();
        self.maintenance_admission.close();
        self.ingress_notify.notify_waiters();
    }

    /// Admits one request to its FIFO lane within its configured reservation.
    pub(super) async fn send(&self, envelope: AsyncRuntimeRequestEnvelope) -> Result<()> {
        if self.closed.load(Ordering::Acquire) {
            return Err(MezError::invalid_state(
                "async runtime session actor is closed",
            ));
        }
        let admission = match envelope.lane {
            AsyncRuntimeRequestLane::Urgent => self.urgent_admission.clone(),
            AsyncRuntimeRequestLane::Interactive => self.interactive_admission.clone(),
            AsyncRuntimeRequestLane::Normal => self.normal_admission.clone(),
            AsyncRuntimeRequestLane::Maintenance => self.maintenance_admission.clone(),
        };
        let admission_permit = admission
            .acquire_owned()
            .await
            .map_err(|_| MezError::invalid_state("async runtime session actor is closed"))?;
        let mut ingress = self
            .ingress
            .lock()
            .expect("actor request ingress lock must not be poisoned");
        if self.closed.load(Ordering::Acquire) {
            return Err(MezError::invalid_state(
                "async runtime session actor is closed",
            ));
        }
        ingress.enqueue(AsyncRuntimeQueuedRequest {
            envelope,
            _admission_permit: admission_permit,
        });
        self.ingress_notify.notify_one();
        Ok(())
    }

    /// Best-effort admission for low-priority diagnostics.
    pub(super) fn try_send(&self, envelope: AsyncRuntimeRequestEnvelope) -> Result<()> {
        if self.closed.load(Ordering::Acquire) {
            return Err(MezError::invalid_state(
                "async runtime session actor is closed",
            ));
        }
        let admission = match envelope.lane {
            AsyncRuntimeRequestLane::Urgent => self.urgent_admission.clone(),
            AsyncRuntimeRequestLane::Interactive => self.interactive_admission.clone(),
            AsyncRuntimeRequestLane::Normal => self.normal_admission.clone(),
            AsyncRuntimeRequestLane::Maintenance => self.maintenance_admission.clone(),
        };
        let admission_permit = admission
            .try_acquire_owned()
            .map_err(|_| MezError::invalid_state("async runtime actor request buffer is full"))?;
        let mut ingress = self
            .ingress
            .lock()
            .expect("actor request ingress lock must not be poisoned");
        if self.closed.load(Ordering::Acquire) {
            return Err(MezError::invalid_state(
                "async runtime session actor is closed",
            ));
        }
        ingress.enqueue(AsyncRuntimeQueuedRequest {
            envelope,
            _admission_permit: admission_permit,
        });
        self.ingress_notify.notify_one();
        Ok(())
    }
}

/// Actor-owned lifetime guard that closes admission if its task is cancelled.
#[derive(Debug)]
pub(super) struct AsyncRuntimeRequestAdmissionGuard {
    sender: AsyncRuntimeRequestSender,
}

impl AsyncRuntimeRequestAdmissionGuard {
    /// Retains the admission sender for the actor task lifetime.
    pub(super) fn new(sender: AsyncRuntimeRequestSender) -> Self {
        Self { sender }
    }
}

impl Drop for AsyncRuntimeRequestAdmissionGuard {
    fn drop(&mut self) {
        self.sender.close();
    }
}

/// Heap-owned lane queues kept out of the actor polling future's stack frame.
#[derive(Debug, Default)]
pub(super) struct AsyncRuntimeRequestIngress {
    pub(super) urgent_requests: VecDeque<AsyncRuntimeQueuedRequest>,
    pub(super) interactive_requests: VecDeque<AsyncRuntimeQueuedRequest>,
    pub(super) normal_requests: VecDeque<AsyncRuntimeQueuedRequest>,
    /// Exact-process pane-output requests, retained FIFO per producer.
    pub(super) normal_pane_output_requests:
        HashMap<PaneProcessInstance, VecDeque<AsyncRuntimeQueuedRequest>>,
    /// Ready exact-process producers in round-robin dequeue order.
    pub(super) normal_pane_output_ready: VecDeque<PaneProcessInstance>,
    /// Largest ready exact-process producer set observed by this actor ingress.
    normal_pane_output_ready_high_water: usize,
    /// Whether the next mixed normal dequeue must service ordinary normal work.
    normal_pane_output_turn: bool,
    pub(super) maintenance_requests: VecDeque<AsyncRuntimeQueuedRequest>,
}

impl AsyncRuntimeRequestIngress {
    /// Appends one capacity-reserved request to its fixed FIFO lane.
    pub(super) fn enqueue(&mut self, request: AsyncRuntimeQueuedRequest) {
        if let Some(instance) = exact_pane_output_instance(&request.envelope) {
            let requests = self
                .normal_pane_output_requests
                .entry(instance.clone())
                .or_default();
            if requests.is_empty() {
                self.normal_pane_output_ready.push_back(instance);
                self.normal_pane_output_ready_high_water = self
                    .normal_pane_output_ready_high_water
                    .max(self.normal_pane_output_ready.len());
            }
            requests.push_back(request);
            return;
        }
        match request.envelope.lane {
            AsyncRuntimeRequestLane::Urgent => self.urgent_requests.push_back(request),
            AsyncRuntimeRequestLane::Interactive => self.interactive_requests.push_back(request),
            AsyncRuntimeRequestLane::Normal => self.normal_requests.push_back(request),
            AsyncRuntimeRequestLane::Maintenance => self.maintenance_requests.push_back(request),
        }
    }

    /// Returns whether any ordinary or exact-process pane-output normal work waits.
    pub(super) fn has_normal_requests(&self) -> bool {
        !self.normal_requests.is_empty() || !self.normal_pane_output_ready.is_empty()
    }

    /// Returns the total normal-lane request count across ordinary and keyed work.
    pub(super) fn normal_request_count(&self) -> usize {
        self.normal_requests.len().saturating_add(
            self.normal_pane_output_requests
                .values()
                .map(VecDeque::len)
                .sum::<usize>(),
        )
    }

    /// Returns the oldest ordinary or exact-process pane-output normal request.
    pub(super) fn oldest_normal_request(&self) -> Option<&AsyncRuntimeRequestEnvelope> {
        self.normal_requests
            .front()
            .into_iter()
            .chain(
                self.normal_pane_output_requests
                    .values()
                    .filter_map(VecDeque::front),
            )
            .map(|request| &request.envelope)
            .min_by_key(|request| request.enqueued_at)
    }

    /// Reports whether the next normal dequeue will service a pane-output producer.
    pub(super) fn next_normal_request_is_pane_output(&self) -> bool {
        !self.normal_pane_output_ready.is_empty()
            && (!self.normal_pane_output_turn || self.normal_requests.is_empty())
    }

    /// Removes one normal request, rotating exact pane-output producers fairly.
    pub(super) fn dequeue_normal_request(&mut self) -> Option<AsyncRuntimeQueuedRequest> {
        if self.normal_pane_output_turn && !self.normal_requests.is_empty() {
            self.normal_pane_output_turn = false;
            return self.normal_requests.pop_front();
        }
        let Some(instance) = self.normal_pane_output_ready.pop_front() else {
            return self.normal_requests.pop_front();
        };
        let requests = self
            .normal_pane_output_requests
            .get_mut(&instance)
            .expect("ready pane-output producer must retain its FIFO");
        let request = requests
            .pop_front()
            .expect("ready pane-output producer FIFO must not be empty");
        if requests.is_empty() {
            self.normal_pane_output_requests.remove(&instance);
        } else {
            self.normal_pane_output_ready.push_back(instance);
        }
        self.normal_pane_output_turn = !self.normal_requests.is_empty();
        Some(request)
    }

    /// Returns the number of exact-process producers currently awaiting service.
    pub(super) fn ready_pane_output_process_count(&self) -> usize {
        self.normal_pane_output_ready.len()
    }

    /// Returns the largest ready exact-process producer set observed by this ingress.
    pub(super) fn ready_pane_output_process_high_water(&self) -> usize {
        self.normal_pane_output_ready_high_water
    }
}

/// Returns the exact producer only for a single coalesced pane-output submission.
fn exact_pane_output_instance(
    envelope: &AsyncRuntimeRequestEnvelope,
) -> Option<PaneProcessInstance> {
    let crate::host::async_runtime::AsyncRuntimeRequest::SubmitRuntimeEvents { batch, .. } =
        &envelope.request
    else {
        return None;
    };
    let [
        RuntimeEvent::PaneProcess {
            instance,
            event: crate::runtime::PaneProcessEvent::Pane(crate::runtime::PaneEvent::Output { .. }),
        },
    ] = batch.events.as_slice()
    else {
        return None;
    };
    Some(instance.clone())
}

/// Queued request plus its lane reservation, released when the actor dequeues it.
#[derive(Debug)]
pub(super) struct AsyncRuntimeQueuedRequest {
    pub(super) envelope: AsyncRuntimeRequestEnvelope,
    pub(super) _admission_permit: OwnedSemaphorePermit,
}

/// Carries Async Runtime Session Actor state for this subsystem.
///
/// The type keeps related data explicit so callers can inspect and move
/// structured runtime state without parsing display text.
#[derive(Debug)]
pub struct AsyncRuntimeSessionActor {
    /// Stores the service value for this data structure.
    ///
    /// The field is part of the structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub(super) service: RuntimeSessionService,
    /// Stores the sender value for this data structure.
    ///
    /// The field is part of structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub(super) sender: Box<AsyncRuntimeRequestSender>,
    /// Closes admission if the actor task exits through cancellation or drop.
    #[allow(
        dead_code,
        reason = "the guard is intentionally retained for its Drop implementation"
    )]
    pub(super) request_admission_guard: AsyncRuntimeRequestAdmissionGuard,
    /// Heap-owned lane-local FIFO queues independently visible to the fair scheduler.
    pub(super) request_ingress: Arc<Mutex<AsyncRuntimeRequestIngress>>,
    /// Wakes the actor after one request enters a previously idle ingress.
    pub(super) request_ingress_notify: Arc<Notify>,
    /// Heap-owned bounded queues and fairness counters for actor requests.
    pub(super) request_scheduler: Box<AsyncRuntimeRequestScheduler>,
    /// Pending transient clipboard write keyed by the exact live Iroh primary.
    pub(super) client_clipboard_routes:
        HashMap<ClientId, Option<crate::runtime::ClientClipboardWrite>>,
    /// Current event-stream generation owning each exact clipboard route.
    pub(super) client_clipboard_route_generations: HashMap<ClientId, u64>,
    /// Next generation assigned when an event stream replaces a route.
    pub(super) next_client_clipboard_route_generation: u64,
    /// Last route-local clipboard sequence assigned to each live Iroh primary.
    pub(super) client_clipboard_sequences: HashMap<ClientId, u64>,
    /// Cancellation-safe route cleanup sent synchronously by event-task Drop.
    pub(super) client_clipboard_route_cleanup_rx:
        mpsc::UnboundedReceiver<ClientClipboardRouteCleanup>,
    /// Producer retained for actor-created attachment handoff leases.
    pub(super) client_clipboard_route_cleanup_tx:
        mpsc::UnboundedSender<ClientClipboardRouteCleanup>,
    /// Exact raw MMP ownership and its shared delivery signal, owned together
    /// for the actor lifetime independently of restored messaging service state.
    pub(super) message_state: Box<AsyncRuntimeMessageState>,
    /// Exact custody root and original reply, retained through graceful shutdown.
    pub(super) message_custody: Option<Box<super::actor::message_custody::ActorMessageCustody>>,
    /// One accepted snapshot request retained while its original message owners drain.
    pub(super) snapshot_resume: Option<Box<super::actor::snapshot_resume::PendingSnapshotResume>>,
    /// At most one required-audit reload awaiting its original physical receipt.
    pub(super) audit_restore: Option<Box<super::actor::audit_restore::PendingAuditRestore>>,
    /// Stores the event delivery notify value for this data structure.
    ///
    /// The field is part of the structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub(super) event_delivery_notify: Arc<Notify>,
    /// Publishes a durable revision for every event-delivery notification.
    pub(super) event_delivery_revision_tx: watch::Sender<u64>,
    /// Stores the side effect delivery notify value for this data structure.
    ///
    /// The field is part of structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub(super) side_effect_delivery_notify: Arc<Notify>,
    /// Stores the side effect delivery revision tx value for this data structure.
    ///
    /// The field is part of structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub(super) side_effect_delivery_tx: watch::Sender<u64>,
    /// Publishes delivery revisions for exact pane-process worker routes.
    pub(super) pane_process_side_effect_delivery_txs:
        Arc<Mutex<HashMap<PaneProcessInstance, watch::Sender<u64>>>>,
    /// Stores the lifecycle state tx value for this data structure.
    ///
    /// The field is part of the structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub(super) lifecycle_state_tx: watch::Sender<RuntimeLifecycleState>,
    /// Current generation of actor-resolved terminal configuration snapshots.
    pub(super) terminal_config_generation: u64,
    /// Publishes terminal configuration generation changes to attached clients.
    pub(super) terminal_config_generation_tx: watch::Sender<u64>,
    /// Last fully composed primary frame identity, keyed by its attached client.
    pub(super) rendered_client_side_effects: HashMap<
        ClientId,
        (
            AsyncClientRenderToken,
            TerminalClientLoopConfig,
            Option<ClientStatusLine>,
        ),
    >,
    /// Compatibility queue retained while typed side-effect lanes are migrated.
    pub(super) side_effects: VecDeque<RuntimeSideEffect>,
    /// Typed, keyed side-effect work owned by exact worker lanes.
    pub(super) side_effect_routes: RuntimeSideEffectRouter,
    /// Source-owned provider-lane descriptors offered but not yet claimed.
    pub(super) offered_dispatch_sources: std::collections::BTreeSet<super::actor::SourceDispatch>,
    /// Exact ordinary/auxiliary witnesses, bounded independently of caller lifetime.
    pub(super) budget_preparations:
        std::collections::BTreeMap<super::actor::SourceDispatch, super::actor::BudgetPreparation>,
    /// Service sources whose committed provider-lane descriptors were refused.
    pub(super) refused_dispatch_sources: std::collections::BTreeSet<super::actor::SourceDispatch>,
    /// Rotates service, provider, synchronized-output and retry-timer priority.
    pub(super) source_refill_cursor: u8,
    /// Physical receipt dependencies, independent of producer reply delivery.
    pub(super) transcript_receipt_frontier: super::actor::receipt_frontier::ReceiptFrontier,
    /// Unissued admissions retain their original proposals and producer replies.
    pub(super) deferred_transcript_receipts: std::collections::BTreeMap<
        u64,
        (
            RuntimeSideEffect,
            super::actor_types::TranscriptReceiptReply,
        ),
    >,
    /// Live ordinary receipt descriptors are charged from admission through writer settlement.
    pub(super) transcript_receipt_slots: std::sync::Arc<tokio::sync::Semaphore>,
    /// Synthetic predecessor used by directly driven callback tests.
    #[cfg(test)]
    pub(super) transcript_receipt_predecessor: Option<tokio::sync::oneshot::Receiver<()>>,
    /// Original admission tasks, retained until reaped or joined on orderly exit.
    pub(super) transcript_receipt_workers: Vec<tokio::task::JoinHandle<()>>,
    /// First wrapper join failure, independent of later successful admissions.
    pub(super) transcript_receipt_join_error: Option<MezError>,
    /// Opt-in test cleanup custody; never changes production shutdown behavior.
    #[cfg(test)]
    pub(super) history_workers_for_tests: Option<super::actor::HistoryWorkerFixture>,
    /// Start of the current continuously non-empty side-effect queue generation.
    pub(super) side_effect_queue_nonempty_since: Option<std::time::Instant>,
    /// Active transaction input leases keyed by exact pane process generation.
    pub(super) pane_input_leases: HashMap<PaneProcessInstance, String>,
    /// Adapter-owned timer scheduling and stale-generation state.
    pub(super) timers: RuntimeTimerTracker,
    /// Stores the side effect buffer value for this data structure.
    ///
    /// The field is part of the structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub(super) side_effect_buffer: usize,
    /// Stores the commands processed value for this data structure.
    ///
    /// The field is part of structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub(super) commands_processed: u64,
    /// Stores the metrics value for this data structure.
    ///
    /// The field is part of the structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub(super) metrics: AsyncRuntimeActorMetrics,
}

/// Admission evidence for the owner-specific shutdown event only. Transport
/// closure is distinct from an actor-produced reducer error (the outer Result)
/// and is never native completion or permission to replay arbitrary events.
#[derive(Debug)]
pub(crate) enum ShutdownEventAdmission {
    /// The actor accepted and applied the shutdown event.
    Admitted,
    /// The send channel closed or its oneshot reply was lost.
    TransportUnavailable(MezError),
}

/// Carries Async Runtime Session Handle state for this subsystem.
///
/// The type keeps related data explicit so callers can inspect and move
/// structured runtime state without parsing display text.
#[derive(Debug, Clone)]
pub struct AsyncRuntimeSessionHandle {
    /// Native cleanup survives actor closure and abortable worker lifetimes.
    pub(crate) native_pane_retirement: mez_mux::process::PaneProcessRetirementOwner,
    /// Assembly snapshot for maintenance scheduling; not a policy or grant.
    pub(super) budget_activity_maintenance_enabled: bool,
    /// Stores the sender value for this data structure.
    ///
    /// The field is part of the structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub(super) sender: AsyncRuntimeRequestSender,
    /// Nonblocking generation-fenced clipboard cleanup for aborted event tasks.
    pub(super) client_clipboard_route_cleanup_tx:
        mpsc::UnboundedSender<ClientClipboardRouteCleanup>,
    /// Stores the message delivery notify value for this data structure.
    ///
    /// The field is part of structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub(super) message_delivery_notify: Arc<Notify>,
    /// Stores the event delivery notify value for this data structure.
    ///
    /// The field is part of the structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub(super) event_delivery_notify: Arc<Notify>,
    /// Receives durable event-delivery revisions independently per handle.
    pub(super) event_delivery_revision_rx: watch::Receiver<u64>,
    /// Stores the side effect delivery notify value for this data structure.
    ///
    /// The field is part of structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    #[allow(
        dead_code,
        reason = "handle notification port is retained for typed host services"
    )]
    pub(super) side_effect_delivery_notify: Arc<Notify>,
    /// Stores the side effect delivery revision rx value for this data structure.
    ///
    /// The field is part of structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub(super) side_effect_delivery_rx: watch::Receiver<u64>,
    /// Shares exact pane-process delivery revisions with owning workers.
    pub(super) pane_process_side_effect_delivery_txs:
        Arc<Mutex<HashMap<PaneProcessInstance, watch::Sender<u64>>>>,
    /// Stores the lifecycle state rx value for this data structure.
    ///
    /// The field is part of the structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub(super) lifecycle_state_rx: watch::Receiver<RuntimeLifecycleState>,
    /// Observes terminal configuration generation changes without actor calls.
    pub(super) terminal_config_generation_rx: watch::Receiver<u64>,
}

/// Carries Async Runtime Actor Exit state for this subsystem.
///
/// The type keeps related data explicit so callers can inspect and move
/// structured runtime state without parsing display text.
#[derive(Debug)]
pub struct AsyncRuntimeActorExit {
    /// Stores the service value for this data structure.
    ///
    /// The field is part of the structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub service: RuntimeSessionService,
    /// Final actor cleanup, if the shutdown boundary was reached.
    pub(crate) shutdown_result: Option<crate::Result<RuntimeLifecycleState>>,
    /// Stores the commands processed value for this data structure.
    ///
    /// The field is part of structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    #[allow(
        dead_code,
        reason = "actor exit report is consumed by service owners and tests"
    )]
    pub commands_processed: u64,
    /// Stores the metrics value for this data structure.
    ///
    /// The field is part of the structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    #[allow(
        dead_code,
        reason = "actor exit report is consumed by service owners and tests"
    )]
    pub metrics: AsyncRuntimeActorMetrics,
}

/// Drop-safe publication fence for a terminal lifecycle transition.
///
/// The actor installs this fence when a control request makes the session
/// terminal. The connection acknowledges it only after the response flushes;
/// dropping an unacknowledged fence still publishes shutdown so failed or
/// cancelled transports cannot leave the runtime services alive indefinitely.
#[derive(Debug)]
pub(super) struct AsyncTerminalLifecycleFlushGuard {
    lifecycle_state_tx: watch::Sender<RuntimeLifecycleState>,
    state: RuntimeLifecycleState,
    armed: bool,
}

impl AsyncTerminalLifecycleFlushGuard {
    /// Arms one exact terminal lifecycle publication.
    pub(super) fn new(
        lifecycle_state_tx: watch::Sender<RuntimeLifecycleState>,
        state: RuntimeLifecycleState,
    ) -> Self {
        Self {
            lifecycle_state_tx,
            state,
            armed: true,
        }
    }

    /// Publishes the terminal state after the owning response was flushed.
    pub(super) fn acknowledge(mut self) {
        let _ = self.lifecycle_state_tx.send(self.state);
        self.armed = false;
    }
}

impl Drop for AsyncTerminalLifecycleFlushGuard {
    fn drop(&mut self) {
        if self.armed {
            let _ = self.lifecycle_state_tx.send(self.state);
        }
    }
}

/// Carries Async Control Input Result state for this subsystem.
///
/// The type keeps related data explicit so callers can inspect and move
/// structured runtime state without parsing display text.
#[derive(Debug)]
pub struct AsyncControlInputResult {
    /// Stores the output value for this data structure.
    ///
    /// The field is part of the structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub output: Vec<u8>,
    /// Stores the consumed value for this data structure.
    ///
    /// The field is part of structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub consumed: usize,
    /// Stores the connection value for this data structure.
    ///
    /// The field is part of the structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub connection: ControlConnectionState,
    /// Exact attachment cleanup retained only for routed initialization handoff.
    pub(crate) connection_cleanup: Option<Box<ControlConnectionCleanupLease>>,
    /// Terminal lifecycle publication deferred until this response flushes.
    pub(super) terminal_lifecycle_flush: Option<AsyncTerminalLifecycleFlushGuard>,
}

impl AsyncControlInputResult {
    /// Moves response bytes, connection state, and any flush fence to the adapter.
    pub(super) fn into_parts(
        self,
    ) -> (
        Vec<u8>,
        ControlConnectionState,
        Option<AsyncTerminalLifecycleFlushGuard>,
    ) {
        (self.output, self.connection, self.terminal_lifecycle_flush)
    }
}

/// Carries Async Message Input Result state for this subsystem.
///
/// The type keeps related data explicit so callers can inspect and move
/// structured runtime state without parsing display text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AsyncMessageInputResult {
    /// Last delivery selected for this response; not evidence of a socket write.
    pub(crate) last_delivery_sequence: Option<mez_agent::messaging::MessageSequence>,
    /// Stores the output value for this data structure.
    ///
    /// The field is part of the structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub output: Vec<u8>,
    /// Stores the consumed value for this data structure.
    ///
    /// The field is part of structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub consumed: usize,
    /// Stores the connection value for this data structure.
    ///
    /// The field is part of the structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub connection: MessageConnection,
}

/// Carries Async Message Fanout state for this subsystem.
///
/// The type keeps related data explicit so callers can inspect and move
/// structured runtime state without parsing display text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AsyncMessageFanout {
    /// Stores the recipient value for this data structure.
    ///
    /// The field is part of the structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub recipient: AgentId,
    /// Stores the frame value for this data structure.
    ///
    /// The field is part of structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub frame: Vec<u8>,
    /// Stores the messages value for this data structure.
    ///
    /// The field is part of the structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub messages: usize,
    /// Stores the batch value for this data structure.
    ///
    /// The field is part of structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub batch: FanoutBatch,
}

/// Carries Async Agent Provider Poll Report state for this subsystem.
///
/// The type keeps related data explicit so callers can inspect and move
/// structured runtime state without parsing display text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AsyncAgentProviderPollReport {
    /// Stores the polls value for this data structure.
    ///
    /// The field is part of the structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub polls: u64,
    /// Stores the executions value for this data structure.
    ///
    /// The field is part of structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub executions: u64,
    /// Stores the idle polls value for this data structure.
    ///
    /// The field is part of the structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub idle_polls: u64,
    /// Stores the terminal state value for this data structure.
    ///
    /// The field is part of structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub terminal_state: RuntimeLifecycleState,
}

/// Carries Async Agent Provider Service Config state for this subsystem.
///
/// The type keeps related data explicit so callers can inspect and move
/// structured runtime state without parsing display text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AsyncAgentProviderServiceConfig {
    /// Stores the max tasks per poll value for this data structure.
    ///
    /// The field is part of the structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub max_tasks_per_poll: usize,
    /// Bounded idle interval before the service probes actor state again.
    ///
    /// The provider worker normally wakes from side-effect notifications. This
    /// interval is a liveness backstop for missed retained notification permits
    /// on slower systems and should stay large enough to avoid idle churn.
    pub idle_interval: Duration,
}

impl AsyncAgentProviderServiceConfig {
    /// Runs the new operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    #[cfg(test)]
    pub fn new(max_tasks_per_poll: usize) -> Result<Self> {
        let config = Self {
            max_tasks_per_poll,
            ..Self::default()
        };
        config.validate()?;
        Ok(config)
    }

    /// Returns this config with a caller-selected idle probe interval.
    ///
    /// # Parameters
    /// - `idle_interval`: The bounded delay before the provider worker probes
    ///   actor state again while otherwise idle.
    ///
    /// # Errors
    /// Returns an error when the interval is zero or another config invariant
    /// no longer holds after the update.
    #[cfg(test)]
    pub fn with_idle_interval(mut self, idle_interval: Duration) -> Result<Self> {
        self.idle_interval = idle_interval;
        self.validate()?;
        Ok(self)
    }
    /// Returns the actor-owned provider-poll fallback delay in milliseconds.
    ///
    /// The fallback reuses the validated idle interval so the async provider
    /// worker keeps a bounded liveness backstop without collapsing into a
    /// high-frequency wakeup loop.
    pub fn provider_poll_fallback_delay_ms(&self) -> u64 {
        let delay_ms = self.idle_interval.as_millis();
        u64::try_from(delay_ms).unwrap_or(u64::MAX).max(1)
    }

    /// Runs the validate operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    pub fn validate(&self) -> Result<()> {
        if self.max_tasks_per_poll == 0 {
            return Err(MezError::invalid_args(
                "async agent provider max tasks per poll must be greater than zero",
            ));
        }
        if self.idle_interval.is_zero() {
            return Err(MezError::invalid_args(
                "async agent provider idle interval must be greater than zero",
            ));
        }
        Ok(())
    }
}

impl Default for AsyncAgentProviderServiceConfig {
    /// Runs the default operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    fn default() -> Self {
        Self {
            max_tasks_per_poll: 1,
            idle_interval: Duration::from_millis(100),
        }
    }
}

/// Carries Async Runtime Control Connection Config state for this subsystem.
///
/// The type keeps related data explicit so callers can inspect and move
/// structured runtime state without parsing display text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AsyncRuntimeControlConnectionConfig {
    /// Stores the max content length value for this data structure.
    ///
    /// The field is part of the structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub max_content_length: usize,
    /// Stores the owner uid value for this data structure.
    ///
    /// The field is part of structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub owner_uid: u32,
    /// Optional application-idle deadline for one complete request/response
    /// cycle. Unix control leaves this unset; remote transports opt in.
    pub application_idle_timeout: Option<Duration>,
}

impl AsyncRuntimeControlConnectionConfig {
    /// Runs the new operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    pub fn new(max_content_length: usize, owner_uid: u32) -> Result<Self> {
        if max_content_length == 0 {
            return Err(MezError::invalid_args(
                "async control max content length must be greater than zero",
            ));
        }
        Ok(Self {
            max_content_length,
            owner_uid,
            application_idle_timeout: None,
        })
    }

    /// Applies a finite application-idle deadline in focused connection tests.
    #[cfg(test)]
    pub fn with_application_idle_timeout(mut self, timeout: Duration) -> Self {
        self.application_idle_timeout = Some(timeout);
        self
    }
}

impl Default for AsyncRuntimeControlConnectionConfig {
    /// Runs the default operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    fn default() -> Self {
        Self {
            max_content_length: DEFAULT_ASYNC_CONTROL_MAX_CONTENT_LENGTH,
            owner_uid: current_effective_uid(),
            application_idle_timeout: None,
        }
    }
}

/// Carries Async Runtime Message Connection Config state for this subsystem.
///
/// The type keeps related data explicit so callers can inspect and move
/// structured runtime state without parsing display text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AsyncRuntimeMessageConnectionConfig {
    /// Stores the max content length value for this data structure.
    ///
    /// The field is part of the structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub max_content_length: usize,
    /// Stores the fanout limit value for this data structure.
    ///
    /// The field is part of structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub fanout_limit: usize,
}

impl AsyncRuntimeMessageConnectionConfig {
    /// Runs the new operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    pub fn new(max_content_length: usize, fanout_limit: usize) -> Result<Self> {
        if max_content_length == 0 {
            return Err(MezError::invalid_args(
                "async message max content length must be greater than zero",
            ));
        }
        if fanout_limit == 0 {
            return Err(MezError::invalid_args(
                "async message fanout limit must be greater than zero",
            ));
        }
        Ok(Self {
            max_content_length,
            fanout_limit,
        })
    }
}

impl Default for AsyncRuntimeMessageConnectionConfig {
    /// Runs the default operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    fn default() -> Self {
        Self {
            max_content_length: DEFAULT_ASYNC_CONTROL_MAX_CONTENT_LENGTH,
            fanout_limit: 100,
        }
    }
}

/// Carries Async Runtime Event Connection Config state for this subsystem.
///
/// The type keeps related data explicit so callers can inspect and move
/// structured runtime state without parsing display text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AsyncRuntimeEventConnectionConfig {
    /// Stores the limit per connection value for this data structure.
    ///
    /// The field is part of the structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub limit_per_connection: usize,
    /// Stores the owner uid value for this data structure.
    ///
    /// The field is part of structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub owner_uid: u32,
}

impl AsyncRuntimeEventConnectionConfig {
    /// Runs the new operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    #[cfg(test)]
    pub fn new(limit_per_connection: usize, owner_uid: u32) -> Result<Self> {
        if limit_per_connection == 0 {
            return Err(MezError::invalid_args(
                "async event limit per connection must be greater than zero",
            ));
        }
        Ok(Self {
            limit_per_connection,
            owner_uid,
        })
    }
}

impl Default for AsyncRuntimeEventConnectionConfig {
    /// Runs the default operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    fn default() -> Self {
        Self {
            limit_per_connection: DEFAULT_ASYNC_EVENT_LIMIT_PER_CONNECTION,
            owner_uid: current_effective_uid(),
        }
    }
}

/// Carries Async Runtime Daemon Listeners state for this subsystem.
///
/// The type keeps related data explicit so callers can inspect and move
/// structured runtime state without parsing display text.
#[derive(Debug)]
pub struct AsyncRuntimeDaemonListeners {
    /// Stores the control value for this data structure.
    ///
    /// The field is part of the structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub control: Option<UnixListener>,
    /// Stores the message value for this data structure.
    ///
    /// The field is part of structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub message: Option<UnixListener>,
    /// Stores the event value for this data structure.
    ///
    /// The field is part of the structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub event: Option<UnixListener>,
}

impl AsyncRuntimeDaemonListeners {
    /// Runs the control only operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    #[cfg(test)]
    pub fn control_only(listener: UnixListener) -> Self {
        Self {
            control: Some(listener),
            message: None,
            event: None,
        }
    }
}

/// Carries Async Runtime Daemon Config state for this subsystem.
///
/// The type keeps related data explicit so callers can inspect and move
/// structured runtime state without parsing display text.
#[derive(Debug, Clone)]
pub struct AsyncRuntimeDaemonConfig {
    /// Stores the control value for this data structure.
    ///
    /// The field is part of the structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub control: AsyncRuntimeControlConnectionConfig,
    /// Stores the snapshots value for this data structure.
    ///
    /// The field is part of structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub snapshots: Option<SnapshotRepository>,
    /// Stores the event value for this data structure.
    ///
    /// The field is part of the structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub event: AsyncRuntimeEventConnectionConfig,
    /// Stores the message max content length value for this data structure.
    ///
    /// The field is part of structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub message_max_content_length: usize,
    /// Stores the message fanout limit value for this data structure.
    ///
    /// The field is part of the structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub message_fanout_limit: usize,
    /// Stores the message base now ms value for this data structure.
    ///
    /// The field is part of structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub message_base_now_ms: u64,
    /// Stores the max control connections value for this data structure.
    ///
    /// The field is part of the structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub max_control_connections: u64,
    /// Stores the max message connections value for this data structure.
    ///
    /// The field is part of structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub max_message_connections: u64,
    /// Stores the max event connections value for this data structure.
    ///
    /// The field is part of the structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub max_event_connections: u64,
    /// Stores the max event batches per connection value for this data structure.
    ///
    /// The field is part of structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub max_event_batches_per_connection: u64,
    /// Unix-millisecond clock captured when the daemon timer worker starts.
    ///
    /// Timer events add monotonic elapsed time to this base before comparing
    /// against runtime transaction timestamps, which use the same Unix epoch.
    pub timer_base_now_ms: u64,
}

impl Default for AsyncRuntimeDaemonConfig {
    /// Runs the default operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    fn default() -> Self {
        let now_ms = crate::runtime::current_unix_millis();
        Self {
            control: AsyncRuntimeControlConnectionConfig::default(),
            snapshots: None,
            event: AsyncRuntimeEventConnectionConfig::default(),
            message_max_content_length: DEFAULT_ASYNC_CONTROL_MAX_CONTENT_LENGTH,
            message_fanout_limit: 100,
            message_base_now_ms: now_ms,
            max_control_connections: u64::MAX,
            max_message_connections: u64::MAX,
            max_event_connections: u64::MAX,
            max_event_batches_per_connection: u64::MAX,
            timer_base_now_ms: now_ms,
        }
    }
}

impl AsyncRuntimeDaemonConfig {
    /// Runs the validate operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    pub fn validate(&self) -> Result<()> {
        self.validate_session_services()?;
        if self.max_control_connections == 0
            && self.max_message_connections == 0
            && self.max_event_connections == 0
        {
            return Err(MezError::invalid_args(
                "async daemon requires at least one permitted listener connection",
            ));
        }
        Ok(())
    }

    /// Validates limits used by listener-independent session workers.
    ///
    /// A persistent host may route directly to an actor without publishing a
    /// per-session Unix listener. Such runtimes still require valid message and
    /// event worker bounds, but they do not require a positive listener limit.
    pub fn validate_session_services(&self) -> Result<()> {
        if self.message_max_content_length == 0 {
            return Err(MezError::invalid_args(
                "async daemon message max content length must be greater than zero",
            ));
        }
        if self.message_fanout_limit == 0 {
            return Err(MezError::invalid_args(
                "async daemon message fanout limit must be greater than zero",
            ));
        }
        if self.max_event_batches_per_connection == 0 {
            return Err(MezError::invalid_args(
                "async daemon event batch limit must be greater than zero",
            ));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::host::async_runtime::AsyncRuntimeRequest;
    use crate::runtime::{PaneEvent, PaneProcessEvent, RuntimeEvent, RuntimeEventBatch};

    /// Cleanup submission and acknowledgement failures must stay visible. A
    /// timeout does not retract an already queued exact-owner cleanup event,
    /// while an unavailable actor is never reported as successful detachment.
    #[tokio::test(start_paused = true, flavor = "current_thread")]
    async fn connection_cleanup_reports_unavailable_actor_and_acknowledgement_timeout() {
        let (cleanup_tx, mut cleanup_rx) = mpsc::unbounded_channel();
        let lease = ControlConnectionCleanupLease {
            cleanup_tx: cleanup_tx.clone(),
            connection: Some(Box::new(ControlConnectionState::new(true, true))),
        };
        let error = lease.close(Duration::from_secs(1)).await.unwrap_err();
        assert!(error.message().contains("acknowledgement timed out"));
        assert!(matches!(
            cleanup_rx.try_recv().unwrap(),
            ClientClipboardRouteCleanup::Connection { .. }
        ));
        drop(cleanup_rx);
        let lease = ControlConnectionCleanupLease {
            cleanup_tx,
            connection: Some(Box::new(ControlConnectionState::new(true, true))),
        };
        let error = lease.close(Duration::from_secs(1)).await.unwrap_err();
        assert!(error.message().contains("actor is unavailable"));
    }

    fn pane_output_request(
        instance: PaneProcessInstance,
        bytes: &[u8],
    ) -> AsyncRuntimeQueuedRequest {
        let mut batch = RuntimeEventBatch::new();
        batch.push(RuntimeEvent::PaneProcess {
            instance,
            event: PaneProcessEvent::Pane(PaneEvent::Output {
                pane_id: "%test".to_string(),
                bytes: bytes.to_vec(),
            }),
        });
        let (reply, _receiver) = tokio::sync::oneshot::channel();
        AsyncRuntimeQueuedRequest {
            envelope: AsyncRuntimeRequestEnvelope::new(AsyncRuntimeRequest::SubmitRuntimeEvents {
                batch,
                release_reader_on_history_fence: false,
                reply,
            }),
            _admission_permit: std::sync::Arc::new(tokio::sync::Semaphore::new(1))
                .try_acquire_owned()
                .unwrap(),
        }
    }

    fn pane_output_bytes(request: AsyncRuntimeQueuedRequest) -> Vec<u8> {
        let AsyncRuntimeRequest::SubmitRuntimeEvents { batch, .. } = request.envelope.request
        else {
            panic!("expected pane-output submission");
        };
        let [
            RuntimeEvent::PaneProcess {
                event: PaneProcessEvent::Pane(PaneEvent::Output { bytes, .. }),
                ..
            },
        ] = batch.events.as_slice()
        else {
            panic!("expected exact-process pane output");
        };
        bytes.clone()
    }

    /// Verifies exact-process output queues rotate by producer while preserving
    /// FIFO bytes per process and allowing ordinary normal work to progress.
    #[test]
    fn exact_process_pane_output_ingress_rotates_fairly() {
        let first = PaneProcessInstance {
            pane_id: "%1".to_string(),
            generation: 1,
        };
        let second = PaneProcessInstance {
            pane_id: "%2".to_string(),
            generation: 1,
        };
        let mut ingress = AsyncRuntimeRequestIngress::default();
        ingress.enqueue(pane_output_request(first.clone(), b"first-1"));
        ingress.enqueue(pane_output_request(first, b"first-2"));
        ingress.enqueue(pane_output_request(second, b"second-1"));

        let (reply, _receiver) = tokio::sync::oneshot::channel();
        ingress.enqueue(AsyncRuntimeQueuedRequest {
            envelope: AsyncRuntimeRequestEnvelope::new(AsyncRuntimeRequest::LifecycleState {
                reply,
            }),
            _admission_permit: std::sync::Arc::new(tokio::sync::Semaphore::new(1))
                .try_acquire_owned()
                .unwrap(),
        });

        assert_eq!(
            pane_output_bytes(ingress.dequeue_normal_request().unwrap()),
            b"first-1"
        );
        assert!(matches!(
            ingress.dequeue_normal_request().unwrap().envelope.request,
            AsyncRuntimeRequest::LifecycleState { .. }
        ));
        assert_eq!(
            pane_output_bytes(ingress.dequeue_normal_request().unwrap()),
            b"second-1"
        );
        assert_eq!(
            pane_output_bytes(ingress.dequeue_normal_request().unwrap()),
            b"first-2"
        );
        assert!(ingress.dequeue_normal_request().is_none());
    }

    /// Verifies queued exact-process output contributes to aggregate queue-age diagnostics.
    #[test]
    fn exact_process_pane_output_ingress_reports_oldest_normal_request() {
        let instance = PaneProcessInstance {
            pane_id: "%1".to_string(),
            generation: 1,
        };
        let mut ingress = AsyncRuntimeRequestIngress::default();
        ingress.enqueue(pane_output_request(instance, b"queued"));

        std::thread::sleep(std::time::Duration::from_millis(2));
        assert!(ingress.oldest_normal_request().is_some_and(
            |request| request.enqueued_at.elapsed() >= std::time::Duration::from_millis(1)
        ));
    }
}
