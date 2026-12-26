//! Public asynchronous handle API for the serialized runtime actor.

use super::{
    AgentId, AsyncControlInputResult, AsyncIrohRenderSnapshot, AsyncMessageFanout,
    AsyncMessageInputResult, AsyncRenderedClientFrame, AsyncRuntimeRequest,
    AsyncRuntimeRequestEnvelope, AsyncRuntimeSessionHandle, AsyncTerminalClientConfigInput,
    AsyncTerminalClientConfigSnapshot, AttachedClientStepApplication,
    AttachedTerminalClientStepPlan, ClientClipboardRouteCleanup, ClientClipboardRouteLease,
    ClientId, ClientViewRole, ControlConnectionState, MessageConnection, MezError,
    PaneResizeUpdate, Result, RuntimeAgentProviderDispatch, RuntimeApprovedExternalActionDispatch,
    RuntimeApprovedExternalActionOutcome, RuntimeEventBatch, RuntimeEventIngressReport,
    RuntimeEventWakeup, RuntimeLifecycleState, RuntimeSideEffect, Size, TerminalClientLoopConfig,
    oneshot, watch,
};
#[cfg(test)]
use super::{
    AsyncRenderedClientFlush, ClientStatusLine, DeliveryCursor, FanoutBatch, RenderedClientView,
    RuntimeAgentProviderTask, RuntimeEventConnectionTable,
};
use crate::host::async_runtime::actor_types::AsyncClientRenderToken;
use crate::runtime::MAX_RUNTIME_EVENT_BATCH_EVENTS;
use crate::runtime::RuntimeNativeShellDispatch;

use super::queue::{is_retryable_side_effect_queue_full_error, is_side_effect_queue_full_error};

/// Bounded retries for one chunk submitted into a transiently full effect queue.
const SIDE_EFFECT_QUEUE_FULL_RETRIES: u32 = 5;
/// Maximum worker render attempts before reporting sustained render churn.
const CLIENT_RENDER_WORK_ATTEMPTS: u32 = 4;

/// Merges one chunk ingress report into the aggregated submission report.
///
/// Families are concatenated in chunk order so diagnostics keep the delivery
/// order of an oversized producer batch.
fn merge_runtime_event_ingress_report(
    aggregate: &mut RuntimeEventIngressReport,
    chunk: RuntimeEventIngressReport,
) {
    aggregate.accepted = aggregate.accepted.saturating_add(chunk.accepted);
    aggregate.applied = aggregate.applied.saturating_add(chunk.applied);
    aggregate.side_effects = aggregate.side_effects.saturating_add(chunk.side_effects);
    aggregate.families.extend(chunk.families);
}

impl AsyncRuntimeSessionHandle {
    /// Installs the privacy-safe diagnostics populated by a host-routed Iroh transport.
    pub(crate) async fn set_host_routed_iroh_diagnostics(
        &self,
        diagnostics: crate::runtime::RuntimeIrohDiagnostics,
    ) -> Result<()> {
        self.request(|reply| AsyncRuntimeRequest::SetHostRoutedIrohDiagnostics {
            diagnostics,
            reply,
        })
        .await
    }

    /// Runs the lifecycle state operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    pub async fn lifecycle_state(&self) -> Result<RuntimeLifecycleState> {
        self.request(|reply| AsyncRuntimeRequest::LifecycleState { reply })
            .await
    }

    /// Returns the actor-consistent, bounded power-inhibition status for this session.
    pub(crate) async fn power_inhibition_status(
        &self,
    ) -> Result<Option<crate::runtime::RuntimePowerInhibitionStatus>> {
        self.request(|reply| AsyncRuntimeRequest::PowerInhibitionStatus { reply })
            .await
    }

    /// Captures and persists one host-admin checkpoint from serialized actor state.
    pub(crate) async fn create_host_checkpoint(
        &self,
        snapshots: crate::storage::snapshot::SnapshotRepository,
        snapshot_id: String,
        name: Option<String>,
    ) -> Result<crate::storage::snapshot::SnapshotState> {
        self.request(|reply| AsyncRuntimeRequest::CreateHostCheckpoint {
            snapshots,
            snapshot_id,
            name,
            reply,
        })
        .await?
    }

    /// Returns a watch receiver for actor-owned lifecycle state changes.
    ///
    /// Long-running socket services keep one receiver for their whole loop so
    /// they cannot miss a transition that occurs between a state check and an
    /// awaited socket read or accept.
    pub fn lifecycle_state_watcher(&self) -> watch::Receiver<RuntimeLifecycleState> {
        self.lifecycle_state_rx.clone()
    }

    /// Returns actor metrics captured at the serialized runtime boundary.
    #[cfg(test)]
    pub async fn metrics(&self) -> Result<crate::host::async_runtime::AsyncRuntimeActorMetrics> {
        self.request(|reply| AsyncRuntimeRequest::Metrics { reply })
            .await
    }

    /// Best-effort records one fixed worker-phase latency observation.
    pub(crate) fn record_latency_phase(
        &self,
        phase: crate::host::async_runtime::AsyncRuntimeLatencyPhase,
        elapsed_ms: u64,
    ) {
        let _ = self.sender.try_send(AsyncRuntimeRequestEnvelope::new(
            AsyncRuntimeRequest::RecordLatencyPhase { phase, elapsed_ms },
        ));
    }

    /// Sends bytes directly to a process-owned pane without visible-surface routing.
    #[cfg(test)]
    pub async fn write_input_to_pane(
        &self,
        primary_client_id: ClientId,
        pane_id: &str,
        input: Vec<u8>,
    ) -> Result<crate::runtime::PaneInputDispatch> {
        let pane_id = pane_id.to_string();
        self.request(|reply| AsyncRuntimeRequest::WriteInputToPane {
            primary_client_id,
            pane_id,
            input,
            reply,
        })
        .await?
    }

    /// Returns managed-shell child and parent-restoration state for boundary tests.
    #[cfg(test)]
    pub async fn managed_shell_lifecycle_state(&self, pane_id: &str) -> Result<(bool, bool, bool)> {
        let pane_id = pane_id.to_string();
        self.request(|reply| AsyncRuntimeRequest::ManagedShellLifecycleState { pane_id, reply })
            .await
    }

    /// Returns semantic pane bootstrap-certification state for boundary tests.
    #[cfg(test)]
    pub async fn pane_certification_snapshot(
        &self,
        pane_id: &str,
    ) -> Result<crate::host::async_runtime::AsyncPaneCertificationSnapshot> {
        let pane_id = pane_id.to_string();
        self.request(|reply| AsyncRuntimeRequest::PaneCertificationSnapshot { pane_id, reply })
            .await
    }

    /// Returns the retained process presentation during a managed-shell handoff.
    #[cfg(test)]
    pub async fn managed_shell_process_screen_text(&self, pane_id: &str) -> Result<String> {
        let pane_id = pane_id.to_string();
        self.request(|reply| AsyncRuntimeRequest::ManagedShellProcessScreenText { pane_id, reply })
            .await
    }

    /// Reports whether the current Zsh process installed its managed trigger.
    #[cfg(test)]
    pub async fn managed_zsh_admission_ready(&self, pane_id: &str) -> Result<bool> {
        let pane_id = pane_id.to_string();
        self.request(|reply| AsyncRuntimeRequest::ManagedZshAdmissionReady { pane_id, reply })
            .await
    }

    /// Runs the render client view operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    #[cfg(test)]
    pub async fn render_client_view(
        &self,
        role: ClientViewRole,
        client_size: Size,
        config: TerminalClientLoopConfig,
    ) -> Result<Option<RenderedClientView>> {
        self.request(|reply| AsyncRuntimeRequest::RenderClientView {
            role,
            client_size,
            config,
            reply,
        })
        .await?
    }

    /// Runs the render client frame operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    pub async fn render_client_frame(
        &self,
        client_id: ClientId,
        role: ClientViewRole,
        client_size: Size,
        config: TerminalClientLoopConfig,
        render: bool,
    ) -> Result<AsyncRenderedClientFrame> {
        if render {
            for attempt in (0..CLIENT_RENDER_WORK_ATTEMPTS)
                .map(|attempt| u32::from(attempt + 1 == CLIENT_RENDER_WORK_ATTEMPTS))
            {
                let work = self
                    .request(|reply| AsyncRuntimeRequest::CaptureClientRenderWork {
                        client_id: client_id.clone(),
                        role,
                        client_size,
                        config: AsyncTerminalClientConfigInput::Raw(Box::new(config.clone())),
                        reply,
                    })
                    .await??;
                let snapshot = work.snapshot.clone();
                #[cfg(test)]
                let composition_started = work.composition_started.clone();
                #[cfg(test)]
                let composition_release = work.composition_release.clone();
                let view = tokio::task::spawn_blocking(move || {
                    #[cfg(test)]
                    if let Some(started) = composition_started {
                        started.notify_one();
                    }
                    #[cfg(test)]
                    if let Some(release) = composition_release {
                        let (released, wake) = &*release;
                        let mut released = released.lock().unwrap();
                        while !*released {
                            released = wake.wait(released).unwrap();
                        }
                    }
                    crate::runtime::compose_client_render_snapshot(snapshot)
                })
                .await
                .map_err(|_| MezError::invalid_state("client render worker did not complete"))??;
                match self
                    .request(|reply| AsyncRuntimeRequest::CompleteClientRenderWork {
                        work: Box::new(work),
                        view,
                        reply,
                    })
                    .await?
                {
                    Ok(frame) => return Ok(frame),
                    Err(error)
                        if attempt == 0 && error.kind() == crate::error::MezErrorKind::Conflict => {
                    }
                    Err(error) => return Err(error),
                }
            }
            return Err(MezError::conflict("client render work remained stale"));
        }
        self.request(|reply| AsyncRuntimeRequest::RenderClientFrame {
            client_id,
            role,
            client_size,
            config: AsyncTerminalClientConfigInput::Raw(Box::new(config)),
            render,
            reply,
        })
        .await?
    }

    /// Captures one authoritative exact-client snapshot for an Iroh v3 stream.
    pub(crate) async fn render_iroh_client_snapshot(
        &self,
        client_id: ClientId,
        invalidate_output: bool,
    ) -> Result<Option<AsyncIrohRenderSnapshot>> {
        for attempt in (0..CLIENT_RENDER_WORK_ATTEMPTS)
            .map(|attempt| u32::from(attempt + 1 == CLIENT_RENDER_WORK_ATTEMPTS))
        {
            let Some(work) = self
                .request(|reply| AsyncRuntimeRequest::CaptureIrohClientRenderWork {
                    client_id: client_id.clone(),
                    reply,
                })
                .await??
            else {
                return Ok(None);
            };
            let snapshot = work.snapshot.clone();
            #[cfg(test)]
            let composition_started = work.composition_started.clone();
            #[cfg(test)]
            let composition_release = work.composition_release.clone();
            let view = tokio::task::spawn_blocking(move || {
                #[cfg(test)]
                if let Some(started) = composition_started {
                    started.notify_one();
                }
                #[cfg(test)]
                if let Some(release) = composition_release {
                    let (released, wake) = &*release;
                    let mut released = released.lock().unwrap();
                    while !*released {
                        released = wake.wait(released).unwrap();
                    }
                }
                crate::runtime::compose_client_render_snapshot(snapshot)
            })
            .await
            .map_err(|_| MezError::invalid_state("Iroh client render worker did not complete"))??;
            match self
                .request(|reply| AsyncRuntimeRequest::CompleteIrohClientRenderWork {
                    work: Box::new(work),
                    view,
                    invalidate_output,
                    reply,
                })
                .await?
            {
                Ok(snapshot) => return Ok(snapshot),
                Err(error)
                    if attempt == 0 && error.kind() == crate::error::MezErrorKind::Conflict => {}
                Err(error) => return Err(error),
            }
        }
        Err(MezError::conflict("Iroh client render work remained stale"))
    }

    /// Arms generation-matched focus labels after a transport commits a frame.
    pub(crate) async fn acknowledge_zen_focus_label_presentations(
        &self,
        client_id: ClientId,
        presentation_ids: Vec<u64>,
        presented_at_ms: u64,
    ) -> Result<usize> {
        self.request(
            |reply| AsyncRuntimeRequest::AcknowledgeZenFocusLabelPresentations {
                client_id,
                presentation_ids,
                presented_at_ms,
                reply,
            },
        )
        .await?
    }

    /// Renders from an actor-resolved snapshot, refreshing stale generations.
    pub(in crate::host::async_runtime) async fn render_client_frame_with_snapshot(
        &self,
        client_id: ClientId,
        role: ClientViewRole,
        client_size: Size,
        config: AsyncTerminalClientConfigSnapshot,
        render: bool,
    ) -> Result<AsyncRenderedClientFrame> {
        if render {
            for attempt in (0..CLIENT_RENDER_WORK_ATTEMPTS)
                .map(|attempt| u32::from(attempt + 1 == CLIENT_RENDER_WORK_ATTEMPTS))
            {
                let work = self
                    .request(|reply| AsyncRuntimeRequest::CaptureClientRenderWork {
                        client_id: client_id.clone(),
                        role,
                        client_size,
                        config: AsyncTerminalClientConfigInput::Snapshot(config.clone()),
                        reply,
                    })
                    .await??;
                let snapshot = work.snapshot.clone();
                #[cfg(test)]
                let composition_started = work.composition_started.clone();
                #[cfg(test)]
                let composition_release = work.composition_release.clone();
                let view = tokio::task::spawn_blocking(move || {
                    #[cfg(test)]
                    if let Some(started) = composition_started {
                        started.notify_one();
                    }
                    #[cfg(test)]
                    if let Some(release) = composition_release {
                        let (released, wake) = &*release;
                        let mut released = released.lock().unwrap();
                        while !*released {
                            released = wake.wait(released).unwrap();
                        }
                    }
                    crate::runtime::compose_client_render_snapshot(snapshot)
                })
                .await
                .map_err(|_| MezError::invalid_state("client render worker did not complete"))??;
                match self
                    .request(|reply| AsyncRuntimeRequest::CompleteClientRenderWork {
                        work: Box::new(work),
                        view,
                        reply,
                    })
                    .await?
                {
                    Ok(frame) => return Ok(frame),
                    Err(error)
                        if attempt == 0 && error.kind() == crate::error::MezErrorKind::Conflict => {
                    }
                    Err(error) => return Err(error),
                }
            }
            return Err(MezError::conflict("client render work remained stale"));
        }
        self.request(|reply| AsyncRuntimeRequest::RenderClientFrame {
            client_id,
            role,
            client_size,
            config: AsyncTerminalClientConfigInput::Snapshot(config),
            render,
            reply,
        })
        .await?
    }

    /// Runs the render client side effect operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    #[cfg(test)]
    pub async fn render_client_side_effect(
        &self,
        client_id: ClientId,
        reason: crate::runtime::RenderInvalidationReason,
        config: TerminalClientLoopConfig,
        status: Option<ClientStatusLine>,
        cursor_blink_elapsed_ms: u64,
    ) -> Result<Option<AsyncRenderedClientFlush>> {
        self.request(|reply| AsyncRuntimeRequest::RenderClientSideEffect {
            client_id,
            reason,
            config,
            status,
            cursor_blink_elapsed_ms,
            reply,
        })
        .await?
    }

    /// Runs the ensure client render timers operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    pub async fn ensure_client_render_timers(&self, client_id: ClientId) -> Result<usize> {
        self.request(|reply| AsyncRuntimeRequest::EnsureClientRenderTimers { client_id, reply })
            .await?
    }

    /// Completes one prepared interactive provider refresh and fences actor ordering.
    #[cfg(test)]
    pub async fn complete_agent_prompt_provider_info_refresh_for_tests(
        &self,
        refresh: crate::runtime::RuntimeAgentPromptProviderInfoRefresh,
        outcome: crate::runtime::RuntimeProviderInfoRefreshOutcome,
    ) -> Result<()> {
        self.sender
            .send(AsyncRuntimeRequestEnvelope::new(
                AsyncRuntimeRequest::CompleteAgentPromptProviderInfoRefresh { refresh, outcome },
            ))
            .await
            .map_err(|_| MezError::invalid_state("async runtime session actor is closed"))?;
        let _ = self.lifecycle_state().await?;
        Ok(())
    }

    /// Runs the terminal client loop config operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    #[cfg(test)]
    #[allow(
        dead_code,
        reason = "test-only compatibility API is exercised by selected async runtime suites"
    )]
    pub async fn terminal_client_loop_config(
        &self,
        config: TerminalClientLoopConfig,
    ) -> Result<TerminalClientLoopConfig> {
        self.resolve_terminal_client_loop_config(config)
            .await
            .map(|snapshot| snapshot.config().clone())
    }

    /// Resolves raw terminal configuration into one shared actor snapshot.
    pub(in crate::host::async_runtime) async fn resolve_terminal_client_loop_config(
        &self,
        config: TerminalClientLoopConfig,
    ) -> Result<AsyncTerminalClientConfigSnapshot> {
        self.request(
            |reply| AsyncRuntimeRequest::TerminalClientLoopConfigSnapshot {
                config: AsyncTerminalClientConfigInput::Raw(Box::new(config)),
                reply,
            },
        )
        .await?
    }

    /// Reuses a current snapshot locally or asks the actor to refresh it.
    pub(in crate::host::async_runtime) async fn refresh_terminal_client_loop_config(
        &self,
        snapshot: AsyncTerminalClientConfigSnapshot,
    ) -> Result<AsyncTerminalClientConfigSnapshot> {
        if *self.terminal_config_generation_rx.borrow() == snapshot.generation() {
            return Ok(snapshot);
        }
        self.request(
            |reply| AsyncRuntimeRequest::TerminalClientLoopConfigSnapshot {
                config: AsyncTerminalClientConfigInput::Snapshot(snapshot),
                reply,
            },
        )
        .await?
    }

    /// Runs the handle control input for connection operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    pub async fn handle_control_input_for_connection(
        &self,
        input: Vec<u8>,
        max_content_length: usize,
        connection: ControlConnectionState,
    ) -> Result<AsyncControlInputResult> {
        let (_caller_lifetime, caller_lifetime) = watch::channel(());
        self.request(|reply| AsyncRuntimeRequest::HandleControlInput {
            retain_connection_cleanup: false,
            caller_lifetime: Some(caller_lifetime),
            input,
            max_content_length,
            connection,
            reply,
        })
        .await?
    }

    /// Transfers exact disconnect ownership to a cancellation-safe cleanup lease.
    /// No await separates consuming the connection flag from retaining its owner.
    pub(crate) fn take_connection_cleanup_lease(
        &self,
        connection: &mut ControlConnectionState,
    ) -> Option<crate::host::async_runtime::ControlConnectionCleanupLease> {
        let retained = connection.clone();
        connection.take_disconnect_client_id()?;
        Some(crate::host::async_runtime::ControlConnectionCleanupLease {
            cleanup_tx: self.client_clipboard_route_cleanup_tx.clone(),
            connection: Some(Box::new(retained)),
        })
    }

    /// Initializes a routed connection with actor-produced cancellation ownership.
    /// A lost reply drops the retained lease and schedules exact attachment cleanup.
    pub(crate) async fn initialize_routed_control_connection(
        &self,
        input: Vec<u8>,
        max_content_length: usize,
        connection: ControlConnectionState,
    ) -> Result<AsyncControlInputResult> {
        let (_caller_lifetime, caller_lifetime) = watch::channel(());
        self.request(|reply| AsyncRuntimeRequest::HandleControlInput {
            retain_connection_cleanup: true,
            caller_lifetime: Some(caller_lifetime),
            input,
            max_content_length,
            connection,
            reply,
        })
        .await?
    }

    /// Runs the handle control input for connection with snapshots operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    pub async fn handle_control_input_for_connection_with_snapshots(
        &self,
        input: Vec<u8>,
        max_content_length: usize,
        connection: ControlConnectionState,
        snapshots: crate::storage::snapshot::SnapshotRepository,
    ) -> Result<AsyncControlInputResult> {
        self.request(
            |reply| AsyncRuntimeRequest::HandleControlInputWithSnapshots {
                input,
                output_prefix: Vec::new(),
                consumed_prefix: 0,
                record_metrics: true,
                max_content_length,
                connection,
                snapshots,
                reply,
            },
        )
        .await?
    }

    /// Runs the handle message input operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    #[cfg(test)]
    pub async fn handle_message_input(
        &self,
        input: Vec<u8>,
        max_content_length: usize,
        connection: MessageConnection,
        now_ms: u64,
    ) -> Result<AsyncMessageInputResult> {
        self.handle_message_input_with_owner(input, max_content_length, connection, now_ms, None)
            .await
    }

    /// Direct actor fixtures have no socket decoder or listener reservation.
    #[cfg(test)]
    pub(in crate::host::async_runtime) async fn handle_message_input_with_owner(
        &self,
        input: Vec<u8>,
        max_content_length: usize,
        connection: MessageConnection,
        now_ms: u64,
        owner: Option<watch::Sender<Option<AgentId>>>,
    ) -> Result<AsyncMessageInputResult> {
        self.dispatch_message_frame(input, max_content_length, connection, now_ms, owner, None)
            .await
    }

    /// Keep the socket reservation on the actual queued frame, even if its
    /// observer disconnects before the actor consumes the input.
    pub(in crate::host::async_runtime) async fn dispatch_message_frame(
        &self,
        input: Vec<u8>,
        max_content_length: usize,
        connection: MessageConnection,
        now_ms: u64,
        owner: Option<watch::Sender<Option<AgentId>>>,
        admission: Option<std::sync::Arc<tokio::sync::OwnedSemaphorePermit>>,
    ) -> Result<AsyncMessageInputResult> {
        self.request(|reply| AsyncRuntimeRequest::HandleMessageInput {
            input,
            admission,
            max_content_length,
            connection,
            now_ms,
            owner,
            reply,
        })
        .await?
    }

    /// Releases one raw hello identity and its subscription after socket exit.
    /// Fresh hello ids are unique and cannot be rebound by another raw socket;
    /// cleanup never retires pane-backed registrations or shared mail. Ingress
    /// or reply failure is returned to the listener as a critical actor error.
    pub(in crate::host::async_runtime) async fn retire_message_connection(
        &self,
        agent_id: AgentId,
    ) -> Result<()> {
        self.request(|reply| AsyncRuntimeRequest::RetireMessageConnection { agent_id, reply })
            .await?
    }

    /// Runs the message fanout ready for operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    #[cfg(test)]
    pub async fn message_fanout_ready_for(
        &self,
        recipient: AgentId,
        now_ms: u64,
        limit: usize,
    ) -> Result<Option<AsyncMessageFanout>> {
        self.message_fanout_after_written_prefix(recipient, None, now_ms, limit)
            .await
    }

    /// Selects automatic socket fanout only after the previous written prefix
    /// has settled by acknowledgement or recorded terminal outcome. This
    /// request does not acknowledge mail.
    pub(in crate::host::async_runtime) async fn message_fanout_after_written_prefix(
        &self,
        recipient: AgentId,
        written_through: Option<u64>,
        now_ms: u64,
        limit: usize,
    ) -> Result<Option<AsyncMessageFanout>> {
        self.request(|reply| AsyncRuntimeRequest::MessageFanoutReadyFor {
            recipient,
            written_through,
            now_ms,
            limit,
            reply,
        })
        .await?
    }

    /// Exercises the internal storage ACK worker without a socket client.
    #[cfg(test)]
    pub async fn acknowledge_message_fanout(&self, batch: FanoutBatch) -> Result<DeliveryCursor> {
        self.request(|reply| AsyncRuntimeRequest::AcknowledgeMessageFanout { batch, reply })
            .await?
    }

    /// Captures a delivery notification at creation, before the caller polls.
    /// Socket loops create this future before asking the actor for ready mail,
    /// so a broadcast during that request still triggers a fresh check.
    pub fn wait_for_message_delivery(&self) -> impl Future<Output = ()> + '_ {
        self.message_delivery_notify.notified()
    }

    /// Runs the wait for event delivery operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    pub async fn wait_for_event_delivery(&self) {
        self.event_delivery_notify.notified().await;
    }

    /// Returns an independent durable event-delivery revision watcher.
    ///
    /// Long-lived consumers should create this watcher before querying event
    /// state, mark the current revision before each query, and await `changed`
    /// only after an empty result. Unlike the compatibility notification port,
    /// one consumer cannot take another consumer's pending wakeup.
    pub fn event_delivery_watcher(&self) -> watch::Receiver<u64> {
        self.event_delivery_revision_rx.clone()
    }

    /// Waits until the actor queues at least one runtime side effect.
    #[cfg(test)]
    pub async fn wait_for_runtime_side_effects(&self) {
        self.side_effect_delivery_notify.notified().await;
    }

    /// Returns a non-consuming side-effect delivery revision watcher.
    pub fn side_effect_delivery_watcher(&self) -> watch::Receiver<u64> {
        self.side_effect_delivery_rx.clone()
    }

    /// Returns a revision watcher for one exact pane-process route.
    pub fn pane_process_side_effect_delivery_watcher(
        &self,
        instance: crate::runtime::PaneProcessInstance,
    ) -> watch::Receiver<u64> {
        let mut routes = self
            .pane_process_side_effect_delivery_txs
            .lock()
            .expect("pane-process side-effect delivery lock must not be poisoned");
        routes
            .entry(instance)
            .or_insert_with(|| watch::channel(0u64).0)
            .subscribe()
    }

    /// Retires the targeted delivery channel after its exact-process worker
    /// exits. Process generations make this key distinct from replacements.
    pub fn unregister_pane_process_side_effect_delivery_watcher(
        &self,
        instance: &crate::runtime::PaneProcessInstance,
    ) {
        self.pane_process_side_effect_delivery_txs
            .lock()
            .expect("pane-process side-effect delivery lock must not be poisoned")
            .remove(instance);
    }

    /// Returns the number of live exact-process delivery channels.
    #[cfg(test)]
    pub fn pane_process_side_effect_delivery_watcher_count(&self) -> usize {
        self.pane_process_side_effect_delivery_txs
            .lock()
            .expect("pane-process side-effect delivery lock must not be poisoned")
            .len()
    }

    /// Runs the event wakeups operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    #[cfg(test)]
    pub async fn event_wakeups(
        &self,
        connections: RuntimeEventConnectionTable,
        limit_per_connection: usize,
    ) -> Result<Vec<RuntimeEventWakeup>> {
        self.request(|reply| AsyncRuntimeRequest::EventWakeups {
            connections,
            limit_per_connection,
            reply,
        })
        .await?
    }

    /// Returns one bounded event batch after revalidating the live session client.
    pub async fn event_wakeups_for_client(
        &self,
        caller_client_id: ClientId,
        connection_id: String,
        last_delivered_event_id: u64,
        limit_per_connection: usize,
    ) -> Result<Vec<RuntimeEventWakeup>> {
        self.request(|reply| AsyncRuntimeRequest::EventWakeupsForClient {
            caller_client_id,
            connection_id,
            last_delivered_event_id,
            limit_per_connection,
            reply,
        })
        .await?
    }

    /// Registers one exact authenticated Iroh v2 primary effect route.
    pub(crate) async fn register_client_clipboard_route(
        &self,
        client_id: ClientId,
    ) -> Result<ClientClipboardRouteLease> {
        let generation = self
            .request(|reply| AsyncRuntimeRequest::RegisterClientClipboardRoute {
                client_id: client_id.clone(),
                reply,
            })
            .await?;
        Ok(ClientClipboardRouteLease {
            handle: self.clone(),
            client_id,
            generation,
            armed: true,
        })
    }

    /// Removes one exact route and clears any unsent clipboard payload.
    async fn unregister_client_clipboard_route(
        &self,
        client_id: ClientId,
        generation: u64,
    ) -> Result<bool> {
        self.request(
            |reply| AsyncRuntimeRequest::UnregisterClientClipboardRoute {
                client_id,
                generation,
                reply,
            },
        )
        .await
    }

    /// Coalesces one bounded clipboard payload for an exact live route.
    #[cfg(test)]
    pub(crate) async fn enqueue_client_clipboard_write(
        &self,
        client_id: ClientId,
        content: String,
    ) -> Result<bool> {
        self.request(|reply| AsyncRuntimeRequest::EnqueueClientClipboardWrite {
            client_id,
            content,
            reply,
        })
        .await
    }

    /// Takes one pending write from an exact connection-local route.
    pub(crate) async fn take_client_clipboard_write(
        &self,
        client_id: ClientId,
        generation: u64,
    ) -> Result<Option<crate::runtime::ClientClipboardWrite>> {
        self.request(|reply| AsyncRuntimeRequest::TakeClientClipboardWrite {
            client_id,
            generation,
            reply,
        })
        .await
    }

    /// Consumes one short-lived Unix event binding for the authenticated peer.
    pub async fn consume_unix_event_binding(
        &self,
        token: String,
        peer_uid: u32,
    ) -> Result<ClientId> {
        self.request(|reply| AsyncRuntimeRequest::ConsumeUnixEventBinding {
            token,
            peer_uid,
            reply,
        })
        .await?
    }

    /// Runs the apply attached terminal step plan operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    #[cfg(test)]
    pub async fn apply_attached_terminal_step_plan(
        &self,
        primary_client_id: ClientId,
        step: AttachedTerminalClientStepPlan,
    ) -> Result<AttachedClientStepApplication> {
        self.request(|reply| AsyncRuntimeRequest::ApplyAttachedTerminalStep {
            primary_client_id,
            render_token: None,
            step,
            reply,
        })
        .await?
    }

    /// Applies a terminal step fenced by the exact frame that produced it.
    pub(in crate::host::async_runtime) async fn apply_attached_terminal_step_plan_for_frame(
        &self,
        primary_client_id: ClientId,
        render_token: Option<AsyncClientRenderToken>,
        step: AttachedTerminalClientStepPlan,
    ) -> Result<AttachedClientStepApplication> {
        self.request(|reply| AsyncRuntimeRequest::ApplyAttachedTerminalStep {
            primary_client_id,
            render_token,
            step,
            reply,
        })
        .await?
    }

    /// Runs the resize attached primary terminal operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    pub async fn resize_attached_primary_terminal(
        &self,
        primary_client_id: ClientId,
        size: Size,
    ) -> Result<Vec<PaneResizeUpdate>> {
        self.request(|reply| AsyncRuntimeRequest::ResizeAttachedPrimaryTerminal {
            primary_client_id,
            size,
            reply,
        })
        .await?
    }

    /// Runs the execute terminal command operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    #[cfg(test)]
    pub async fn execute_terminal_command(
        &self,
        primary_client_id: ClientId,
        input: String,
    ) -> Result<String> {
        self.request(|reply| AsyncRuntimeRequest::ExecuteTerminalCommand {
            primary_client_id,
            input,
            reply,
        })
        .await?
    }
    /// Refreshes cached provider metadata through actor-owned runtime state.
    pub async fn refresh_provider_info(&self) -> Result<String> {
        self.request(|reply| AsyncRuntimeRequest::RefreshProviderInfo { reply })
            .await?
    }

    /// Shows a primary-client modal display overlay through actor-owned state.
    #[cfg(test)]
    #[allow(
        dead_code,
        reason = "test-only adapter retained for focused boundary coverage"
    )]
    pub async fn show_primary_display_overlay(&self, lines: Vec<String>) -> Result<()> {
        self.request(|reply| AsyncRuntimeRequest::ShowPrimaryDisplayOverlay { lines, reply })
            .await?
    }

    /// Shows a primary-client recoverable error overlay through actor-owned state.
    pub async fn show_primary_error_overlay(&self, lines: Vec<String>) -> Result<()> {
        self.request(|reply| AsyncRuntimeRequest::ShowPrimaryErrorOverlay { lines, reply })
            .await?
    }

    /// Runs the execute agent shell command operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    #[cfg(test)]
    pub async fn execute_agent_shell_command(
        &self,
        primary_client_id: ClientId,
        input: String,
    ) -> Result<String> {
        self.request(|reply| AsyncRuntimeRequest::ExecuteAgentShellCommand {
            primary_client_id,
            input,
            reply,
        })
        .await?
    }

    /// Runs the pending agent provider tasks operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    #[cfg(test)]
    pub async fn pending_agent_provider_tasks(&self) -> Result<Vec<RuntimeAgentProviderTask>> {
        self.request(|reply| AsyncRuntimeRequest::PendingAgentProviderTasks { reply })
            .await?
    }

    /// Checks whether a provider worker should continue waiting for a turn.
    pub async fn agent_turn_is_running(&self, turn_id: &str) -> Result<bool> {
        let turn_id = turn_id.to_string();
        self.request(|reply| AsyncRuntimeRequest::AgentTurnIsRunning { turn_id, reply })
            .await?
    }

    #[cfg(test)]
    pub(crate) async fn provider_turn_state_and_ownership_for_tests(
        &self,
        turn_id: &str,
    ) -> Result<(Option<mez_agent::AgentTurnState>, (bool, bool))> {
        self.request(
            |reply| AsyncRuntimeRequest::ProviderTurnStateAndOwnershipForTests {
                turn_id: turn_id.to_owned(),
                reply,
            },
        )
        .await
    }

    #[cfg(test)]
    pub(super) async fn queued_provider_turns_for_tests(&self) -> Result<Vec<String>> {
        self.request(|reply| AsyncRuntimeRequest::QueuedProviderTurnsForTests { reply })
            .await
    }

    #[cfg(test)]
    pub(crate) async fn scheduler_reacquiring_for_tests(&self, turn_id: &str) -> Result<bool> {
        self.request(|reply| AsyncRuntimeRequest::SchedulerReacquiringForTests {
            turn_id: turn_id.to_owned(),
            reply,
        })
        .await
    }

    #[cfg(test)]
    pub(crate) async fn external_publication_held_for_tests(
        &self,
        key: (String, String, String),
    ) -> Result<bool> {
        self.request(|reply| AsyncRuntimeRequest::ExternalPublicationHeldForTests { key, reply })
            .await
    }

    #[cfg(test)]
    pub(crate) async fn budget_turn_deadline_for_tests(
        &self,
        turn_id: &str,
    ) -> Result<Option<u64>> {
        self.request(|reply| AsyncRuntimeRequest::BudgetTurnDeadlineForTests {
            turn_id: turn_id.to_owned(),
            reply,
        })
        .await
    }

    #[cfg(test)]
    pub(crate) async fn retains_pane_action_for_tests(
        &self,
        turn_id: String,
        pane_id: String,
        expected: Box<mez_agent::AgentTurnExecution>,
    ) -> Result<bool> {
        self.request(|reply| AsyncRuntimeRequest::RetainsPaneActionForTests {
            turn_id,
            pane_id,
            expected,
            reply,
        })
        .await
    }

    #[cfg(test)]
    pub(crate) async fn pane_screen_text_for_tests(&self, pane_id: &str) -> Result<String> {
        self.request(|reply| AsyncRuntimeRequest::PaneScreenTextForTests {
            pane_id: pane_id.to_string(),
            reply,
        })
        .await
    }

    /// Park the exact held auxiliary, never its retained late expense owner.
    pub(crate) async fn park_budget_auxiliary_claim(
        &self,
        capture: crate::runtime::RuntimeBudgetHeldAttempt,
        waiter: std::sync::Weak<()>,
    ) -> Result<bool> {
        self.request(|reply| AsyncRuntimeRequest::ParkBudgetAuxiliaryClaim {
            capture,
            waiter,
            reply,
        })
        .await?
    }

    /// Read-only acceptance observation; never manufactures a park or task.
    #[cfg(test)]
    pub(crate) async fn budget_title_claim_is_quiescent(
        &self,
        conversation: String,
    ) -> Result<bool> {
        self.request(|reply| AsyncRuntimeRequest::BudgetTitleClaimIsQuiescent {
            conversation,
            reply,
        })
        .await?
    }

    /// Read-only acceptance observation of the existing memory claim.
    #[cfg(test)]
    pub(crate) async fn budget_remember_claim_is_quiescent(&self, pane: String) -> Result<bool> {
        self.request(|reply| AsyncRuntimeRequest::BudgetRememberClaimIsQuiescent { pane, reply })
            .await?
    }

    /// Observe only the actual parked compaction allocation.
    #[cfg(test)]
    pub(crate) async fn budget_compaction_claim_is_quiescent(
        &self,
        pane: String,
        generation: u64,
    ) -> Result<bool> {
        self.request(
            |reply| AsyncRuntimeRequest::BudgetCompactionClaimIsQuiescent {
                pane,
                generation,
                reply,
            },
        )
        .await?
    }

    /// Adopt original auxiliary resume, never native send permission.
    pub(crate) async fn resume_budget_auxiliary_claim(
        &self,
        capture: crate::runtime::RuntimeBudgetHeldAttempt,
    ) -> Result<bool> {
        self.request(|reply| AsyncRuntimeRequest::ResumeBudgetAuxiliaryClaim { capture, reply })
            .await?
    }

    /// Observe older ordering custody; this grants no native send permission.
    pub(crate) async fn budget_initial_admission_contended(
        &self,
        work: crate::runtime::RuntimeBudgetAttemptWork,
    ) -> Result<bool> {
        self.request(|reply| AsyncRuntimeRequest::BudgetInitialAdmissionContended { work, reply })
            .await?
    }

    /// Request ordering only, retaining both tokens in the original producer.
    pub(crate) async fn select_budget_reconsideration(
        &self,
        capture: crate::runtime::RuntimeBudgetHeldAttempt,
        future: std::sync::Weak<()>,
        window: std::sync::Weak<()>,
    ) -> Result<bool> {
        self.request(|reply| AsyncRuntimeRequest::SelectBudgetReconsideration {
            capture,
            future,
            window,
            reply,
        })
        .await?
    }

    /// Adopt scheduler parking and original-key cancellation together. A false
    /// reply is provably unmutated timer pressure; callers retain and pace the
    /// same capture. Dropped replies are not authorization or retirement proof.
    pub(crate) async fn park_budget_provider_claim(
        &self,
        agent_id: AgentId,
        turn_id: String,
        generation: u64,
        capture: impl Into<crate::runtime::RuntimeBudgetProviderCapture>,
    ) -> Result<bool> {
        self.request(|reply| AsyncRuntimeRequest::ParkBudgetProviderClaim {
            agent_id,
            turn_id,
            generation,
            capture: capture.into(),
            reply,
        })
        .await?
    }

    /// Return true only after fair selection and original timer rearm adoption.
    /// The original future still needs fresh native authorization before send.
    pub(crate) async fn reacquire_budget_provider_claim(
        &self,
        agent_id: AgentId,
        turn_id: String,
        generation: u64,
        capture: impl Into<crate::runtime::RuntimeBudgetProviderCapture>,
    ) -> Result<bool> {
        self.request(|reply| AsyncRuntimeRequest::ReacquireBudgetProviderClaim {
            agent_id,
            turn_id,
            generation,
            capture: capture.into(),
            reply,
        })
        .await?
    }

    /// Queues a provider-poll timer when pending provider work exists and no
    /// provider-poll generation is already scheduled.
    pub async fn queue_provider_poll_timer_if_needed(
        &self,
        generation: u64,
        delay_ms: u64,
    ) -> Result<bool> {
        self.request(
            |reply| AsyncRuntimeRequest::QueueProviderPollTimerIfNeeded {
                generation,
                delay_ms,
                reply,
            },
        )
        .await?
    }

    /// Runs the claim configured agent provider task operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    pub async fn claim_configured_agent_provider_task(
        &self,
        agent_id: AgentId,
        turn_id: String,
    ) -> Result<Option<RuntimeAgentProviderDispatch>> {
        let Some(preparation) = self
            .request(
                |reply| AsyncRuntimeRequest::PrepareConfiguredAgentProviderTask {
                    agent_id: agent_id.clone(),
                    turn_id: turn_id.clone(),
                    reply,
                },
            )
            .await??
        else {
            return Ok(None);
        };
        let preparation =
            super::RuntimeSessionService::execute_agent_provider_preparation(preparation).await;
        self.request(
            |reply| AsyncRuntimeRequest::ClaimConfiguredAgentProviderTask {
                agent_id,
                turn_id,
                preparation,
                reply,
            },
        )
        .await?
    }

    /// Triggers an actual serialized actor panic in isolated ownership tests.
    /// No production or wire request exposes this seam; reply loss is returned.
    #[cfg(test)]
    pub(crate) async fn panic_for_tests(&self) -> Result<()> {
        self.request(|reply| AsyncRuntimeRequest::PanicForTests { reply })
            .await
    }

    /// Seeds an ordinary append without bypassing the service's sequence ledger.
    #[cfg(test)]
    pub(crate) async fn queue_service_transcript_for_tests(
        &self,
        effect: RuntimeSideEffect,
    ) -> Result<usize> {
        self.request(|reply| AsyncRuntimeRequest::QueueServiceTranscriptForTests { effect, reply })
            .await?
    }

    /// Observes exact actor-side claim retention, including blocked claims.
    /// Disk append completion alone cannot prove that the ACK retired the claim.
    #[cfg(test)]
    pub(crate) async fn owns_transcript_claim_for_tests(
        &self,
        batch: crate::storage::transcript::TranscriptAppendBatch,
        path: std::path::PathBuf,
    ) -> Result<bool> {
        self.request(|reply| AsyncRuntimeRequest::OwnsTranscriptClaimForTests {
            batch,
            path,
            reply,
        })
        .await
    }

    /// Reports whether the next bounded writer drain can claim a matching row.
    #[cfg(test)]
    pub(crate) async fn has_ready_transcript_append_for_tests(
        &self,
        limit: usize,
        matches: impl Fn(&mez_agent::transcript::TranscriptEntry) -> bool + Send + 'static,
    ) -> Result<bool> {
        self.request(
            |reply| AsyncRuntimeRequest::HasReadyTranscriptAppendForTests {
                limit,
                matches: Box::new(matches),
                reply,
            },
        )
        .await
    }

    /// Installs a deterministic provider claim for actor-level regression tests.
    #[cfg(test)]
    pub(crate) async fn record_claimed_agent_provider_task_for_tests(
        &self,
        turn_id: String,
        generation: u64,
    ) -> Result<()> {
        self.request(
            |reply| AsyncRuntimeRequest::RecordClaimedAgentProviderTaskForTests {
                turn_id,
                generation,
                reply,
            },
        )
        .await?
    }

    /// Expedites matching retained phases only; native writer observation is
    /// still required. Publication callers remain staged, not model actions.
    #[cfg_attr(
        not(test),
        allow(dead_code, reason = "policy publisher remains staged")
    )]
    pub(crate) async fn notice_budget_policy_change(
        &self,
        notice: crate::runtime::RuntimeBudgetPolicyNotice,
    ) -> Result<()> {
        self.request(|reply| AsyncRuntimeRequest::NoticeBudgetPolicyChange { notice, reply })
            .await?
    }

    #[cfg(test)]
    pub(crate) async fn defer_budget_persistence_reoffer_for_tests(
        &self,
        turn_id: &str,
    ) -> Result<()> {
        self.request(
            |reply| AsyncRuntimeRequest::DeferBudgetPersistenceReofferForTests {
                turn_id: turn_id.to_owned(),
                reply,
            },
        )
        .await
    }

    /// Observes one retained budget-held provider source without preparing inference.
    pub(crate) async fn refresh_held_provider_budget_activity(&self) -> Result<()> {
        if let Some(work) = self
            .request(|reply| AsyncRuntimeRequest::PrepareHeldProviderBudgetActivity { reply })
            .await?
        {
            self.observe_budget_activity(work, true).await?;
        }
        self.claim_budget_action_readiness().await
    }

    #[cfg(test)]
    pub(crate) async fn fill_budget_readiness_timer_lane_for_tests(&self) -> Result<()> {
        self.request(|reply| AsyncRuntimeRequest::FillBudgetReadinessTimerLaneForTests { reply })
            .await
    }

    #[cfg(test)]
    pub(crate) async fn replace_budget_readiness_command_for_tests(
        &self,
        turn_id: &str,
        command: String,
    ) -> Result<String> {
        self.request(
            |reply| AsyncRuntimeRequest::ReplaceBudgetReadinessCommandForTests {
                turn_id: turn_id.to_owned(),
                command,
                reply,
            },
        )
        .await
    }

    #[cfg(test)]
    pub(crate) async fn redispatch_stored_shell_for_tests(&self, turn_id: &str) -> Result<bool> {
        self.request(|reply| AsyncRuntimeRequest::RedispatchStoredShellForTests {
            turn_id: turn_id.to_owned(),
            reply,
        })
        .await?
    }

    /// Hold the actual joined writer result while replacing just the typed
    /// command, leaving its ID, summary, raw response and result intact.
    #[cfg(test)]
    pub(crate) async fn finish_changed_budget_readiness_action_for_tests(
        &self,
        turn_id: &str,
    ) -> Result<()> {
        let work = self
            .request(|reply| AsyncRuntimeRequest::PrepareBudgetActionReadiness { reply })
            .await?
            .unwrap();
        let claim = tokio::task::spawn_blocking(move || work.execute())
            .await
            .unwrap();
        assert!(claim.writer_claimed_for_tests());
        let original = self
            .replace_budget_readiness_command_for_tests(turn_id, "printf replacement".into())
            .await?;
        let outcome = self
            .request(|reply| AsyncRuntimeRequest::FinishBudgetActionReadiness { claim, reply })
            .await;
        self.replace_budget_readiness_command_for_tests(turn_id, original)
            .await?;
        outcome?
    }

    async fn claim_budget_action_readiness(&self) -> Result<()> {
        let Some(work) = self
            .request(|reply| AsyncRuntimeRequest::PrepareBudgetActionReadiness { reply })
            .await?
        else {
            return Ok(());
        };
        let failure = work.failure_capture();
        match tokio::task::spawn_blocking(move || work.execute()).await {
            Ok(claim) => {
                self.request(|reply| AsyncRuntimeRequest::FinishBudgetActionReadiness {
                    claim,
                    reply,
                })
                .await??;
            }
            Err(_) => {
                self.request(|reply| AsyncRuntimeRequest::FailBudgetActivityRead {
                    failure,
                    reply,
                })
                .await?;
            }
        }
        Ok(())
    }

    /// Reobserves coherent known expense/policy through the original binding.
    /// This read is not a permit: the actor still validates the current effect
    /// owner, and another same-root outstanding query keeps claims inhibited.
    #[cfg(test)]
    pub(crate) async fn reconcile_budget_activity(&self, turn_id: &str) -> Result<bool> {
        self.reconcile_budget_activity_for_tests(turn_id, false)
            .await
    }

    /// Refresh the shared deny-only projection without pumping the scheduler.
    /// The completion waiter still owns parking and fair reacquisition.
    pub(crate) async fn refresh_completion_budget_activity(&self, turn_id: &str) -> Result<bool> {
        self.read_budget_activity_for_turn(turn_id, false).await
    }

    /// Uses the production adoption path, optionally waking the live scheduler.
    #[cfg(test)]
    pub(crate) async fn reconcile_budget_activity_for_tests(
        &self,
        turn_id: &str,
        wake_provider: bool,
    ) -> Result<bool> {
        self.read_budget_activity_for_turn(turn_id, wake_provider)
            .await
    }

    async fn read_budget_activity_for_turn(
        &self,
        turn_id: &str,
        wake_provider: bool,
    ) -> Result<bool> {
        let preparation = self.prepare_budget_activity_for_turn(turn_id).await?;
        let work = match preparation {
            crate::runtime::RuntimeBudgetActivityPreparation::Disabled => return Ok(true),
            crate::runtime::RuntimeBudgetActivityPreparation::Refused => return Ok(false),
            crate::runtime::RuntimeBudgetActivityPreparation::Read(work) => work,
        };
        self.observe_budget_activity(work, wake_provider).await
    }

    pub(crate) async fn prepare_budget_activity_for_turn(
        &self,
        turn_id: &str,
    ) -> Result<crate::runtime::RuntimeBudgetActivityPreparation> {
        self.request(|reply| AsyncRuntimeRequest::PrepareBudgetActivityRead {
            turn_id: turn_id.to_owned(),
            reply,
        })
        .await
    }

    #[cfg(test)]
    pub(crate) async fn apply_budget_activity_read_for_tests(
        &self,
        read: Box<crate::runtime::RuntimeBudgetActivityRead>,
    ) -> Result<bool> {
        self.request(|reply| AsyncRuntimeRequest::ApplyBudgetActivityRead {
            read,
            wake_provider: false,
            reply,
        })
        .await?
    }

    #[cfg(test)]
    pub(crate) async fn budget_activity_has_only_numeric_hold_for_tests(
        &self,
        turn_id: &str,
    ) -> Result<bool> {
        self.request(
            |reply| AsyncRuntimeRequest::BudgetActivityHasOnlyNumericHoldForTests {
                turn_id: turn_id.to_owned(),
                reply,
            },
        )
        .await
    }

    #[cfg(test)]
    pub(crate) async fn sweep_parked_provider_budget_activity_for_tests(
        &self,
        member: crate::storage::token_usage::budget::membership::BudgetMembership,
    ) -> Result<bool> {
        self.request(
            |reply| AsyncRuntimeRequest::SweepParkedProviderBudgetActivityForTests {
                member,
                reply,
            },
        )
        .await
    }

    #[cfg(test)]
    pub(crate) async fn budget_activity_observed_limits_for_tests(
        &self,
        turn_id: &str,
    ) -> Result<Option<mez_agent::token_budget::BudgetLimits>> {
        self.request(
            |reply| AsyncRuntimeRequest::BudgetActivityObservedLimitsForTests {
                turn_id: turn_id.to_owned(),
                reply,
            },
        )
        .await
    }

    #[cfg(test)]
    pub(crate) async fn native_shell_join_pending_for_tests(
        &self,
        root: (String, String),
    ) -> Result<bool> {
        self.request(|reply| AsyncRuntimeRequest::NativeShellJoinPendingForTests { root, reply })
            .await
    }

    #[cfg(test)]
    pub(crate) async fn budget_capability_lift_evidence_for_tests(
        &self,
        turn_id: &str,
    ) -> Result<(bool, bool)> {
        self.request(
            |reply| AsyncRuntimeRequest::BudgetCapabilityLiftEvidenceForTests {
                turn_id: turn_id.to_owned(),
                reply,
            },
        )
        .await
    }

    async fn observe_budget_activity(
        &self,
        work: Box<crate::runtime::RuntimeBudgetActivityWork>,
        wake_provider: bool,
    ) -> Result<bool> {
        let failure = work.failure_capture();
        match tokio::task::spawn_blocking(move || work.execute()).await {
            Ok(read) => {
                self.request(|reply| AsyncRuntimeRequest::ApplyBudgetActivityRead {
                    read,
                    wake_provider,
                    reply,
                })
                .await?
            }
            Err(_) => {
                self.request(|reply| AsyncRuntimeRequest::FailBudgetActivityRead {
                    failure,
                    reply,
                })
                .await?;
                Ok(false)
            }
        }
    }

    /// Observes (joined without outcome, raw present) for the exact detached attempt.
    #[cfg(test)]
    pub(crate) async fn detached_external_receipt_for_tests(
        &self,
        key: (String, String, String),
        root: (String, String),
    ) -> Result<Option<(bool, bool)>> {
        self.request(
            |reply| AsyncRuntimeRequest::DetachedExternalReceiptForTests { key, root, reply },
        )
        .await
    }

    #[cfg(test)]
    pub(crate) async fn budget_mcp_schema_probe_for_tests(
        &self,
        turn: String,
        action: String,
        server: String,
        refresh: bool,
    ) -> Result<(bool, bool)> {
        self.request(|reply| AsyncRuntimeRequest::BudgetMcpSchemaProbeForTests {
            turn,
            action,
            server,
            refresh,
            reply,
        })
        .await?
    }

    /// Fault/observation seam only; never supplies execution or replay authority.
    #[cfg(test)]
    pub(crate) async fn provider_persistence_audit_probe_for_tests(
        &self,
        expected: crate::runtime::RuntimeAgentProviderPersistenceOutcome,
        audit_path: Option<std::path::PathBuf>,
    ) -> Result<bool> {
        self.request(
            |reply| AsyncRuntimeRequest::ProviderPersistenceAuditProbeForTests {
                expected: Box::new(expected),
                audit_path,
                reply,
            },
        )
        .await
    }

    /// Fixture-only binding loss while the original persistence phase remains.
    #[cfg(test)]
    pub(crate) async fn replace_persistence_binding_for_tests(
        &self,
        pane: String,
        conversation: String,
    ) -> Result<()> {
        self.request(
            |reply| AsyncRuntimeRequest::ReplacePersistenceBindingForTests {
                pane,
                conversation,
                reply,
            },
        )
        .await?
    }

    #[cfg(test)]
    pub(crate) async fn inject_budget_activity_fault(
        &self,
        turn_id: String,
        panic_reader: bool,
    ) -> Result<()> {
        self.request(|reply| AsyncRuntimeRequest::InjectBudgetActivityFault {
            turn_id,
            panic_reader,
            reply,
        })
        .await
    }

    /// Transfers one original persistence phase through the sealed writer claim.
    pub(crate) async fn claim_budget_persistence_work(
        &self,
        work: Box<crate::runtime::RuntimeAgentProviderPersistenceWork>,
    ) -> Result<Option<Box<crate::runtime::RuntimeAgentProviderPersistenceWork>>> {
        if work.budget_claim.is_none() {
            return Ok(Some(work));
        }
        let preparation = self.prepare_budget_persistence_work(work).await?;
        let crate::runtime::RuntimeBudgetNativeClaimPreparation::Work(work) = preparation else {
            return Ok(None);
        };
        let failure = work.failure_capture();
        match tokio::task::spawn_blocking(move || work.execute()).await {
            Ok(claim) => self.finish_budget_persistence_work(claim).await,
            Err(_) => {
                self.request(|reply| AsyncRuntimeRequest::FailBudgetActivityRead {
                    failure,
                    reply,
                })
                .await?;
                Ok(None)
            }
        }
    }

    /// Prepares only; the supervised phase retains the returned reader's raw
    /// handle independently before observing it. No grant is transferred here.
    pub(in crate::host::async_runtime) async fn prepare_budget_persistence_work(
        &self,
        work: Box<crate::runtime::RuntimeAgentProviderPersistenceWork>,
    ) -> Result<crate::runtime::RuntimeBudgetNativeClaimPreparation> {
        self.request(|reply| AsyncRuntimeRequest::PrepareBudgetPersistenceClaim { work, reply })
            .await
    }

    /// Ordinary exact actor transfer, never called by reader retirement.
    pub(in crate::host::async_runtime) async fn finish_budget_persistence_work(
        &self,
        claim: Box<crate::runtime::RuntimeBudgetNativeClaim>,
    ) -> Result<Option<Box<crate::runtime::RuntimeAgentProviderPersistenceWork>>> {
        use super::super::actor_types::BudgetPersistenceDispatch;
        match self.transfer_budget_persistence_work(claim).await? {
            Some(BudgetPersistenceDispatch::Provider(work)) => Ok(Some(work)),
            Some(BudgetPersistenceDispatch::Fork(work)) => {
                super::super::persistence_retirement::execute_ordered_fork(self, work).await?;
                Ok(None)
            }
            None => Ok(None),
        }
    }

    /// Returns the original ordered work, without performing any storage.
    pub(in crate::host::async_runtime) async fn transfer_budget_persistence_work(
        &self,
        claim: Box<crate::runtime::RuntimeBudgetNativeClaim>,
    ) -> Result<Option<super::super::actor_types::BudgetPersistenceDispatch>> {
        self.request(|reply| AsyncRuntimeRequest::FinishBudgetPersistenceClaim { claim, reply })
            .await?
    }

    /// Sends the original completion without transferring destructive custody.
    pub(in crate::host::async_runtime) async fn adopt_ordered_fork(
        &self,
        publication: &mut crate::runtime::RuntimeOrderedForkPublication,
    ) -> Result<crate::runtime::RuntimeOrderedForkDecision> {
        let child = publication
            .child
            .take()
            .ok_or_else(|| MezError::invalid_state("ordered fork completion already consumed"))?;
        self.request(|reply| AsyncRuntimeRequest::AdoptOrderedFork {
            turn: publication.turn_id.clone(),
            issuance: publication.issuance.clone(),
            child: Box::new(child),
            result: publication.result.clone(),
            reply,
        })
        .await
    }

    /// Retires original read bookkeeping after an observed reader JoinError.
    pub(in crate::host::async_runtime) async fn fail_budget_persistence_reader(
        &self,
        failure: crate::runtime::RuntimeBudgetActivityFailure,
    ) -> Result<bool> {
        self.request(|reply| AsyncRuntimeRequest::FailBudgetActivityRead { failure, reply })
            .await
    }

    /// Claims one approved network or MCP action for worker execution.
    pub async fn claim_approved_external_action(
        &self,
        turn_id: String,
        action_id: String,
    ) -> Result<Option<RuntimeApprovedExternalActionDispatch>> {
        match self
            .prepare_budget_external_claim(turn_id.clone(), action_id.clone())
            .await?
        {
            crate::runtime::RuntimeBudgetNativeClaimPreparation::Refused => return Ok(None),
            crate::runtime::RuntimeBudgetNativeClaimPreparation::Work(work) => {
                let failure = work.failure_capture();
                return match tokio::task::spawn_blocking(move || work.execute()).await {
                    Ok(claim) => self.finish_budget_external_claim(claim).await,
                    Err(_) => {
                        self.request(|reply| AsyncRuntimeRequest::FailBudgetActivityRead {
                            failure,
                            reply,
                        })
                        .await?;
                        Ok(None)
                    }
                };
            }
            crate::runtime::RuntimeBudgetNativeClaimPreparation::Disabled => {}
        }
        self.request(|reply| AsyncRuntimeRequest::ClaimApprovedExternalAction {
            turn_id,
            action_id,
            reply,
        })
        .await?
    }

    pub(crate) async fn prepare_budget_external_claim(
        &self,
        turn_id: String,
        action_id: String,
    ) -> Result<crate::runtime::RuntimeBudgetNativeClaimPreparation> {
        self.request(|reply| AsyncRuntimeRequest::PrepareBudgetExternalClaim {
            turn_id,
            action_id,
            reply,
        })
        .await?
    }

    pub(crate) async fn finish_budget_external_claim(
        &self,
        claim: Box<crate::runtime::RuntimeBudgetNativeClaim>,
    ) -> Result<Option<RuntimeApprovedExternalActionDispatch>> {
        self.request(|reply| AsyncRuntimeRequest::FinishBudgetExternalClaim { claim, reply })
            .await?
    }

    /// Claims one authorized native shell action for worker execution.
    pub async fn claim_native_shell_action(
        &self,
        turn_id: String,
        action_id: String,
    ) -> Result<Option<RuntimeNativeShellDispatch>> {
        let preparation = self
            .prepare_budget_native_shell_claim(turn_id.clone(), action_id.clone())
            .await?;
        match preparation {
            crate::runtime::RuntimeBudgetNativeClaimPreparation::Refused => return Ok(None),
            crate::runtime::RuntimeBudgetNativeClaimPreparation::Work(work) => {
                let failure = work.failure_capture();
                return match tokio::task::spawn_blocking(move || work.execute()).await {
                    Ok(claim) => self.finish_budget_native_shell_claim(claim).await,
                    Err(_) => {
                        self.request(|reply| AsyncRuntimeRequest::FailBudgetActivityRead {
                            failure,
                            reply,
                        })
                        .await?;
                        Ok(None)
                    }
                };
            }
            crate::runtime::RuntimeBudgetNativeClaimPreparation::Disabled => {}
        }
        self.request(|reply| AsyncRuntimeRequest::ClaimNativeShellAction {
            turn_id,
            action_id,
            reply,
        })
        .await?
    }

    /// Captures only an exact original offer; this is not a native claim yet.
    pub(crate) async fn prepare_budget_native_shell_claim(
        &self,
        turn_id: String,
        action_id: String,
    ) -> Result<crate::runtime::RuntimeBudgetNativeClaimPreparation> {
        self.request(|reply| AsyncRuntimeRequest::PrepareBudgetNativeClaim {
            turn_id,
            action_id,
            reply,
        })
        .await
    }

    /// Transfers one sealed native claim after the writer lock has been released.
    pub(crate) async fn finish_budget_native_shell_claim(
        &self,
        claim: Box<crate::runtime::RuntimeBudgetNativeClaim>,
    ) -> Result<Option<RuntimeNativeShellDispatch>> {
        self.request(|reply| AsyncRuntimeRequest::FinishBudgetNativeClaim { claim, reply })
            .await?
    }

    /// Recovers original filesystem tokens/allocations for the sole provider
    /// driver after lost offers or monitor/service replacement. No work is issued.
    pub(crate) async fn recover_native_filesystem_producers(
        &self,
    ) -> Result<
        Vec<(
            crate::runtime::RuntimeNativeFilesystemOffer,
            Option<crate::runtime::native_filesystem::NativeFilesystemProducer>,
        )>,
    > {
        self.request(|reply| AsyncRuntimeRequest::RecoverNativeFilesystemProducers { reply })
            .await
    }

    /// Claims into shared custody created before this future is polled.
    pub(crate) async fn claim_native_filesystem_producer(
        &self,
        producer: crate::runtime::native_filesystem::NativeFilesystemProducer,
    ) -> Result<bool> {
        if !producer.has_budget_claim().await {
            let preparation = self
                .request(|reply| AsyncRuntimeRequest::ClaimNativeFilesystemProducer {
                    producer: producer.clone(),
                    reply,
                })
                .await??;
            match preparation {
                crate::runtime::RuntimeBudgetFilesystemClaimPreparation::Complete(accepted) => {
                    return Ok(accepted);
                }
                crate::runtime::RuntimeBudgetFilesystemClaimPreparation::Refused => {
                    return Ok(false);
                }
                crate::runtime::RuntimeBudgetFilesystemClaimPreparation::Work(work) => {
                    if !producer.start_budget_claim(work).await? {
                        return Ok(false);
                    }
                }
            }
        }
        match producer.observe_budget_claim().await {
            Ok(Some(claim)) => self.finish_budget_filesystem_claim(producer, claim).await,
            Ok(None) => Ok(false),
            Err(failure) => {
                self.request(|reply| AsyncRuntimeRequest::FailBudgetActivityRead {
                    failure,
                    reply,
                })
                .await?;
                Ok(false)
            }
        }
    }

    /// Transfers only an already sealed writer claim to its exact enrolled
    /// producer; the actor installs dispatch before returning acceptance.
    pub(crate) async fn finish_budget_filesystem_claim(
        &self,
        producer: crate::runtime::native_filesystem::NativeFilesystemProducer,
        claim: Box<crate::runtime::RuntimeBudgetNativeClaim>,
    ) -> Result<bool> {
        self.request(|reply| AsyncRuntimeRequest::FinishBudgetFilesystemClaim {
            producer,
            claim,
            reply,
        })
        .await?
    }

    /// Captures only actual original queued refusal, never worker/join evidence.
    pub(crate) async fn refuse_native_filesystem_producer(
        &self,
        producer: crate::runtime::native_filesystem::NativeFilesystemProducer,
    ) -> Result<Option<crate::runtime::native_filesystem::NativeFilesystemRefusal>> {
        self.request(
            |reply| AsyncRuntimeRequest::RefuseNativeFilesystemProducer { producer, reply },
        )
        .await?
    }

    /// Accepts original no-dispatch canonical/storage handoff before reply.
    pub(crate) async fn transfer_refused_native_filesystem_producer(
        &self,
        producer: crate::runtime::native_filesystem::NativeFilesystemProducer,
        storage: crate::runtime::native_filesystem::NativeFilesystemArchiveSettlement,
    ) -> Result<Option<crate::runtime::native_filesystem::NativeFilesystemRefusalTransfer>> {
        self.request(
            |reply| AsyncRuntimeRequest::TransferRefusedNativeFilesystemProducer {
                producer,
                storage,
                reply,
            },
        )
        .await?
    }

    /// Transfers the exact registered joined producer under current original
    /// storage. The actor retains its opaque acknowledgement before replying.
    pub(crate) async fn transfer_native_filesystem_producer(
        &self,
        producer: crate::runtime::native_filesystem::NativeFilesystemProducer,
        storage: crate::runtime::native_filesystem::NativeFilesystemArchiveSettlement,
    ) -> Result<Option<crate::runtime::native_filesystem::NativeFilesystemTransfer>> {
        self.request(
            |reply| AsyncRuntimeRequest::TransferNativeFilesystemProducer {
                producer,
                storage,
                reply,
            },
        )
        .await?
    }

    /// Requests only actual original verifier evidence, not a supplied success.
    pub(crate) async fn classify_native_filesystem_archive_storage(
        &self,
        source: crate::runtime::native_filesystem::NativeFilesystemArchiveAcceptance,
    ) -> Result<crate::runtime::native_filesystem::NativeFilesystemArchiveObservation> {
        self.request(
            |reply| AsyncRuntimeRequest::ObserveNativeFilesystemArchiveStorage { source, reply },
        )
        .await?
    }

    #[cfg(test)]
    pub(crate) async fn observe_native_filesystem_archive_storage(
        &self,
        source: crate::runtime::native_filesystem::NativeFilesystemArchiveAcceptance,
    ) -> Result<Option<crate::runtime::native_filesystem::NativeFilesystemArchiveSettlement>> {
        self.classify_native_filesystem_archive_storage(source)
            .await?
            .into_settlement()
    }

    /// Checks original source/storage freshness without authorizing raw release.
    pub(crate) async fn validate_native_filesystem_archive_settlement(
        &self,
        settlement: crate::runtime::native_filesystem::NativeFilesystemArchiveSettlement,
    ) -> Result<bool> {
        self.request(
            |reply| AsyncRuntimeRequest::ValidateNativeFilesystemArchiveSettlement {
                settlement,
                reply,
            },
        )
        .await?
    }

    /// Rechecks original canonical source rather than trusting a cached gate.
    /// The returned bool is freshness only, never producer-transfer authority.
    pub(crate) async fn validate_native_filesystem_archive(
        &self,
        acceptance: crate::runtime::native_filesystem::NativeFilesystemArchiveAcceptance,
    ) -> Result<bool> {
        self.request(
            |reply| AsyncRuntimeRequest::ValidateNativeFilesystemArchive { acceptance, reply },
        )
        .await?
    }

    /// Requests original checked archive evidence without supplying acceptance.
    /// No producer custody crosses this transport reply or a lost receiver.
    pub(crate) async fn prepare_native_filesystem_archive(
        &self,
        attempt: crate::runtime::native_filesystem::NativeFilesystemAttempt,
    ) -> Result<Option<crate::runtime::native_filesystem::NativeFilesystemArchiveAcceptance>> {
        use crate::runtime::native_filesystem::NativeFilesystemProjection;
        match self
            .request(
                |reply| AsyncRuntimeRequest::PrepareNativeFilesystemArchive {
                    attempt,
                    producer: None,
                    reply,
                },
            )
            .await??
        {
            NativeFilesystemProjection::Advanced(source) => Ok(source),
            NativeFilesystemProjection::RetainedAuditFailure(error)
            | NativeFilesystemProjection::RetainedHookDiagnosticRefusal(error)
            | NativeFilesystemProjection::RetainedArchiveAppendRefusal(error) => Err(error),
        }
    }

    /// Projects joined facts and checks archive admission in one actor request.
    pub(crate) async fn prepare_joined_filesystem_archive(
        &self,
        producer: &crate::runtime::native_filesystem::NativeFilesystemProducer,
    ) -> Result<
        crate::runtime::native_filesystem::NativeFilesystemProjection<
            Option<crate::runtime::native_filesystem::NativeFilesystemArchiveAcceptance>,
        >,
    > {
        self.request(
            |reply| AsyncRuntimeRequest::PrepareNativeFilesystemArchive {
                attempt: producer.attempt().clone(),
                producer: Some(producer.clone()),
                reply,
            },
        )
        .await?
    }

    /// Offers cumulative display data without blocking an effect worker. The
    /// producer retains the same prefix if this bounded actor lane is full.
    pub(crate) fn try_native_filesystem_progress(
        &self,
        delivery: crate::runtime::native_filesystem::NativeFilesystemProgress,
    ) {
        let _ = self.sender.try_send(AsyncRuntimeRequestEnvelope::new(
            AsyncRuntimeRequest::NativeFilesystemProgress { delivery },
        ));
    }

    /// Reads current actor-authorized scopes for a bounded typed preparation.
    pub(crate) async fn native_filesystem_scopes(
        &self,
        attempt: crate::runtime::native_filesystem::NativeFilesystemAttempt,
        identity: std::sync::Arc<mez_agent::native_action::NativeCommitIdentity>,
        phase: mez_agent::native_action::NativePatchPhase,
        path: String,
    ) -> Result<mez_agent::permissions::PathScopes> {
        self.request(|reply| AsyncRuntimeRequest::NativeFilesystemScopes {
            attempt,
            identity,
            phase,
            path,
            reply,
        })
        .await?
    }

    /// Requests a noncloneable endpoint admission from the current actor owner.
    pub(crate) async fn native_filesystem_commit(
        &self,
        attempt: crate::runtime::native_filesystem::NativeFilesystemAttempt,
        identity: std::sync::Arc<mez_agent::native_action::NativeCommitIdentity>,
        proposal: std::sync::Arc<crate::runtime::native_filesystem::NativePatchCommitProposal>,
    ) -> Result<crate::runtime::native_filesystem::NativePatchCommitLease> {
        self.request(|reply| AsyncRuntimeRequest::NativeFilesystemCommit {
            attempt,
            identity,
            proposal,
            reply,
        })
        .await?
    }

    /// Acknowledges raw actor custody only; canonical/durable settlement remains.
    #[cfg(test)]
    pub(crate) async fn retain_native_filesystem_outcome(
        &self,
        attempt: crate::runtime::native_filesystem::NativeFilesystemAttempt,
        outcome: std::sync::Arc<crate::runtime::native_filesystem::NativePatchWorkerOutcome>,
    ) -> Result<bool> {
        self.request(|reply| AsyncRuntimeRequest::RetainNativeFilesystemOutcome {
            attempt,
            outcome,
            reply,
        })
        .await?
    }

    /// Commits raw-owned filesystem facts to original canonical execution/context.
    /// This reply does not acknowledge audit, publication or archive transfer.
    pub(crate) async fn project_native_filesystem_completion(
        &self,
        attempt: crate::runtime::native_filesystem::NativeFilesystemAttempt,
    ) -> Result<bool> {
        use crate::runtime::native_filesystem::NativeFilesystemProjection;
        match self
            .request(
                |reply| AsyncRuntimeRequest::ProjectNativeFilesystemCompletion {
                    attempt,
                    producer: None,
                    reply,
                },
            )
            .await??
        {
            NativeFilesystemProjection::Advanced(advanced) => Ok(advanced),
            NativeFilesystemProjection::RetainedAuditFailure(error)
            | NativeFilesystemProjection::RetainedHookDiagnosticRefusal(error)
            | NativeFilesystemProjection::RetainedArchiveAppendRefusal(error) => Err(error),
        }
    }

    /// Observes original joined projection. Channel and unqualified reducer
    /// failures are errors; retained audit failure is separately classified.
    #[cfg(test)]
    pub(crate) async fn project_joined_filesystem_completion(
        &self,
        producer: &crate::runtime::native_filesystem::NativeFilesystemProducer,
    ) -> Result<crate::runtime::native_filesystem::NativeFilesystemProjection> {
        self.request(
            |reply| AsyncRuntimeRequest::ProjectNativeFilesystemCompletion {
                attempt: producer.attempt().clone(),
                producer: Some(producer.clone()),
                reply,
            },
        )
        .await?
    }

    /// Returns one approved external-action result to actor-owned state.
    pub(in crate::host::async_runtime) async fn complete_approved_external_action(
        &self,
        outcome: RuntimeApprovedExternalActionOutcome,
    ) -> Result<crate::host::async_runtime::actor_types::ExternalActionCompletion> {
        self.request(|reply| AsyncRuntimeRequest::CompleteApprovedExternalAction { outcome, reply })
            .await?
    }

    /// Submits joined original custody, not caller-supplied result bytes.
    #[cfg(test)]
    pub(crate) async fn complete_joined_budget_external_action(
        &self,
        key: (String, String, String),
        custody: crate::runtime::RuntimeExternalBudgetCustody,
    ) -> Result<bool> {
        use crate::host::async_runtime::actor_types::ExternalActionCompletion;

        let (_, reply) = self
            .submit_joined_budget_external_action(key, custody)
            .await?;
        match reply.await.map_err(|_| {
            MezError::invalid_state("async runtime session actor reply was dropped")
        })?? {
            ExternalActionCompletion::Applied(applied) => Ok(applied),
            ExternalActionCompletion::RetainedAuditRefusal(error) => Err(error),
        }
    }

    /// Starts one exact delivery. Reducer return and transcript admission are
    /// distinct milestones, and neither is the archive append acknowledgement.
    pub(in crate::host::async_runtime) async fn submit_joined_budget_external_action(
        &self,
        key: (String, String, String),
        custody: crate::runtime::RuntimeExternalBudgetCustody,
    ) -> Result<(
        oneshot::Receiver<()>,
        oneshot::Receiver<
            Result<crate::host::async_runtime::actor_types::ExternalActionCompletion>,
        >,
    )> {
        let (adopted, adoption) = oneshot::channel();
        let (reply, response) = oneshot::channel();
        self.sender
            .send(AsyncRuntimeRequestEnvelope::new(
                AsyncRuntimeRequest::CompleteJoinedBudgetExternalAction {
                    key,
                    custody,
                    adopted,
                    reply,
                },
            ))
            .await?;
        Ok((adoption, response))
    }

    /// Rechecks the original archive obligation after local stdio cleanup.
    pub(crate) async fn observe_budget_external_stdio_retirement(
        &self,
        key: (String, String, String),
        custody: crate::runtime::RuntimeExternalBudgetCustody,
    ) -> Result<bool> {
        self.request(
            |reply| AsyncRuntimeRequest::ObserveBudgetExternalStdioRetirement {
                key,
                custody,
                reply,
            },
        )
        .await
    }

    /// Checks whether an issued compaction still owns its original pane and
    /// conversation. This read does not claim work or authorize publication;
    /// the worker owner still retires the producer and settles known expense.
    pub(in crate::host::async_runtime) async fn agent_compaction_claim_is_current(
        &self,
        pane_id: &str,
        task_generation: u64,
    ) -> Result<bool> {
        self.request(|reply| AsyncRuntimeRequest::AgentCompactionClaimIsCurrent {
            pane_id: pane_id.to_owned(),
            task_generation,
            reply,
        })
        .await?
    }

    /// Uses the existing off-actor preparation worker; no auxiliary request may
    /// infer an account from a pane label or perform SQLite work on the actor.
    async fn prepare_auxiliary_budget(
        &self,
        source: crate::runtime::RuntimeBudgetAuxiliarySource,
    ) -> Result<Option<crate::runtime::RuntimeAgentProviderPreparationOutcome>> {
        let work = self
            .request(|reply| AsyncRuntimeRequest::PrepareAuxiliaryBudget { source, reply })
            .await??;
        match work {
            Some(work) => Ok(Some(
                super::RuntimeSessionService::execute_agent_provider_preparation(work).await,
            )),
            None => Ok(None),
        }
    }

    /// Claims one queued model-backed compaction task for async execution.
    pub async fn claim_agent_compaction_task(
        &self,
        pane_id: String,
        task_generation: u64,
    ) -> Result<Option<crate::runtime::RuntimeAgentCompactionDispatch>> {
        let budget_preparation = self
            .prepare_auxiliary_budget(crate::runtime::RuntimeBudgetAuxiliarySource::Compaction {
                pane: pane_id.clone(),
                generation: task_generation,
            })
            .await;
        self.request(|reply| AsyncRuntimeRequest::ClaimAgentCompactionTask {
            pane_id,
            task_generation,
            budget_preparation,
            reply,
        })
        .await?
    }

    /// Claims one queued deferred slash command for off-actor execution.
    pub async fn claim_agent_command_work(
        &self,
        primary_client_id: mez_core::ids::ClientId,
        pane_id: String,
        command: String,
        input: String,
        claim_generation: u64,
        conversation_id: String,
    ) -> Result<Option<crate::runtime::RuntimeAgentCommandAsyncWork>> {
        self.request(|reply| AsyncRuntimeRequest::ClaimAgentCommandWork {
            primary_client_id,
            pane_id,
            command,
            input,
            claim_generation,
            conversation_id,
            reply,
        })
        .await?
    }

    /// Applies one settled deferred slash command outcome inside the actor.
    pub async fn complete_agent_command_work(
        &self,
        work: crate::runtime::RuntimeAgentCommandAsyncWork,
        outcome: crate::runtime::RuntimeAgentCommandAsyncOutcome,
    ) -> Result<bool> {
        self.request(|reply| AsyncRuntimeRequest::CompleteAgentCommandWork {
            work: Box::new(work),
            outcome: Box::new(outcome),
            reply,
        })
        .await?
    }

    /// Claims one queued record-browser refresh for off-actor execution.
    pub async fn claim_record_browser_refresh(
        &self,
        refresh_key: String,
        generation: u64,
    ) -> Result<Option<crate::runtime::RuntimeRecordBrowserRefreshWork>> {
        self.request(|reply| AsyncRuntimeRequest::ClaimRecordBrowserRefresh {
            refresh_key,
            generation,
            reply,
        })
        .await?
    }

    /// Applies one settled record-browser refresh inside the actor.
    pub async fn complete_record_browser_refresh(
        &self,
        work: crate::runtime::RuntimeRecordBrowserRefreshWork,
        outcome: crate::runtime::RuntimeRecordBrowserRefreshOutcome,
    ) -> Result<bool> {
        self.request(|reply| AsyncRuntimeRequest::CompleteRecordBrowserRefresh {
            work: Box::new(work),
            outcome: Box::new(outcome),
            reply,
        })
        .await?
    }

    /// Claims one queued model-backed durable memory task for async execution.
    pub async fn claim_agent_remember_task(
        &self,
        pane_id: String,
        observation_id: String,
    ) -> Result<Option<crate::runtime::RuntimeAgentRememberDispatch>> {
        let budget_preparation = self
            .prepare_auxiliary_budget(crate::runtime::RuntimeBudgetAuxiliarySource::Remember {
                pane: pane_id.clone(),
                observation: observation_id.clone(),
            })
            .await;
        self.request(|reply| AsyncRuntimeRequest::ClaimAgentRememberTask {
            pane_id,
            observation_id,
            budget_preparation,
            reply,
        })
        .await?
    }

    /// Claims one queued turn-less generated session-title task for async execution.
    pub async fn claim_agent_session_title_task(
        &self,
        conversation_id: String,
        dispatch_id: String,
    ) -> Result<Option<crate::runtime::RuntimeAgentSessionTitleDispatch>> {
        let budget_preparation = self
            .prepare_auxiliary_budget(crate::runtime::RuntimeBudgetAuxiliarySource::Title {
                conversation: conversation_id.clone(),
                dispatch: dispatch_id.clone(),
            })
            .await;
        self.request(|reply| AsyncRuntimeRequest::ClaimAgentSessionTitleTask {
            conversation_id,
            dispatch_id,
            budget_preparation,
            reply,
        })
        .await?
    }

    /// Captures an immutable cumulative streaming generation for off-actor projection.
    pub async fn take_streaming_say_projection_work(
        &self,
        pane_id: String,
        turn_id: String,
    ) -> Result<Option<crate::runtime::RuntimeStreamingSayProjectionWork>> {
        self.request(
            |reply| AsyncRuntimeRequest::TakeStreamingSayProjectionWork {
                pane_id,
                turn_id,
                reply,
            },
        )
        .await?
    }

    /// Captures the newest coalesced presentation-resize generation.
    pub async fn take_agent_presentation_resize_work(
        &self,
        pane_id: String,
    ) -> Result<Option<crate::runtime::RuntimeAgentPresentationResizeWork>> {
        self.request(
            |reply| AsyncRuntimeRequest::TakeAgentPresentationResizeWork { pane_id, reply },
        )
        .await?
    }

    pub(in crate::host::async_runtime) async fn claim_resize_presentation_index_recovery(
        &self,
        pane_id: String,
    ) -> Result<Option<crate::runtime::PresentationIndexRecoveryClaim>> {
        self.request(
            |reply| AsyncRuntimeRequest::ClaimResizePresentationIndexRecovery {
                pane_id: Some(pane_id),
                reply,
            },
        )
        .await
    }

    pub(in crate::host::async_runtime) async fn poll_recorded_presentation_recovery(
        &self,
    ) -> Result<Option<crate::runtime::PresentationIndexRecoveryClaim>> {
        self.request(
            |reply| AsyncRuntimeRequest::ClaimResizePresentationIndexRecovery {
                pane_id: None,
                reply,
            },
        )
        .await
    }

    pub(in crate::host::async_runtime) async fn adopt_resize_presentation_index_recovery(
        &self,
        completion: crate::runtime::PresentationIndexRecoveryCompletion,
    ) -> Result<bool> {
        self.request(
            |reply| AsyncRuntimeRequest::AdoptResizePresentationIndexRecovery { completion, reply },
        )
        .await
    }

    /// Applies a projection only while its captured generation is current.
    /// Returns screen-change/redraw intent, not acceptance: accepted unchanged
    /// candidates and rejected candidates both return false.
    pub async fn apply_streaming_say_projection(
        &self,
        result: crate::runtime::RuntimeStreamingSayProjectionResult,
    ) -> Result<bool> {
        self.request(|reply| AsyncRuntimeRequest::ApplyStreamingSayProjection { result, reply })
            .await?
    }

    /// Installs one canonical resize projection only while its inputs remain current.
    pub async fn apply_agent_presentation_resize(
        &self,
        result: crate::runtime::RuntimeAgentPresentationResizeResult,
    ) -> Result<bool> {
        self.request(|reply| AsyncRuntimeRequest::ApplyAgentPresentationResize {
            result: Box::new(result),
            reply,
        })
        .await?
    }

    /// Runs the submit runtime events operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    pub async fn submit_runtime_events(
        &self,
        batch: RuntimeEventBatch,
    ) -> Result<RuntimeEventIngressReport> {
        // The actor applies one event batch per request without draining other
        // work in between, so oversized producer batches are split into bounded
        // chunks that other requests can interleave with. A transiently full
        // side-effect queue is retried a bounded number of times before the
        // submission fails, so a repaint-heavy backpressure spike does not fail
        // the calling pane worker or supervised service.
        // Ingress families stay in the producer's delivery order even though
        // each chunk is submitted in actor application order.
        let families = batch.families();
        let mut report = RuntimeEventIngressReport {
            accepted: 0,
            applied: 0,
            side_effects: 0,
            families: Vec::new(),
        };
        for chunk in batch.into_bounded_chunks(MAX_RUNTIME_EVENT_BATCH_EVENTS) {
            merge_runtime_event_ingress_report(
                &mut report,
                self.submit_runtime_event_chunk(chunk, false).await?,
            );
        }
        report.families = families;
        Ok(report)
    }

    /// Transfers one persistence worker's bookkeeping result. A history-fenced
    /// receipt stays actor-owned; the reply in that case does not attest to sync.
    pub(in crate::host::async_runtime) async fn submit_persistence_bookkeeping_result(
        &self,
        event: crate::runtime::AgentProviderEvent,
    ) -> Result<RuntimeEventIngressReport> {
        let mut batch = RuntimeEventBatch::new();
        batch.push(crate::runtime::RuntimeEvent::AgentProvider(event));
        self.submit_runtime_event_chunk(batch, true).await
    }

    /// Admits exactly one owner shutdown event, retaining typed transport
    /// unavailability separately from genuine reducer errors. This keeps the
    /// normal event API and generic/MMP request semantics unchanged, including
    /// the same bounded side-effect backpressure retries for this event.
    pub(crate) async fn admit_owner_shutdown(
        &self,
        shutdown: crate::runtime::ShutdownEvent,
    ) -> Result<crate::host::async_runtime::ShutdownEventAdmission> {
        use crate::host::async_runtime::ShutdownEventAdmission;
        let mut batch = RuntimeEventBatch::new();
        batch.push(crate::runtime::RuntimeEvent::Shutdown(shutdown));
        let mut attempt = 0u32;
        loop {
            let (reply, response) = oneshot::channel();
            if let Err(error) = self
                .sender
                .send(AsyncRuntimeRequestEnvelope::new(
                    AsyncRuntimeRequest::SubmitRuntimeEvents {
                        batch: batch.clone(),
                        release_reader_on_history_fence: false,
                        reply,
                    },
                ))
                .await
            {
                return Ok(ShutdownEventAdmission::TransportUnavailable(error));
            }
            let result = match response.await {
                Ok(result) => result,
                Err(_) => {
                    return Ok(ShutdownEventAdmission::TransportUnavailable(
                        MezError::invalid_state("async runtime session actor reply was dropped"),
                    ));
                }
            };
            match result {
                Ok(_) => return Ok(ShutdownEventAdmission::Admitted),
                Err(error)
                    if attempt < SIDE_EFFECT_QUEUE_FULL_RETRIES
                        && is_retryable_side_effect_queue_full_error(&error) =>
                {
                    attempt = attempt.saturating_add(1);
                    tokio::task::yield_now().await;
                    tokio::time::sleep(std::time::Duration::from_millis(
                        u64::from(attempt).saturating_mul(5),
                    ))
                    .await;
                }
                Err(error) => return Err(error),
            }
        }
    }

    /// Submits presentation-only provider progress without allowing bounded
    /// render-queue pressure to preempt the authoritative provider outcome.
    /// A partially applied presentation batch is not replayed; other errors
    /// still propagate rather than disguising actor or channel failure.
    pub(in crate::host::async_runtime) async fn submit_optional_provider_progress(
        &self,
        batch: RuntimeEventBatch,
    ) -> Result<Option<RuntimeEventIngressReport>> {
        match self.submit_runtime_events(batch).await {
            Ok(report) => Ok(Some(report)),
            Err(error)
                if is_side_effect_queue_full_error(&error)
                    && !error.message().contains(" consumed=1") =>
            {
                Ok(None)
            }
            Err(error) => Err(error),
        }
    }

    /// Submits one bounded runtime event chunk, retrying only the retryable
    /// side-effect-queue-full condition.
    async fn submit_runtime_event_chunk(
        &self,
        batch: RuntimeEventBatch,
        release_reader_on_history_fence: bool,
    ) -> Result<RuntimeEventIngressReport> {
        let mut attempt = 0u32;
        loop {
            let result = self
                .request(|reply| AsyncRuntimeRequest::SubmitRuntimeEvents {
                    batch: batch.clone(),
                    release_reader_on_history_fence,
                    reply,
                })
                .await?;
            match result {
                Ok(report) => return Ok(report),
                Err(error)
                    if attempt < SIDE_EFFECT_QUEUE_FULL_RETRIES
                        && is_retryable_side_effect_queue_full_error(&error) =>
                {
                    attempt = attempt.saturating_add(1);
                    tokio::task::yield_now().await;
                    tokio::time::sleep(std::time::Duration::from_millis(
                        u64::from(attempt).saturating_mul(5),
                    ))
                    .await;
                }
                Err(error) => return Err(error),
            }
        }
    }

    /// Drains queued actor side effects for supervised external adapters.
    ///
    /// The returned effects are already ordered by the runtime events that
    /// produced them. A zero limit is rejected so callers cannot accidentally
    /// spin while making no progress.
    #[cfg(test)]
    pub async fn drain_runtime_side_effects(&self, limit: usize) -> Result<Vec<RuntimeSideEffect>> {
        self.request(|reply| AsyncRuntimeRequest::DrainRuntimeSideEffects { limit, reply })
            .await?
    }

    /// Runs the queue runtime side effects operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    pub async fn queue_runtime_side_effects(
        &self,
        side_effects: Vec<RuntimeSideEffect>,
    ) -> Result<usize> {
        self.request(|reply| AsyncRuntimeRequest::QueueRuntimeSideEffects {
            side_effects,
            reply,
        })
        .await?
    }

    /// Runs the drain agent provider dispatch side effects operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    #[cfg(test)]
    pub async fn drain_agent_provider_dispatch_side_effects(
        &self,
        limit: usize,
    ) -> Result<Vec<RuntimeSideEffect>> {
        self.drain_provider_dispatch_batch(limit, false).await
    }

    pub(crate) async fn drain_provider_driver_dispatches(
        &self,
        limit: usize,
    ) -> Result<Vec<RuntimeSideEffect>> {
        self.drain_provider_dispatch_batch(limit, true).await
    }

    async fn drain_provider_dispatch_batch(
        &self,
        limit: usize,
        for_driver: bool,
    ) -> Result<Vec<RuntimeSideEffect>> {
        self.request(
            |reply| AsyncRuntimeRequest::DrainAgentProviderDispatchSideEffects {
                limit,
                for_driver,
                reply,
            },
        )
        .await?
    }

    /// Drains deferred interactive command dispatches from their dedicated lane.
    pub async fn drain_agent_command_dispatch_side_effects(
        &self,
        limit: usize,
    ) -> Result<Vec<RuntimeSideEffect>> {
        self.request(
            |reply| AsyncRuntimeRequest::DrainAgentCommandDispatchSideEffects { limit, reply },
        )
        .await?
    }

    /// Runs the drain render side effects operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    #[cfg(test)]
    pub async fn drain_render_side_effects(&self, limit: usize) -> Result<Vec<RuntimeSideEffect>> {
        self.request(|reply| AsyncRuntimeRequest::DrainRenderSideEffects { limit, reply })
            .await?
    }

    /// Runs the drain render side effects for client operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    pub async fn drain_render_side_effects_for_client(
        &self,
        client_id: ClientId,
        limit: usize,
    ) -> Result<Vec<RuntimeSideEffect>> {
        self.request(
            |reply| AsyncRuntimeRequest::DrainRenderSideEffectsForClient {
                client_id,
                limit,
                reply,
            },
        )
        .await?
    }

    /// Runs the drain client output flush side effects operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    pub async fn drain_client_output_flush_side_effects(
        &self,
        client_id: Option<ClientId>,
        limit: usize,
    ) -> Result<Vec<RuntimeSideEffect>> {
        self.request(
            |reply| AsyncRuntimeRequest::DrainClientOutputFlushSideEffects {
                client_id,
                limit,
                reply,
            },
        )
        .await?
    }

    /// Runs the drain timer side effects operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    pub async fn drain_timer_side_effects(&self, limit: usize) -> Result<Vec<RuntimeSideEffect>> {
        self.request(|reply| AsyncRuntimeRequest::DrainTimerSideEffects { limit, reply })
            .await?
    }

    /// Runs the drain persistence side effects operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    #[allow(
        dead_code,
        reason = "compatibility and test callers use the untagged drain"
    )]
    pub async fn drain_persistence_side_effects(
        &self,
        limit: usize,
    ) -> Result<Vec<RuntimeSideEffect>> {
        self.request(|reply| AsyncRuntimeRequest::DrainPersistenceSideEffects { limit, reply })
            .await?
    }

    /// Inspects queued descriptors without handing off their writer claims.
    #[cfg(test)]
    pub(crate) async fn inspect_queued_persistence_for_tests(
        &self,
        limit: usize,
    ) -> Result<Vec<RuntimeSideEffect>> {
        self.request(|reply| AsyncRuntimeRequest::InspectQueuedPersistenceForTests { limit, reply })
            .await
    }

    /// Drains the ordered persistence lane with transcript claim identities.
    #[cfg(test)]
    pub(crate) async fn drain_persistence_claims(
        &self,
        limit: usize,
    ) -> Result<Vec<(RuntimeSideEffect, Option<u64>)>> {
        self.request(|reply| AsyncRuntimeRequest::DrainPersistenceClaims { limit, reply })
            .await?
    }

    /// Claims production writer effects with an exact in-memory dispatch witness.
    #[cfg(test)]
    pub(in crate::host::async_runtime) async fn drain_persistence_attempts(
        &self,
        limit: usize,
    ) -> Result<Vec<super::routes::PersistenceAttempt>> {
        self.request(|reply| AsyncRuntimeRequest::DrainPersistenceAttempts {
            limit,
            separate_bookkeeping: false,
            parallel_append_only: false,
            ordered_writer: false,
            final_drain: false,
            audit_batch_finished: None,
            reply,
        })
        .await?
        .map(|(attempts, _)| attempts)
    }

    #[cfg(test)]
    pub(in crate::host::async_runtime) async fn drain_ordered_persistence_attempts(
        &self,
        limit: usize,
        separate_bookkeeping: bool,
        final_drain: bool,
    ) -> Result<super::routes::PersistenceDrain> {
        self.drain_ordered_persistence_attempts_inner(
            limit,
            separate_bookkeeping,
            final_drain,
            None,
        )
        .await
    }

    pub(in crate::host::async_runtime) async fn drain_ordered_persistence_attempts_observed(
        &self,
        limit: usize,
        separate_bookkeeping: bool,
        final_drain: bool,
        audit_batch_finished: std::sync::Arc<std::sync::atomic::AtomicBool>,
    ) -> Result<super::routes::PersistenceDrain> {
        self.drain_ordered_persistence_attempts_inner(
            limit,
            separate_bookkeeping,
            final_drain,
            Some(audit_batch_finished),
        )
        .await
    }

    async fn drain_ordered_persistence_attempts_inner(
        &self,
        limit: usize,
        separate_bookkeeping: bool,
        final_drain: bool,
        audit_batch_finished: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
    ) -> Result<super::routes::PersistenceDrain> {
        self.request(|reply| AsyncRuntimeRequest::DrainPersistenceAttempts {
            limit,
            separate_bookkeeping,
            parallel_append_only: false,
            ordered_writer: true,
            final_drain,
            audit_batch_finished,
            reply,
        })
        .await?
    }

    /// Starts observation before submitting a batch request so cancellation
    /// can wake the actor even when a delivered batch never began executing.
    pub(in crate::host::async_runtime) fn observe_ordered_audit_batch(
        &self,
    ) -> super::audit_restore::AuditBatchObservation {
        super::audit_restore::AuditBatchObservation::new(self.sender.ingress_notify.clone())
    }

    /// Offers one independent append without opening a shared-order barrier.
    pub(in crate::host::async_runtime) async fn drain_parallel_append(
        &self,
        final_drain: bool,
    ) -> Result<Option<super::routes::PersistenceAttempt>> {
        let (mut effects, _) = self
            .request(|reply| AsyncRuntimeRequest::DrainPersistenceAttempts {
                limit: 1,
                separate_bookkeeping: false,
                parallel_append_only: true,
                ordered_writer: true,
                final_drain,
                audit_batch_finished: None,
                reply,
            })
            .await??;
        Ok(effects.pop())
    }

    pub(in crate::host::async_runtime) async fn take_provider_bookkeeping(
        &self,
    ) -> Result<Option<Box<crate::runtime::RuntimeAgentProviderPersistenceWork>>> {
        self.request(|reply| AsyncRuntimeRequest::TakeProviderBookkeeping { reply })
            .await
    }

    /// Restores transcript writes claimed by a previous stopped persistence worker.
    #[cfg(test)]
    pub(crate) async fn recover_claimed_transcripts(&self) -> Result<usize> {
        self.request(|reply| AsyncRuntimeRequest::RecoverClaimedTranscripts { reply })
            .await?
    }

    /// Starts exact recovery while leaving its receipt replies with the actor.
    pub(in crate::host::async_runtime) async fn start_transcript_writer(&self) -> Result<()> {
        self.request(|reply| AsyncRuntimeRequest::StartTranscriptWriter { reply })
            .await?
    }

    /// Polls the optional mirror lane without draining essential effects.
    /// Runtime ownership, not this handle's lifetime, bounds physical jobs.
    pub(crate) async fn poll_objective_mirror(
        &self,
        allow_claim: bool,
    ) -> Result<Option<crate::runtime::RuntimeObjectiveMirrorWork>> {
        self.request(|reply| AsyncRuntimeRequest::PollObjectiveMirror { allow_claim, reply })
            .await
    }

    /// Runs the drain hook side effects operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    #[cfg(test)]
    pub async fn drain_hook_side_effects(&self, limit: usize) -> Result<Vec<RuntimeSideEffect>> {
        self.request(|reply| AsyncRuntimeRequest::DrainHookSideEffects { limit, reply })
            .await?
    }

    /// Takes the single reserved hook offer, if one is available.
    pub(in crate::host::async_runtime) async fn offer_program_hook(
        &self,
    ) -> Result<Option<super::routes::ProgramHookOffer>> {
        self.request(|reply| AsyncRuntimeRequest::OfferProgramHook { reply })
            .await?
    }

    /// Checks the original prompt owner at the serialized issuance boundary.
    pub(in crate::host::async_runtime) async fn authorize_retained_prompt_hook(
        &self,
        receipt: crate::runtime::HookCompletionReceipt,
    ) -> Result<Option<std::sync::Arc<std::sync::atomic::AtomicBool>>> {
        self.request(|reply| AsyncRuntimeRequest::AuthorizeRetainedPromptHook { receipt, reply })
            .await?
    }

    /// Drains bounded host-clipboard reads for the supervised external worker.
    pub async fn drain_host_clipboard_side_effects(
        &self,
        limit: usize,
    ) -> Result<Vec<RuntimeSideEffect>> {
        self.request(|reply| AsyncRuntimeRequest::DrainHostClipboardSideEffects { limit, reply })
            .await?
    }

    /// Drains command-backed status-pill refreshes for the supervised worker.
    pub async fn drain_status_pill_side_effects(
        &self,
        limit: usize,
    ) -> Result<Vec<RuntimeSideEffect>> {
        self.request(|reply| AsyncRuntimeRequest::DrainStatusPillSideEffects { limit, reply })
            .await?
    }

    /// Runs the drain pane io side effects operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    pub async fn drain_pane_io_side_effects(
        &self,
        pane_id: impl Into<String>,
        limit: usize,
    ) -> Result<Vec<RuntimeSideEffect>> {
        let pane_id = pane_id.into();
        self.request(|reply| AsyncRuntimeRequest::DrainPaneIoSideEffects {
            pane_id,
            limit,
            reply,
        })
        .await?
    }

    /// Drains pane I/O effects targeted to one exact process instance.
    pub async fn drain_pane_process_io_side_effects(
        &self,
        instance: crate::runtime::PaneProcessInstance,
        limit: usize,
    ) -> Result<Vec<RuntimeSideEffect>> {
        self.request(|reply| AsyncRuntimeRequest::DrainPaneProcessIoSideEffects {
            instance,
            limit,
            reply,
        })
        .await?
    }

    /// Submits the exact supervisor-owned receipt without running pane actions.
    pub(in crate::host::async_runtime) async fn accept_joined_native_pane_retirement(
        &self,
        receipt: crate::host::async_runtime::pane_io::JoinedNativePaneRetirement,
    ) -> Result<()> {
        self.request(
            |reply| AsyncRuntimeRequest::AcceptJoinedNativePaneRetirement { receipt, reply },
        )
        .await
    }

    /// Checks for an exact cancellation before the worker starts another write.
    pub(in crate::host::async_runtime) async fn take_exact_shell_input_cancellation(
        &self,
        instance: crate::runtime::PaneProcessInstance,
        marker: String,
    ) -> Result<bool> {
        self.request(
            |reply| AsyncRuntimeRequest::TakeExactShellInputCancellation {
                instance,
                marker,
                reply,
            },
        )
        .await?
    }

    /// Moves running pane process handles out of the serialized runtime owner
    /// so external pane process adapters can own PTY I/O.
    pub async fn take_running_pane_process_instances_for_adapter(
        &self,
        limit: usize,
    ) -> Result<
        Vec<(
            crate::runtime::PaneProcessInstance,
            crate::host::async_runtime::PaneProcess,
        )>,
    > {
        self.request(
            |reply| AsyncRuntimeRequest::TakeRunningPaneProcessesForAdapter { limit, reply },
        )
        .await?
    }

    /// Moves running pane processes while retaining the legacy pane-id-only
    /// handoff shape used by compatibility tests.
    #[cfg(test)]
    pub async fn take_running_pane_processes_for_adapter(
        &self,
        limit: usize,
    ) -> Result<Vec<(String, crate::host::async_runtime::PaneProcess)>> {
        self.take_running_pane_process_instances_for_adapter(limit)
            .await
            .map(|processes| {
                processes
                    .into_iter()
                    .map(|(instance, process)| (instance.pane_id, process))
                    .collect()
            })
    }

    /// Stops actor ingress after final exact raw message lease cleanup.
    /// Returns the prior lifecycle state, or a critical cleanup/ingress error.
    /// Shutdown still exits the actor on cleanup failure; callers must finish
    /// owned pane termination and preserve any initiating supervision error.
    #[cfg(test)]
    pub async fn shutdown(&self) -> Result<RuntimeLifecycleState> {
        self.request_final_shutdown().await?
    }

    /// Separates transport failure from the actor's final cleanup reply.
    pub(crate) async fn request_final_shutdown(&self) -> Result<Result<RuntimeLifecycleState>> {
        self.request(|reply| AsyncRuntimeRequest::Shutdown { reply })
            .await
    }

    /// Runs the request operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    pub(super) async fn request<T>(
        &self,
        build_request: impl FnOnce(oneshot::Sender<T>) -> AsyncRuntimeRequest,
    ) -> Result<T> {
        let (reply, response) = oneshot::channel();
        self.sender
            .send(AsyncRuntimeRequestEnvelope::new(build_request(reply)))
            .await?;
        response
            .await
            .map_err(|_| MezError::invalid_state("async runtime session actor reply was dropped"))
    }
}

impl ClientClipboardRouteLease {
    /// Returns the generation fencing this route ownership lifetime.
    pub(crate) const fn generation(&self) -> u64 {
        self.generation
    }

    /// Removes this route through the serialized actor and disarms Drop.
    pub(crate) async fn close(mut self) -> Result<bool> {
        let removed = self
            .handle
            .unregister_client_clipboard_route(self.client_id.clone(), self.generation)
            .await?;
        self.armed = false;
        Ok(removed)
    }
}

impl Drop for ClientClipboardRouteLease {
    fn drop(&mut self) {
        if self.armed {
            let _ = self.handle.client_clipboard_route_cleanup_tx.send(
                ClientClipboardRouteCleanup::Clipboard {
                    client_id: self.client_id.clone(),
                    generation: self.generation,
                },
            );
        }
    }
}
