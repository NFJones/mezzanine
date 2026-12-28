//! Runtime event application and lifecycle notification.

use super::coalesce::{
    async_runtime_current_unix_millis, runtime_event_requires_registry_persistence,
    runtime_timer_kind_is_shell_transaction, side_effects_include_registry_persistence,
};
use super::{
    AgentId, AgentProviderEvent, AsyncControlInputResult, AsyncHookEvent, AsyncRuntimeSessionActor,
    AsyncTerminalLifecycleFlushGuard, ClientEvent, ClientId, ClientState, MezError, PaneEvent,
    PersistenceEvent, ProviderErrorRetryClass, RenderInvalidationReason, Result, RuntimeEvent,
    RuntimeEventBatch, RuntimeEventIngressReport, RuntimeLifecycleState, RuntimeSideEffect,
    RuntimeTimerKey, RuntimeTimerKind, RuntimeTransition, ShutdownEvent, Size, TimerEvent,
    provider_error_retry_class_from_parts, provider_event_error_from_parts,
    provider_event_error_kind,
};
use crate::runtime::AgentCompactionEvent;
use crate::runtime::PaneProcessEvent;
use crate::runtime::{ProviderFailureRecoveryDecision, decide_provider_failure_recovery};

/// Result of a successful bounded transfer; a transfer error is separate.
pub(super) enum DeferredServiceAdmission {
    Drained(usize),
    RetainedSuffix,
}

impl DeferredServiceAdmission {
    pub(super) fn into_strict_result(self) -> Result<usize> {
        match self {
            Self::Drained(count) => Ok(count),
            Self::RetainedSuffix => Err(MezError::invalid_state(format!(
                "{}: accepted service source remains deferred consumed=1",
                super::queue::SIDE_EFFECT_QUEUE_FULL_PREFIX
            ))),
        }
    }
}

/// Annotates a side-effect queue failure with the number of events already
/// applied in this batch.
///
/// Producers may only retry a queue-full submission that applied nothing;
/// re-submitting a partially applied chunk would re-apply committed work.
fn runtime_event_queue_error_with_applied(error: MezError, applied: usize) -> MezError {
    if !super::queue::is_side_effect_queue_full_error(&error) {
        return error;
    }
    MezError::invalid_state(format!("{} applied={applied}", error.message()))
}

/// Annotates a side-effect queue failure raised after the batch already
/// consumed destructive service-side drains.
///
/// Such a failure is never retryable: re-submitting the chunk cannot restore
/// pane IO, presentation, persistence, provider settlement, or hook work that
/// `deferred_service_side_effects_from_service` already consumed, so the marker
/// keeps producers from silently losing that work.
fn runtime_event_queue_error_after_service_drain(error: MezError, applied: usize) -> MezError {
    if !super::queue::is_side_effect_queue_full_error(&error) {
        return error;
    }
    MezError::invalid_state(format!("{} applied={applied} consumed=1", error.message()))
}

/// Identifies presentation-only progress without execution-settlement authority.
///
/// Confirmed mutation sections are deliberately excluded: their publication
/// obligations must keep authoritative reconciliation and deferred transfer.
fn runtime_event_is_provisional_progress(event: &RuntimeEvent) -> bool {
    match event {
        RuntimeEvent::AgentProvider(
            AgentProviderEvent::StreamingSay { .. }
            | AgentProviderEvent::WireRequestObserved { .. },
        ) => true,
        RuntimeEvent::NativeShellProgress(progress) => {
            progress.presentation.component.is_provisional()
        }
        RuntimeEvent::ApprovedExternalActionProgress(progress) => {
            progress.presentation.component.is_provisional()
        }
        _ => false,
    }
}

/// Returns whether an event can change an owner that requires the global
/// bootstrap, agent-progress, and timer convergence pass.
///
/// Render-ready and resize signals affect only the addressed client's retained
/// presentation. They already enqueue their exact-client invalidation during
/// application, so reconciling pane bootstrap and agent progress after each
/// such signal only scans unrelated session state.
fn runtime_event_requires_global_reconciliation(event: &RuntimeEvent) -> bool {
    if runtime_event_is_provisional_progress(event) {
        return false;
    }
    !matches!(
        event,
        RuntimeEvent::Client(ClientEvent::ResizeSignal { .. } | ClientEvent::OutputReady { .. })
            | RuntimeEvent::Pane(PaneEvent::Output { .. })
            | RuntimeEvent::PaneProcess {
                event: PaneProcessEvent::Pane(PaneEvent::Output { .. }),
                ..
            }
    )
}

impl AsyncRuntimeSessionActor {
    /// Runs the notify message delivery operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    pub(super) fn notify_message_delivery(&mut self) {
        self.reset_native_message_input_scan();
        self.metrics.message_delivery_notifications = self
            .metrics
            .message_delivery_notifications
            .saturating_add(1);
        self.message_state.delivery_notify.notify_waiters();
    }

    /// Runs the notify event delivery operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    pub(super) fn notify_event_delivery(&mut self) {
        self.metrics.event_delivery_notifications =
            self.metrics.event_delivery_notifications.saturating_add(1);
        let _ = self
            .event_delivery_revision_tx
            .send(self.metrics.event_delivery_notifications);
        self.event_delivery_notify.notify_waiters();
        self.event_delivery_notify.notify_one();
    }

    /// Runs the notify side effect delivery operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    pub(super) fn notify_side_effect_delivery(&mut self) {
        self.metrics.side_effect_delivery_notifications = self
            .metrics
            .side_effect_delivery_notifications
            .saturating_add(1);
        let _ = self
            .side_effect_delivery_tx
            .send(self.metrics.side_effect_delivery_notifications);
        self.side_effect_delivery_notify.notify_waiters();
        self.side_effect_delivery_notify.notify_one();
    }

    /// Publishes one delivery revision only to the owning exact-process worker.
    pub(super) fn notify_pane_process_side_effect_delivery(
        &self,
        instance: &crate::runtime::PaneProcessInstance,
    ) {
        let routes = self
            .pane_process_side_effect_delivery_txs
            .lock()
            .expect("pane-process side-effect delivery lock must not be poisoned");
        if let Some(sender) = routes.get(instance) {
            let revision = sender.borrow().wrapping_add(1);
            let _ = sender.send(revision);
        }
    }

    /// Runs the notify lifecycle state if changed operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    pub(super) fn notify_lifecycle_state_if_changed(&mut self, previous: RuntimeLifecycleState) {
        let current = self.service.lifecycle_state();
        if current == previous {
            return;
        }
        self.reset_native_message_input_scan();
        self.metrics.lifecycle_state_notifications =
            self.metrics.lifecycle_state_notifications.saturating_add(1);
        let _ = self.lifecycle_state_tx.send(current);
    }

    /// Defers terminal lifecycle publication until one control response flushes.
    pub(super) fn defer_terminal_lifecycle_until_response_flush(
        &mut self,
        previous: RuntimeLifecycleState,
        result: &mut Result<AsyncControlInputResult>,
    ) -> bool {
        let current = self.service.lifecycle_state();
        if current == previous
            || !matches!(
                current,
                RuntimeLifecycleState::Stopping
                    | RuntimeLifecycleState::Killed
                    | RuntimeLifecycleState::Failed
            )
        {
            return false;
        }
        let Ok(result) = result else {
            return false;
        };
        self.metrics.lifecycle_state_notifications =
            self.metrics.lifecycle_state_notifications.saturating_add(1);
        result.terminal_lifecycle_flush = Some(AsyncTerminalLifecycleFlushGuard::new(
            self.lifecycle_state_tx.clone(),
            current,
        ));
        true
    }

    /// Runs the apply runtime event batch operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    pub(super) async fn apply_runtime_event_batch(
        &mut self,
        batch: RuntimeEventBatch,
    ) -> Result<RuntimeEventIngressReport> {
        let batch_started = std::time::Instant::now();
        // Provisional progress events update presentation or wire accounting,
        // not the ownership of unrelated deferred work. Leave that work with
        // its service owner for the next authoritative event instead of taking
        // it into an optional ingress batch that may be rejected under pressure.
        // Confirmed mutation sections are not previews and keep authoritative
        // admission even when the rest of the batch is provisional.
        let provisional_progress_batch = !batch.events.is_empty()
            && batch
                .events
                .iter()
                .all(runtime_event_is_provisional_progress);
        let mut report = batch.ingress_report();
        let mut registry_persistence_queued = false;
        let mut registry_persistence_required = false;
        let mut global_reconciliation_required = false;
        let mut stall_settlement = false;
        let mut peer_delivery_fired = false;
        for event in batch.prioritized_events() {
            peer_delivery_fired |= matches!(&event, RuntimeEvent::Timer(timer)
                if timer.key.kind == RuntimeTimerKind::PeerMessageDelivery
                    && self.timers.peer_message_delivery.as_ref() == Some(&timer.key));
            let event_requires_registry_persistence =
                runtime_event_requires_registry_persistence(&event);
            let event_requires_global_reconciliation =
                runtime_event_requires_global_reconciliation(&event);
            let may_clear_stall_hold = event_requires_global_reconciliation
                && !matches!(&event, RuntimeEvent::Timer(timer)
                    if matches!(timer.key.kind,
                        RuntimeTimerKind::PeerMessageDelivery
                            | RuntimeTimerKind::CursorBlink
                            | RuntimeTimerKind::StatusRefresh
                            | RuntimeTimerKind::ProviderPoll
                            | RuntimeTimerKind::ResizeDebounce
                            | RuntimeTimerKind::SynchronizedOutput));
            let resumed = if matches!(&event, RuntimeEvent::Timer(timer)
                if timer.key.kind == RuntimeTimerKind::IdleCleanup
                    && self.timers.idle_cleanup.as_ref() == Some(&timer.key))
            {
                Box::pin(self.resume_actor_config_continuations()).await?
            } else {
                RuntimeTransition::default()
            };
            // Event families retain independently owned settlement state. Keep
            // their combined future off the event-batch caller's bounded stack.
            let mut application = Box::pin(self.apply_runtime_event(event)).await?;
            application.applied |= resumed.applied;
            application.side_effects.extend(resumed.side_effects);
            if application.applied {
                registry_persistence_required =
                    registry_persistence_required || event_requires_registry_persistence;
                global_reconciliation_required =
                    global_reconciliation_required || event_requires_global_reconciliation;
                stall_settlement |= may_clear_stall_hold;
                report.applied = report.applied.saturating_add(1);
            }
            registry_persistence_queued = registry_persistence_queued
                || side_effects_include_registry_persistence(&application.side_effects);
            report.side_effects = report
                .side_effects
                .saturating_add(application.side_effects.len());
            self.admit_applied_event_side_effects(
                application.side_effects,
                provisional_progress_batch,
            )
            .map_err(|error| runtime_event_queue_error_with_applied(error, report.applied))?;
        }
        let mut batch_side_effects = Vec::new();
        if global_reconciliation_required {
            let reconciliation_started = std::time::Instant::now();
            self.metrics.runtime_event_reconciliation_passes = self
                .metrics
                .runtime_event_reconciliation_passes
                .saturating_add(1);
            self.service.maybe_bootstrap_ready_panes()?;
            let resumed = Box::pin(self.resume_actor_config_continuations()).await?;
            batch_side_effects.extend(resumed.side_effects);
            let actor_progress_turn_ids = self.actor_owned_agent_progress_turn_ids();
            let reconciled = self
                .service
                .reconcile_agent_runtime_progress_paths_with_actor_progress(
                    &actor_progress_turn_ids,
                )?
                .saturating_add(usize::from(resumed.applied));
            if reconciled > 0 {
                batch_side_effects
                    .extend(self.render_side_effects(RenderInvalidationReason::FullRedraw));
                batch_side_effects.extend(self.pending_provider_dispatch_side_effects()?);
            }
            batch_side_effects.extend(self.cancel_stale_shell_transaction_timer_side_effects());
            batch_side_effects.extend(self.shell_transaction_timer_side_effects());
            batch_side_effects.extend(self.idle_cleanup_timer_side_effects());
            self.metrics.record_phase_latency(
                crate::host::async_runtime::AsyncRuntimeLatencyPhase::EventReconciliation,
                u64::try_from(reconciliation_started.elapsed().as_millis()).unwrap_or(u64::MAX),
            );
        } else if report.applied > 0 {
            self.metrics.runtime_event_global_reconciliation_skipped = self
                .metrics
                .runtime_event_global_reconciliation_skipped
                .saturating_add(1);
        }
        if stall_settlement {
            self.service.note_request_stall_settlement();
        }
        registry_persistence_queued = registry_persistence_queued
            || side_effects_include_registry_persistence(&batch_side_effects);
        report.side_effects = report.side_effects.saturating_add(batch_side_effects.len());
        if !batch_side_effects.is_empty() {
            self.admit_committed_side_effects(batch_side_effects)
                .map_err(|error| {
                    runtime_event_queue_error_after_service_drain(error, report.applied)
                })?;
        }
        if !provisional_progress_batch {
            report.side_effects = report.side_effects.saturating_add(
                self.queue_fitting_deferred_service_side_effects()
                    .map_err(|error| {
                        runtime_event_queue_error_after_service_drain(error, report.applied)
                    })?,
            );
        }
        if report.applied > 0
            && registry_persistence_required
            && report
                .families
                .iter()
                .any(|family| *family != "persistence")
            && !registry_persistence_queued
            && let Some((registry, update)) = self.service.registry_update_for_async_persistence()
        {
            self.admit_committed_side_effects(vec![RuntimeSideEffect::PersistRegistry {
                registry,
                update,
            }])
            .map_err(|error| {
                runtime_event_queue_error_after_service_drain(error, report.applied)
            })?;
            report.side_effects = report.side_effects.saturating_add(1);
        }
        if stall_settlement || peer_delivery_fired {
            match self.queue_request_stall_timer_if_needed() {
                Ok(true) => report.side_effects = report.side_effects.saturating_add(1),
                Ok(false) => {}
                Err(error) => {
                    eprintln!("mez: could not schedule retained tracked wait check: {error}")
                }
            }
        }
        if !provisional_progress_batch {
            report.side_effects = report
                .side_effects
                .saturating_add(self.publish_request_cycle_offers());
        }
        // Even an empty batch can create its first display obligation. Publish
        // only a watch wake after all mandatory work; the timer worker's typed
        // drain separately admits a timer using then-current receipt ownership.
        self.notify_steering_presentation_retry_idle_wake();
        self.metrics.runtime_event_batches = self.metrics.runtime_event_batches.saturating_add(1);
        self.metrics.runtime_events_accepted = self
            .metrics
            .runtime_events_accepted
            .saturating_add(u64::try_from(report.accepted).unwrap_or(u64::MAX));
        self.metrics.runtime_events_applied = self
            .metrics
            .runtime_events_applied
            .saturating_add(u64::try_from(report.applied).unwrap_or(u64::MAX));
        self.metrics
            .runtime_event_batch_sizes
            .record(u64::try_from(report.accepted).unwrap_or(u64::MAX));
        self.metrics.record_phase_latency(
            crate::host::async_runtime::AsyncRuntimeLatencyPhase::EventBatchApply,
            u64::try_from(batch_started.elapsed().as_millis()).unwrap_or(u64::MAX),
        );
        self.service.refresh_budget_drain_transition_notices();
        Ok(report)
    }

    /// Runs the apply runtime event operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    pub(super) async fn apply_runtime_event(
        &mut self,
        event: RuntimeEvent,
    ) -> Result<RuntimeTransition> {
        match event {
            RuntimeEvent::PaneProcess { instance, event } => {
                if !self.service.pane_process_instance_is_current(&instance) {
                    return Ok(RuntimeTransition {
                        applied: false,
                        side_effects: Vec::new(),
                    });
                }
                if self
                    .service
                    .external_editor_process_instance_is_current(&instance)
                {
                    return self
                        .service
                        .apply_external_editor_process_event(instance, event);
                }
                match event {
                    PaneProcessEvent::Pane(pane_event) => {
                        Box::pin(self.apply_runtime_event(RuntimeEvent::Pane(pane_event))).await
                    }
                    PaneProcessEvent::Process(process_event) => {
                        Box::pin(self.apply_runtime_event(RuntimeEvent::Process(process_event)))
                            .await
                    }
                    PaneProcessEvent::ShellTransactionWriteFailed { marker, error } => {
                        let applied = self
                            .service
                            .settle_budget_capability_write_failure(&instance, &marker, &error)?;
                        let side_effects = if applied {
                            self.cancel_stale_shell_transaction_timer_side_effects()
                        } else {
                            Vec::new()
                        };
                        Ok(RuntimeTransition {
                            applied,
                            side_effects,
                        })
                    }
                    PaneProcessEvent::ForegroundProcessObservation(observation) => {
                        let mut transition = self
                            .service
                            .apply_pane_foreground_process_observation_transition(
                                instance,
                                observation,
                            )?;
                        if transition.applied {
                            transition
                                .side_effects
                                .extend(self.pending_provider_dispatch_side_effects()?);
                        }
                        Ok(transition)
                    }
                }
            }
            RuntimeEvent::Pane(PaneEvent::Output { pane_id, bytes }) => {
                let byte_count = bytes.len();
                let pane_id_for_pipe_health = pane_id.clone();
                let mut transition = self.service.apply_pane_output_transition(pane_id, bytes)?;
                if transition.applied {
                    self.service
                        .settle_deferred_foreign_bootstrap_work_for_pane(
                            &pane_id_for_pipe_health,
                        )?;
                    self.metrics.pane_output_chunks =
                        self.metrics.pane_output_chunks.saturating_add(1);
                    self.metrics.pane_output_bytes = self
                        .metrics
                        .pane_output_bytes
                        .saturating_add(u64::try_from(byte_count).unwrap_or(u64::MAX));
                    self.metrics
                        .pane_output_chunk_bytes
                        .record(u64::try_from(byte_count).unwrap_or(u64::MAX));
                }
                if transition.applied {
                    transition.side_effects.extend(
                        self.pane_pipe_health_timer_side_effects_for_pane(
                            &pane_id_for_pipe_health,
                        )?,
                    );
                    transition.side_effects.extend(
                        self.synchronized_output_timer_side_effects_for_pane(
                            &pane_id_for_pipe_health,
                        ),
                    );
                    transition
                        .side_effects
                        .extend(self.pending_provider_dispatch_side_effects()?);
                    transition
                        .side_effects
                        .extend(self.cancel_stale_shell_transaction_timer_side_effects());
                    transition
                        .side_effects
                        .extend(self.shell_transaction_timer_side_effects());
                    transition
                        .side_effects
                        .extend(self.idle_cleanup_timer_side_effects());
                }
                Ok(transition)
            }
            RuntimeEvent::Pane(pane_event) => {
                self.service.apply_pane_completion_transition(pane_event)
            }
            RuntimeEvent::Client(client_event) => self.apply_runtime_client_event(client_event),
            RuntimeEvent::AgentProvider(provider_event) => {
                self.apply_runtime_agent_provider_event(provider_event)
                    .await
            }
            RuntimeEvent::NativeShell(outcome) => {
                let applied = self.service.complete_native_shell_action(outcome)?;
                let mut transition = self.service.runtime_transition_with_render(
                    applied,
                    applied.then_some(RenderInvalidationReason::PaneOutput),
                );
                if applied {
                    transition
                        .side_effects
                        .extend(self.pending_provider_dispatch_side_effects()?);
                }
                Ok(transition)
            }
            RuntimeEvent::NativeShellProgress(progress) => {
                let applied = self.service.apply_native_shell_progress(progress)?;
                Ok(self.service.runtime_transition_with_render(
                    applied,
                    applied.then_some(RenderInvalidationReason::PaneOutput),
                ))
            }
            RuntimeEvent::ApprovedExternalActionProgress(progress) => {
                let applied = self
                    .service
                    .apply_approved_external_action_progress(progress)?;
                Ok(self.service.runtime_transition_with_render(
                    applied,
                    applied.then_some(RenderInvalidationReason::PaneOutput),
                ))
            }
            RuntimeEvent::AgentCompaction(compaction_event) => {
                let (pane_id, generation) = match &compaction_event {
                    AgentCompactionEvent::Completed {
                        pane_id,
                        task_generation,
                        ..
                    }
                    | AgentCompactionEvent::Failed {
                        pane_id,
                        task_generation,
                        ..
                    } => (pane_id.clone(), *task_generation),
                };
                let mut transition = self
                    .service
                    .apply_agent_compaction_transition(compaction_event)?;
                if self
                    .service
                    .replay_epoch_publication(&pane_id, generation)
                    .is_some()
                {
                    transition
                        .side_effects
                        .extend(self.refresh_replay_epoch_publication_timer(&pane_id, generation));
                }
                // Admit backoff before returning other effects. A full queue
                // settles the exact undispatched task instead of orphaning it.
                if let Some(index) = transition.side_effects.iter().position(|effect| {
                    matches!(
                        effect, RuntimeSideEffect::ScheduleTimer { key, .. }
                        if key.kind == RuntimeTimerKind::CompactionRetry
                    )
                }) {
                    let effect = transition.side_effects.remove(index);
                    if let RuntimeSideEffect::ScheduleTimer { key, .. } = &effect {
                        let owner_pane = key.owner_id.clone();
                        let retry_generation = key.generation;
                        self.admit_worker_claim_lease(
                            super::claim_admission::WorkerClaimLease::CompactionRetry {
                                pane_id: &owner_pane,
                                generation: retry_generation,
                            },
                            vec![effect],
                        )?;
                    }
                }
                if !self
                    .service
                    .agent_compaction_task_is_claimed(&pane_id, generation)
                {
                    let key = RuntimeTimerKey::new(
                        RuntimeTimerKind::CompactionClaim,
                        &pane_id,
                        generation,
                    );
                    if self.timers.compaction_claim.remove(&key) {
                        transition
                            .side_effects
                            .push(RuntimeSideEffect::CancelTimer { key });
                    }
                }
                if transition.applied {
                    transition
                        .side_effects
                        .extend(self.pending_provider_dispatch_side_effects()?);
                    self.dispatch_pending_agent_prompt_history();
                }
                Ok(transition)
            }
            RuntimeEvent::AgentRemember(remember_event) => {
                self.service.apply_agent_remember_transition(remember_event)
            }
            RuntimeEvent::AgentSessionTitle(title_event) => self
                .service
                .apply_agent_session_title_transition(title_event),
            RuntimeEvent::Hook(hook_event) => self.apply_runtime_hook_event(hook_event),
            RuntimeEvent::Persistence(persistence_event) => {
                // A real writer completion may release the original history
                // prefix that deferred idle native selection. Reopen the bounded
                // scan from actual progress, without an always-ready retry loop.
                let transcript = matches!(
                    &persistence_event,
                    PersistenceEvent::TranscriptClaim { .. }
                        | PersistenceEvent::TranscriptCompleted { .. }
                        | PersistenceEvent::InitialTranscriptCompleted { .. }
                );
                let transition = self.apply_runtime_persistence_event(persistence_event)?;
                if transition.applied && transcript {
                    self.reset_native_message_input_scan();
                }
                Ok(transition)
            }
            RuntimeEvent::HostClipboard(clipboard_event) => {
                self.service.apply_host_clipboard_event(clipboard_event)
            }
            RuntimeEvent::StatusPill(status_pill_event) => {
                let Some(changed) = self.service.apply_status_pill_event(status_pill_event) else {
                    return Ok(RuntimeTransition::default());
                };
                let side_effects = if changed {
                    self.render_side_effects(RenderInvalidationReason::StatusLine)
                } else {
                    Vec::new()
                };
                Ok(RuntimeTransition {
                    applied: true,
                    side_effects,
                })
            }
            RuntimeEvent::PaneStatusProvider(provider_event) => {
                let Some(changed) = self
                    .service
                    .apply_pane_status_provider_event(provider_event)
                else {
                    return Ok(RuntimeTransition::default());
                };
                let side_effects = if changed {
                    self.render_side_effects(RenderInvalidationReason::StatusLine)
                } else {
                    Vec::new()
                };
                Ok(RuntimeTransition {
                    applied: true,
                    side_effects,
                })
            }
            RuntimeEvent::Shutdown(shutdown) => self.apply_runtime_shutdown_event(shutdown),
            RuntimeEvent::Timer(timer) => self.apply_runtime_timer_event(timer),
            RuntimeEvent::Process(process_event) => {
                let pane_id = match &process_event {
                    crate::runtime::ProcessEvent::Spawned { pane_id, .. }
                    | crate::runtime::ProcessEvent::Exited { pane_id, .. }
                    | crate::runtime::ProcessEvent::Failed { pane_id, .. } => pane_id.clone(),
                };
                let mut transition = self.service.apply_process_transition(process_event)?;
                transition
                    .side_effects
                    .extend(self.synchronized_output_timer_side_effects_for_pane(&pane_id));
                transition.side_effects.extend(
                    self.status_refresh_timer_reconciliation_side_effects(
                        async_runtime_current_unix_millis(),
                    )?,
                );
                Ok(transition)
            }
        }
    }

    /// Projects the active pane epoch while retaining its first recovery deadline.
    /// Unadmitted work remains one key/deadline, not terminal bytes or an event
    /// to replay. End/replacement retires that source; worker offer acknowledges it.
    pub(super) fn synchronized_output_timer_side_effects_for_pane(
        &mut self,
        pane_id: &str,
    ) -> Vec<RuntimeSideEffect> {
        const SYNCHRONIZED_OUTPUT_TIMEOUT_MS: u64 = 1_000;
        let active = self
            .service
            .process_pane_screen(pane_id)
            .and_then(|screen| screen.synchronized_output_begin_epoch())
            .map(|epoch| {
                RuntimeTimerKey::new(RuntimeTimerKind::SynchronizedOutput, pane_id, epoch)
            });
        let previous = self.timers.synchronized_output.get(pane_id).cloned();
        if active == previous {
            if active.is_none() {
                self.timers.pending_synchronized_output.remove(pane_id);
            }
            return Vec::new();
        }
        let mut side_effects = previous
            .into_iter()
            .map(|key| RuntimeSideEffect::CancelTimer { key })
            .collect::<Vec<_>>();
        if let Some(key) = active {
            let now = tokio::time::Instant::now();
            let delay_ms = match self.timers.pending_synchronized_output.get(pane_id) {
                Some((pending, deadline)) if pending == &key => {
                    Self::remaining_timer_delay_ms(*deadline)
                }
                _ => {
                    self.timers.pending_synchronized_output.insert(
                        pane_id.to_string(),
                        (
                            key.clone(),
                            now + std::time::Duration::from_millis(SYNCHRONIZED_OUTPUT_TIMEOUT_MS),
                        ),
                    );
                    SYNCHRONIZED_OUTPUT_TIMEOUT_MS
                }
            };
            side_effects.push(RuntimeSideEffect::ScheduleTimer { key, delay_ms });
        } else {
            self.timers.pending_synchronized_output.remove(pane_id);
        }
        side_effects
    }

    /// Returns remaining original time rounded up to the worker's 1ms minimum.
    pub(super) fn remaining_timer_delay_ms(deadline: tokio::time::Instant) -> u64 {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        u64::try_from(remaining.as_nanos().div_ceil(1_000_000))
            .unwrap_or(u64::MAX)
            .max(1)
    }

    /// Acknowledges exact timer offers, not merely queue admission. Recompute
    /// remaining time after queued waiting too, without changing key identity.
    /// Actual worker execution can still be late; this is no real-time guarantee.
    pub(super) fn record_synchronized_output_timer_offers(
        &mut self,
        effects: &mut [RuntimeSideEffect],
    ) {
        for effect in effects {
            if let RuntimeSideEffect::ScheduleTimer { key, delay_ms } = effect
                && key.kind == RuntimeTimerKind::SynchronizedOutput
                && let Some((pending, deadline)) =
                    self.timers.pending_synchronized_output.get(&key.owner_id)
                && pending == key
            {
                *delay_ms = Self::remaining_timer_delay_ms(*deadline);
                self.timers
                    .pending_synchronized_output
                    .remove(&key.owner_id);
            }
        }
    }

    /// Transfers only fitting descriptors from live synchronized-output owners.
    /// Cancellation may transfer before its replacement schedule; that pending
    /// epoch keeps its original deadline until a later actual capacity wake.
    /// Other raw timer families and strict worker-claim admission are unchanged.
    pub(super) fn queue_fitting_synchronized_output_timers(&mut self) -> Result<usize> {
        let owners = self
            .timers
            .pending_synchronized_output
            .keys()
            .chain(self.timers.synchronized_output.keys())
            .cloned()
            .collect::<std::collections::BTreeSet<_>>();
        let mut queued = 0;
        for pane in owners {
            let mut effects = self.synchronized_output_timer_side_effects_for_pane(&pane);
            effects.truncate(self.available_committed_side_effect_capacity());
            queued += effects.len();
            self.admit_committed_side_effects(effects)?;
        }
        Ok(queued)
    }

    /// Runs the apply runtime timer event operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    pub(super) fn apply_runtime_timer_event(
        &mut self,
        timer: TimerEvent,
    ) -> Result<RuntimeTransition> {
        let tracked = runtime_timer_kind_is_shell_transaction(timer.key.kind)
            && self.timers.shell_transactions.remove(&timer.key);
        match timer.key.kind {
            RuntimeTimerKind::ShellTransaction
            | RuntimeTimerKind::ReadinessProbe
            | RuntimeTimerKind::Bootstrap
            | RuntimeTimerKind::PathResolution
            | RuntimeTimerKind::BudgetBubblewrapCapabilityProbe
            | RuntimeTimerKind::FocusedShellHook => {
                let mut transition = self
                    .service
                    .apply_shell_transaction_timer_transition(timer.now_ms)?;
                if !transition.applied {
                    transition
                        .side_effects
                        .extend(self.shell_transaction_timer_side_effects());
                }
                Ok(transition)
            }
            RuntimeTimerKind::BudgetPaneWorkload => {
                if !tracked {
                    self.record_ignored_timer_event();
                    return Ok(RuntimeTransition::default());
                }
                let mut transition = self
                    .service
                    .apply_budget_pane_workload_timer_transition(&timer.key, timer.now_ms)?;
                if !transition.applied {
                    transition
                        .side_effects
                        .extend(self.shell_transaction_timer_side_effects());
                }
                Ok(transition)
            }
            RuntimeTimerKind::ResizeDebounce => {
                let active = self.timers.resize_debounce.get(timer.key.owner_id.as_str())
                    == Some(&timer.key);
                if active {
                    self.timers
                        .resize_debounce
                        .remove(timer.key.owner_id.as_str());
                }
                if !active {
                    self.record_ignored_timer_event();
                }
                self.service
                    .apply_resize_debounce_timer_transition(timer.key.owner_id.as_str(), active)
            }
            RuntimeTimerKind::CursorBlink => {
                if self.timers.cursor_blink.get(timer.key.owner_id.as_str()) != Some(&timer.key) {
                    self.record_ignored_timer_event();
                    return Ok(RuntimeTransition::default());
                }
                self.timers.cursor_blink.remove(timer.key.owner_id.as_str());
                let mut application = ClientId::opaque(timer.key.owner_id.clone()).map_or_else(
                    RuntimeTransition::default,
                    |client_id| {
                        self.apply_runtime_client_render_signal_event(
                            client_id,
                            RenderInvalidationReason::CursorBlink,
                        )
                    },
                );
                application
                    .side_effects
                    .extend(self.cursor_blink_timer_side_effects_for_client(
                        &timer.key.owner_id,
                        timer.now_ms,
                    )?);
                Ok(application)
            }
            RuntimeTimerKind::StatusRefresh => {
                if self.timers.status_refresh.get(timer.key.owner_id.as_str()) != Some(&timer.key) {
                    self.record_ignored_timer_event();
                    return Ok(RuntimeTransition::default());
                }
                self.timers
                    .status_refresh
                    .remove(timer.key.owner_id.as_str());
                let client_id = ClientId::opaque(timer.key.owner_id.clone());
                let mut application = if let Some(client_id) = client_id {
                    self.service
                        .refresh_live_overlay_for_client(&client_id, timer.now_ms)?;
                    if self
                        .service
                        .expire_zen_focus_labels_for_client(&client_id, timer.now_ms)
                    {
                        let source = self.service.zen_focus_label_source_client_id(&client_id);
                        RuntimeTransition {
                            applied: true,
                            side_effects: self.service.render_effects_for_primary_projections(
                                &source.into_iter().collect::<Vec<_>>(),
                                RenderInvalidationReason::StatusLine,
                            ),
                        }
                    } else {
                        self.apply_runtime_client_render_signal_event(
                            client_id,
                            RenderInvalidationReason::StatusLine,
                        )
                    }
                } else {
                    RuntimeTransition::default()
                };
                application.side_effects.extend(
                    self.status_refresh_timer_side_effects_for_client(
                        &timer.key.owner_id,
                        timer.now_ms,
                    )?,
                );
                Ok(application)
            }
            RuntimeTimerKind::IdleCleanup => {
                if self.timers.idle_cleanup.as_ref() != Some(&timer.key) {
                    self.record_ignored_timer_event();
                    return Ok(RuntimeTransition::default());
                }
                self.timers.idle_cleanup = None;
                let actor_progress_turn_ids = self.actor_owned_agent_progress_turn_ids();
                let cleaned = self
                    .service
                    .apply_idle_cleanup_timer_event_with_actor_progress(&actor_progress_turn_ids)?;
                let mut side_effects = self
                    .idle_cleanup_timer_side_effects_with_actor_progress(&actor_progress_turn_ids);
                if cleaned > 0 {
                    side_effects.extend(self.pending_provider_dispatch_side_effects()?);
                    side_effects
                        .extend(self.render_side_effects(RenderInvalidationReason::FullRedraw));
                }
                Ok(RuntimeTransition {
                    applied: cleaned > 0,
                    side_effects,
                })
            }
            RuntimeTimerKind::SavedSessionRetention => {
                if self.timers.saved_session_retention.as_ref() != Some(&timer.key) {
                    self.record_ignored_timer_event();
                    return Ok(RuntimeTransition::default());
                }
                self.timers.saved_session_retention = None;
                let mut transition = self
                    .service
                    .queue_saved_session_retention_operation(timer.now_ms / 1_000, true)?;
                transition.side_effects.extend(
                    self.service
                        .drain_transcript_persistence_transition()
                        .side_effects,
                );
                if !transition.applied {
                    transition
                        .side_effects
                        .extend(self.saved_session_retention_timer_side_effects(timer.now_ms));
                }
                Ok(transition)
            }
            RuntimeTimerKind::ProviderPoll => {
                if self.timers.provider_poll.as_ref() != Some(&timer.key) {
                    self.record_ignored_timer_event();
                    return Ok(RuntimeTransition::default());
                }
                self.timers.provider_poll = None;
                self.apply_provider_poll_timer_event(timer.now_ms)
            }
            RuntimeTimerKind::PeerMessageDelivery => {
                if self.timers.peer_message_delivery.as_ref() != Some(&timer.key) {
                    self.record_ignored_timer_event();
                    return Ok(RuntimeTransition::default());
                }
                self.timers.peer_message_delivery = None;
                let generation = self.timers.next_peer_message_delivery_generation;
                let transition = self
                    .service
                    .apply_peer_message_delivery_timer(timer.now_ms, generation)?;
                if !transition.side_effects.is_empty() {
                    self.timers.next_peer_message_delivery_generation =
                        generation.saturating_add(1);
                }
                if transition.applied {
                    self.notify_message_delivery();
                } else {
                    self.reset_native_message_input_scan();
                }
                Ok(transition)
            }
            RuntimeTimerKind::ProviderRetry => {
                if self.timers.provider_retry.get(timer.key.owner_id.as_str()) != Some(&timer.key) {
                    self.record_ignored_timer_event();
                    return Ok(RuntimeTransition::default());
                }
                self.timers
                    .provider_retry
                    .remove(timer.key.owner_id.as_str());
                self.apply_provider_retry_timer_event(&timer.key)
            }
            RuntimeTimerKind::ProviderClaim => {
                if self.timers.provider_claim.get(timer.key.owner_id.as_str()) != Some(&timer.key) {
                    self.record_ignored_timer_event();
                    return Ok(RuntimeTransition::default());
                }
                self.timers
                    .provider_claim
                    .remove(timer.key.owner_id.as_str());
                self.apply_provider_claim_timer_event(&timer.key, timer.now_ms)
            }
            RuntimeTimerKind::CompactionClaim => {
                if !self.timers.compaction_claim.contains(&timer.key) {
                    self.record_ignored_timer_event();
                    return Ok(RuntimeTransition::default());
                }
                // Same-key callbacks may have been queued before park/resume.
                // Retain bounded supervision for the positive original hold,
                // or the exact unspent active lease, never a fresh allowance.
                if self
                    .service
                    .replay_epoch_publication(&timer.key.owner_id, timer.key.generation)
                    .is_none()
                    && self
                        .service
                        .compaction_budget_timer_delay(
                            &timer.key.owner_id,
                            timer.key.generation,
                            timer.now_ms,
                        )
                        .is_some()
                {
                    self.timers.compaction_claim.remove(&timer.key);
                    self.service.retain_compaction_budget_watchdog(
                        &timer.key.owner_id,
                        timer.key.generation,
                    );
                    self.queue_fitting_compaction_budget_watchdogs()?;
                    return Ok(RuntimeTransition::default());
                }
                self.timers.compaction_claim.remove(&timer.key);
                if self
                    .side_effect_routes
                    .observe_retained_replay_result(&timer.key.owner_id, timer.key.generation)
                {
                    self.resume_history_deferred_receipts();
                }
                if self
                    .side_effect_routes
                    .has_claimed_replay_write(&timer.key.owner_id, timer.key.generation)
                {
                    return Ok(RuntimeTransition {
                        side_effects: self.refresh_replay_epoch_publication_timer(
                            &timer.key.owner_id,
                            timer.key.generation,
                        ),
                        ..RuntimeTransition::default()
                    });
                }
                if self
                    .service
                    .replay_epoch_publication(&timer.key.owner_id, timer.key.generation)
                    .is_some()
                {
                    let mut transition = self
                        .service
                        .poll_replay_epoch_publication(&timer.key.owner_id, timer.key.generation)?;
                    transition
                        .side_effects
                        .extend(self.refresh_replay_epoch_publication_timer(
                            &timer.key.owner_id,
                            timer.key.generation,
                        ));
                    if transition.applied {
                        transition
                            .side_effects
                            .extend(self.pending_provider_dispatch_side_effects()?);
                    }
                    return Ok(transition);
                }
                let applied = self.service.expire_claimed_agent_compaction_task(
                    &timer.key.owner_id,
                    timer.key.generation,
                )?;
                let mut side_effects = if applied {
                    self.pending_provider_dispatch_side_effects()?
                } else {
                    Vec::new()
                };
                if applied {
                    side_effects
                        .extend(self.render_side_effects(RenderInvalidationReason::FullRedraw));
                }
                Ok(RuntimeTransition {
                    applied,
                    side_effects,
                })
            }
            RuntimeTimerKind::CompactionRetry => {
                if !self.timers.compaction_retry.remove(&timer.key) {
                    self.record_ignored_timer_event();
                    return Ok(RuntimeTransition::default());
                }
                let applied = self
                    .service
                    .release_agent_compaction_retry(&timer.key.owner_id, timer.key.generation);
                Ok(RuntimeTransition {
                    applied,
                    side_effects: if applied {
                        self.pending_provider_dispatch_side_effects()?
                    } else {
                        Vec::new()
                    },
                })
            }
            RuntimeTimerKind::ProviderPersistence => {
                self.reconcile_persistence_budget_clock(&timer.key.owner_id);
                if self
                    .timers
                    .provider_persistence
                    .get(&timer.key.owner_id)
                    .is_none_or(|clock| clock.key != timer.key)
                {
                    self.record_ignored_timer_event();
                    return Ok(RuntimeTransition::default());
                }
                let clock = &self.timers.provider_persistence[&timer.key.owner_id];
                if self
                    .service
                    .agent_provider_persistence_generation(&timer.key.owner_id)
                    .is_none()
                    && self
                        .service
                        .retained_config_continuation_owns_turn(&timer.key.owner_id)
                {
                    // The fork phase ended at a detached config boundary. Its
                    // finite deadline remains evidence for the next phase, not
                    // a live worker token to rearm or a renewable allowance.
                    return Ok(RuntimeTransition::default());
                }
                if !clock.expired(tokio::time::Instant::now()) {
                    // The old callback can already be queued at a hold/resume
                    // boundary. Re-arm this same owner, never a fresh lease.
                    let effect = if clock.held() {
                        RuntimeSideEffect::ScheduleTimer {
                            key: timer.key,
                            delay_ms: 1000,
                        }
                    } else {
                        RuntimeSideEffect::ScheduleTimerAt {
                            key: timer.key,
                            deadline: clock.deadline,
                        }
                    };
                    return Ok(RuntimeTransition {
                        applied: false,
                        side_effects: vec![effect],
                    });
                }
                self.timers.provider_persistence.remove(&timer.key.owner_id);
                let progress = self
                    .service
                    .agent_provider_persistence_timeout_progress(
                        &timer.key.owner_id,
                        timer.key.generation,
                    )
                    .unwrap_or_else(|| "stage=unknown".to_string());
                self.service
                    .retire_queued_provider_settlement(&timer.key.owner_id, timer.key.generation);
                self.side_effect_routes
                    .retire_queued_provider_settlement(&timer.key.owner_id, timer.key.generation);
                let recovered = self.service.expire_reuse_terminal_persistence(
                    &timer.key.owner_id,
                    timer.key.generation,
                    &progress,
                )?;
                let mut transition = match recovered {
                    Some(transition) => transition,
                    None => self.service.apply_agent_provider_persistence_failed_transition(
                        &timer.key.owner_id,
                        timer.key.generation,
                        "persistence_timeout",
                        "persistence_timeout",
                        &format!("persistence worker result was not delivered before its deadline ({progress}); writes may have committed and must not be replayed"),
                    )?,
                };
                if transition.applied {
                    transition
                        .side_effects
                        .extend(self.pending_provider_dispatch_side_effects()?);
                }
                Ok(transition)
            }
            RuntimeTimerKind::SynchronizedOutput => {
                if self
                    .timers
                    .synchronized_output
                    .get(timer.key.owner_id.as_str())
                    != Some(&timer.key)
                {
                    self.record_ignored_timer_event();
                    return Ok(RuntimeTransition::default());
                }
                self.timers
                    .synchronized_output
                    .remove(timer.key.owner_id.as_str());
                Ok(self.service.apply_synchronized_output_timeout_transition(
                    &timer.key.owner_id,
                    timer.key.generation,
                ))
            }
            RuntimeTimerKind::PanePipeHealth => {
                if self
                    .timers
                    .pane_pipe_health
                    .get(timer.key.owner_id.as_str())
                    != Some(&timer.key)
                {
                    self.record_ignored_timer_event();
                    return Ok(RuntimeTransition::default());
                }
                self.timers
                    .pane_pipe_health
                    .remove(timer.key.owner_id.as_str());
                let stopped = self
                    .service
                    .stop_completed_command_pane_pipe_for(&timer.key.owner_id)?;
                let mut side_effects = if stopped > 0 {
                    self.render_side_effects(RenderInvalidationReason::FullRedraw)
                } else {
                    Vec::new()
                };
                if stopped == 0 {
                    side_effects.extend(
                        self.pane_pipe_health_timer_side_effects_for_pane(&timer.key.owner_id)?,
                    );
                }
                Ok(RuntimeTransition {
                    applied: stopped > 0,
                    side_effects,
                })
            }
        }
    }

    /// Runs the record ignored timer event operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    pub(super) fn record_ignored_timer_event(&mut self) {
        self.metrics.runtime_timer_events_ignored =
            self.metrics.runtime_timer_events_ignored.saturating_add(1);
    }

    /// Runs the apply provider poll timer event operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    /// Reaps expired title claims and queues every pending provider dispatch.
    ///
    /// This timer runs whenever any provider work is queued, including a queue
    /// that only holds title tasks, so it is also where a title worker whose lease
    /// expired is recovered instead of holding a concurrency slot forever.
    pub(super) fn apply_provider_poll_timer_event(
        &mut self,
        now_ms: u64,
    ) -> Result<RuntimeTransition> {
        let mut side_effects = self
            .service
            .reap_expired_agent_session_title_claims(now_ms)?;
        side_effects.extend(self.pending_provider_dispatch_side_effects()?);
        Ok(RuntimeTransition {
            applied: !side_effects.is_empty(),
            side_effects,
        })
    }

    /// Runs the apply provider retry timer event operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    pub(super) fn apply_provider_retry_timer_event(
        &mut self,
        key: &RuntimeTimerKey,
    ) -> Result<RuntimeTransition> {
        self.service
            .apply_agent_provider_retry_timer_transition(&key.owner_id, key.generation)
    }

    /// Applies the timeout for an async provider worker claim lease.
    pub(super) fn apply_provider_claim_timer_event(
        &mut self,
        key: &RuntimeTimerKey,
        now_ms: u64,
    ) -> Result<RuntimeTransition> {
        let applied = self.service.fail_expired_claimed_agent_provider_task_at(
            &key.owner_id,
            key.generation,
            now_ms,
        )?;
        if !applied
            && let Some(delay_ms) = self.service.budget_provider_claim_timer_remaining(
                &key.owner_id,
                key.generation,
                now_ms,
            )
        {
            return Ok(RuntimeTransition {
                applied: false,
                side_effects: vec![RuntimeSideEffect::ScheduleTimer {
                    key: key.clone(),
                    delay_ms,
                }],
            });
        }
        let mut side_effects = if applied {
            self.pending_provider_dispatch_side_effects()?
        } else {
            Vec::new()
        };
        if applied {
            side_effects.extend(self.render_side_effects(RenderInvalidationReason::FullRedraw));
        }
        Ok(RuntimeTransition {
            applied,
            side_effects,
        })
    }

    /// Cancels only the persistence deadline for the settled worker generation.
    pub(super) fn provider_persistence_cancel_timer_side_effects(
        &mut self,
        turn_id: &str,
        generation: u64,
    ) -> Vec<RuntimeSideEffect> {
        let key = RuntimeTimerKey::new(RuntimeTimerKind::ProviderPersistence, turn_id, generation);
        if self
            .timers
            .provider_persistence
            .get(turn_id)
            .is_some_and(|clock| clock.key == key)
        {
            if self
                .service
                .agent_provider_persistence_generation(turn_id)
                .is_none()
                && !self.service.retained_config_continuation_owns_turn(turn_id)
            {
                self.timers.provider_persistence.remove(turn_id);
            }
            vec![RuntimeSideEffect::CancelTimer { key }]
        } else {
            Vec::new()
        }
    }

    /// Removes and returns a timer cancellation for a claimed provider task.
    pub(super) fn provider_claim_cancel_timer_side_effects(
        &mut self,
        turn_id: &str,
    ) -> Vec<RuntimeSideEffect> {
        self.timers
            .provider_claim
            .remove(turn_id)
            .map(|key| RuntimeSideEffect::CancelTimer { key })
            .into_iter()
            .collect()
    }

    /// Runs the pending provider dispatch side effects operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    pub(super) fn pending_provider_dispatch_side_effects(&self) -> Result<Vec<RuntimeSideEffect>> {
        let mut side_effects = Vec::new();
        for task in self.service.pending_agent_provider_tasks() {
            if self.provider_dispatch_is_already_queued(&task.turn_id) {
                continue;
            }
            let Some(agent_id) = AgentId::opaque(task.agent_id.clone()) else {
                return Err(MezError::invalid_state(format!(
                    "runtime provider task has invalid agent id `{}`",
                    task.agent_id
                )));
            };
            side_effects.push(RuntimeSideEffect::DispatchAgentProvider {
                agent_id,
                turn_id: task.turn_id,
            });
        }
        for (turn_id, action_id) in self.service.pending_approved_external_actions() {
            if self.approved_external_dispatch_is_already_queued(&turn_id, &action_id) {
                continue;
            }
            side_effects
                .push(RuntimeSideEffect::DispatchApprovedExternalAction { turn_id, action_id });
        }
        for (turn_id, action_id) in self.service.pending_native_shell_actions() {
            if self.native_shell_dispatch_is_already_queued(&turn_id, &action_id) {
                continue;
            }
            side_effects.push(RuntimeSideEffect::DispatchNativeShellAction { turn_id, action_id });
        }
        for offer in self.service.pending_native_filesystem_actions() {
            if self.offered_dispatch_sources.contains(&super::SourceDispatch::Filesystem(offer.clone()))
                || self.side_effect_routes.any_provider(|effect| matches!(effect, RuntimeSideEffect::DispatchNativeFilesystemAction { offer: queued } if *queued == offer)) {
                continue;
            }
            side_effects.push(RuntimeSideEffect::DispatchNativeFilesystemAction { offer });
        }
        for pane_id in self.service.pending_agent_compaction_tasks() {
            let Some(task_generation) = self
                .service
                .pending_agent_compaction_task_generation(&pane_id)
            else {
                continue;
            };
            if self.compaction_dispatch_is_already_queued(&pane_id, task_generation) {
                continue;
            }
            side_effects.push(RuntimeSideEffect::DispatchAgentCompaction {
                pane_id,
                task_generation,
            });
        }
        for pane_id in self.service.pending_agent_remember_tasks() {
            let Some(observation_id) = self.service.pending_agent_remember_observation_id(&pane_id)
            else {
                continue;
            };
            if self.remember_dispatch_is_already_queued(&pane_id, observation_id) {
                continue;
            }
            side_effects.push(RuntimeSideEffect::DispatchAgentRemember {
                observation_id: observation_id.to_string(),
                pane_id,
            });
        }
        for conversation_id in self.service.pending_agent_session_title_tasks() {
            let Some(dispatch_id) = self
                .service
                .pending_agent_session_title_dispatch_id(&conversation_id)
            else {
                continue;
            };
            if self.session_title_dispatch_is_already_queued(&conversation_id, dispatch_id) {
                continue;
            }
            side_effects.push(RuntimeSideEffect::DispatchAgentSessionTitle {
                dispatch_id: dispatch_id.to_string(),
                conversation_id,
            });
        }
        Ok(side_effects)
    }

    /// Returns true when a queued compaction dispatch already exists for a pane.
    pub(super) fn compaction_dispatch_is_already_queued(
        &self,
        target_pane_id: &str,
        target_generation: u64,
    ) -> bool {
        self.budget_preparations
            .contains_key(&super::SourceDispatch::Compaction(
                target_pane_id.to_string(),
                target_generation,
            ))
            || self
                .offered_dispatch_sources
                .contains(&super::SourceDispatch::Compaction(
                    target_pane_id.to_string(),
                    target_generation,
                ))
            || self.side_effect_routes.any_provider(|effect| {
                matches!(
                    effect,
                    RuntimeSideEffect::DispatchAgentCompaction { pane_id, task_generation }
                        if pane_id == target_pane_id && *task_generation == target_generation
                )
            })
    }

    /// Fences queued or offered dispatches for the exact memory observation.
    pub(super) fn remember_dispatch_is_already_queued(
        &self,
        target_pane_id: &str,
        target_observation_id: &str,
    ) -> bool {
        self.budget_preparations
            .contains_key(&super::SourceDispatch::Remember(
                target_pane_id.to_string(),
                target_observation_id.to_string(),
            ))
            || self
                .offered_dispatch_sources
                .contains(&super::SourceDispatch::Remember(
                    target_pane_id.to_string(),
                    target_observation_id.to_string(),
                ))
            || self.side_effect_routes.any_provider(|effect| {
                matches!(
                    effect,
                    RuntimeSideEffect::DispatchAgentRemember { pane_id, observation_id }
                        if pane_id == target_pane_id && observation_id == target_observation_id
                )
            })
    }

    /// Fences queued or offered descriptors for the exact pending title dispatch.
    pub(super) fn session_title_dispatch_is_already_queued(
        &self,
        target_conversation_id: &str,
        target_dispatch_id: &str,
    ) -> bool {
        self.budget_preparations.contains_key(&super::SourceDispatch::Title(target_conversation_id.to_string(), target_dispatch_id.to_string())) || self.offered_dispatch_sources.contains(&super::SourceDispatch::Title(target_conversation_id.to_string(), target_dispatch_id.to_string())) || self.side_effect_routes.any_provider(|effect| {
            matches!(
                effect,
                RuntimeSideEffect::DispatchAgentSessionTitle { conversation_id, dispatch_id }
                    if conversation_id == target_conversation_id && dispatch_id == target_dispatch_id
            )
        })
    }

    /// Returns agent turns whose progress currently depends on actor-owned
    /// scheduling state instead of service-owned runtime state.
    ///
    /// Provider retry timers and automatic output-limit compaction dispatch are
    /// intentionally held outside ordinary service-owned provider tasks, so
    /// service-level reconciliation must be told that these turns still have a
    /// valid path to progress.
    pub(super) fn actor_owned_agent_progress_turn_ids(&self) -> std::collections::BTreeSet<String> {
        let mut turn_ids: std::collections::BTreeSet<String> = self
            .service
            .agent_provider_retry_turn_ids()
            .chain(self.timers.provider_retry.keys())
            .cloned()
            .collect();
        turn_ids.extend(self.service.approved_external_action_progress_turn_ids());
        turn_ids.extend(self.service.native_shell_progress_turn_ids());
        turn_ids.extend(self.service.agent_compaction_resume_turn_ids());
        turn_ids.extend(
            self.service
                .agent_provider_persistence_progress_turn_ids()
                .cloned(),
        );
        turn_ids
    }

    /// Transfers only the compactor adopted by an asynchronous manual completion.
    /// The original command already admitted preparation, so no caller owns a
    /// producer retry here. Committed refusal retains the exact service source
    /// for lane-drain recovery; unrelated pending families remain on their usual
    /// strict scheduling path. Source adoption may instead have queued request
    /// preparation, which must start without implying a provider was dispatched.
    /// There is no completion reply: report transfer errors once as content-free
    /// diagnostics, without replaying preparation or claiming inference occurred.
    pub(super) fn queue_adopted_manual_compaction_dispatch(&mut self, pane_id: &str) {
        self.dispatch_manual_compaction_preparations();
        let effects = self
            .service
            .pending_agent_compaction_tasks()
            .into_iter()
            .filter(|owner| owner == pane_id)
            .filter_map(|pane_id| {
                let task_generation = self
                    .service
                    .pending_agent_compaction_task_generation(&pane_id)?;
                if self.compaction_dispatch_is_already_queued(&pane_id, task_generation) {
                    return None;
                }
                Some(RuntimeSideEffect::DispatchAgentCompaction {
                    pane_id,
                    task_generation,
                })
            })
            .collect();
        let transfer = self.admit_committed_side_effects(effects);
        if let Err(error) = transfer {
            let _ = self.service.append_runtime_diagnostic_event(format!(
                r#"{{"kind":"manual_compaction_dispatch_transfer_failed","error_kind":"{:?}"}}"#,
                error.kind(),
            ));
        }
    }

    /// Runs the queue pending provider dispatch side effects operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    pub(super) fn queue_pending_provider_dispatch_side_effects(&mut self) -> Result<usize> {
        self.dispatch_manual_compaction_preparations();
        let side_effects = self.pending_provider_dispatch_side_effects()?;
        let count = side_effects.len();
        self.queue_runtime_side_effects(side_effects)?;
        Ok(count)
    }

    /// Publishes fixture-seeded offers through the production queue.
    #[cfg(test)]
    pub(in crate::host::async_runtime) fn queue_provider_offers_for_tests(
        &mut self,
    ) -> Result<usize> {
        self.queue_pending_provider_dispatch_side_effects()
    }

    /// Queues worker-claimed effects for deferred slash commands drained here.
    ///
    /// Prompt submission only records the dispatch: the display for a deferred
    /// command arrives through the completion path, so the ingress that applied
    /// the input must hand the effect to the provider worker. Every ingress that
    /// can defer a command calls this - the in-process attached step and both
    /// control-input arms the detachable attach client uses - because a queue that
    /// only one of them drains would acknowledge the command and never display it.
    pub(super) fn queue_pending_deferred_agent_command_side_effects(&mut self) -> Result<usize> {
        let mut count = 0usize;
        while let Some(dispatch) = self.service.next_pending_deferred_agent_command() {
            self.queue_runtime_side_effects(vec![RuntimeSideEffect::DispatchAgentCommand {
                primary_client_id: dispatch.primary_client_id,
                pane_id: dispatch.pane_id,
                conversation_id: dispatch.conversation_id,
                command: dispatch.command,
                input: dispatch.input,
                claim_generation: dispatch.claim_generation,
            }])?;
            self.service.retire_pending_deferred_agent_command();
            count = count.saturating_add(1);
        }
        while let Some(dispatch) = self.service.next_pending_record_browser_refresh() {
            self.queue_runtime_side_effects(vec![
                RuntimeSideEffect::DispatchRecordBrowserRefresh {
                    refresh_key: dispatch.refresh_key,
                    generation: dispatch.generation,
                },
            ])?;
            self.service.retire_pending_record_browser_refresh();
            count = count.saturating_add(1);
        }
        Ok(count)
    }

    /// Transfers accepted source without consuming work that cannot be admitted.
    ///
    /// New request-transition effects remain strict producer work. Refusal here
    /// follows service mutation and explicitly forbids resubmitting that request.
    pub(super) fn queue_deferred_pane_io_side_effects_from_service(&mut self) -> Result<usize> {
        self.admit_deferred_service_prefix()?.into_strict_result()
    }

    /// Distinguishes a suffix still owned by the service from errors during
    /// admission. A retained suffix never authorizes resubmitting the request.
    pub(super) fn admit_deferred_service_prefix(&mut self) -> Result<DeferredServiceAdmission> {
        let count = self.queue_fitting_deferred_service_side_effects()?;
        let count = count.saturating_add(self.queue_fitting_divider_resize_debounce()?);
        if self.service.deferred_service_dispatches_pending()
            || self
                .service
                .next_divider_resize_debounce_request()
                .is_some()
        {
            return Ok(DeferredServiceAdmission::RetainedSuffix);
        }
        Ok(DeferredServiceAdmission::Drained(count))
    }

    /// Transfers a fitting service-owned prefix under the finite committed budget.
    ///
    /// Extraction and admission cannot interleave with another actor operation.
    /// Unadmitted transient identities stay with their original source queues;
    /// durable receipt-bearing effects bypass transient capacity independently.
    pub(super) fn queue_fitting_deferred_service_side_effects(&mut self) -> Result<usize> {
        self.dispatch_bookkeeping_candidates();
        let limit = self.available_committed_side_effect_capacity();
        let effects = self
            .service
            .drain_deferred_effects_transition_up_to(limit)
            .side_effects;
        let count = effects.len();
        if count > 0 {
            self.admit_committed_side_effects(effects)?;
        }
        Ok(count)
    }

    /// Runs the deferred pane io side effects from service operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// Runs the queue provider poll timer if needed operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    pub(super) fn queue_provider_poll_timer_if_needed(
        &mut self,
        generation: u64,
        delay_ms: u64,
    ) -> Result<bool> {
        let transition = self.service.provider_poll_timer_transition(
            self.timers.provider_poll.is_some(),
            generation,
            delay_ms,
        );
        let queued = !transition.side_effects.is_empty();
        // A refused poll schedule has not claimed or drained provider work.
        // The provider driver's idle wake can safely try another poll timer.
        self.queue_runtime_side_effects(transition.side_effects)
            .map_err(|error| runtime_event_queue_error_with_applied(error, 0))?;
        Ok(queued)
    }

    /// Queues the dedicated peer-message delivery timer when pending mail exists.
    pub(super) fn queue_peer_message_delivery_timer_if_needed(
        &mut self,
        now_ms: u64,
    ) -> Result<bool> {
        let generation = self.timers.next_peer_message_delivery_generation;
        let transition = self.service.peer_message_delivery_timer_transition(
            self.timers.peer_message_delivery.is_some(),
            generation,
            now_ms,
        );
        let queued = !transition.side_effects.is_empty();
        if queued {
            self.timers.next_peer_message_delivery_generation = generation.saturating_add(1);
        }
        self.queue_runtime_side_effects(transition.side_effects)?;
        Ok(queued)
    }

    /// Advances one bounded slice without making local recovery a prerequisite
    /// for an already-applied event or unrelated actor ingress.
    pub(super) fn advance_request_cycle_work(&mut self) -> bool {
        match self
            .service
            .advance_request_cycle_scan(crate::runtime::current_unix_millis())
        {
            Ok(offered) => offered,
            Err(error) => {
                eprintln!("mez: tracked wait cycle reconciliation failed: {error}");
                false
            }
        }
    }

    /// Publishes newly ready offers without failing unrelated ingress on
    /// backpressure. The committed dispatcher retains refused provider sources.
    pub(super) fn publish_request_cycle_offers(&mut self) -> usize {
        if !self.advance_request_cycle_work() {
            return 0;
        }
        match self
            .pending_provider_dispatch_side_effects()
            .and_then(|effects| {
                let count = effects.len();
                self.admit_committed_side_effects(effects)?;
                Ok(count)
            }) {
            Ok(count) => count,
            Err(error) => {
                eprintln!("mez: could not publish tracked wait cycle offers: {error}");
                0
            }
        }
    }

    /// Rearms tracked waits after a park or a hold clears, without scanning
    /// ordinary mail on actor ingress that did not change messaging custody.
    pub(super) fn queue_request_stall_timer_if_needed(&mut self) -> Result<bool> {
        if self.timers.peer_message_delivery.is_some() || !self.service.has_request_stall_recheck()
        {
            return Ok(false);
        }
        let generation = self.timers.next_peer_message_delivery_generation;
        let transition =
            crate::runtime::RuntimeSessionService::schedule_peer_message_delivery_timer(generation);
        match self.queue_runtime_side_effects(transition.side_effects) {
            Ok(()) => {
                self.timers.next_peer_message_delivery_generation = generation.saturating_add(1);
                Ok(true)
            }
            // No timer was accepted. The original edge still owns the check,
            // and lane drain progress can retry without replaying ingress.
            Err(error) if super::queue::is_side_effect_queue_full_error(&error) => Ok(false),
            Err(error) => Err(error),
        }
    }

    /// Runs the provider dispatch is already queued operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    pub(super) fn provider_dispatch_is_already_queued(&self, turn_id: &str) -> bool {
        self.budget_preparations
            .contains_key(&super::SourceDispatch::Provider(turn_id.to_string()))
            || self
                .offered_dispatch_sources
                .contains(&super::SourceDispatch::Provider(turn_id.to_string()))
            || self.side_effect_routes.any_provider(|effect| {
                matches!(
                    effect,
                    RuntimeSideEffect::DispatchAgentProvider {
                        turn_id: queued_turn_id,
                        ..
                    } if queued_turn_id == turn_id
                )
            })
    }

    /// Returns whether one approved external action already has a queued dispatch.
    fn approved_external_dispatch_is_already_queued(&self, turn_id: &str, action_id: &str) -> bool {
        self.offered_dispatch_sources
            .contains(&super::SourceDispatch::External(
                turn_id.to_string(),
                action_id.to_string(),
            ))
            || self.side_effect_routes.any_provider(|effect| {
                matches!(
                    effect,
                    RuntimeSideEffect::DispatchApprovedExternalAction {
                        turn_id: queued_turn_id,
                        action_id: queued_action_id,
                    } if queued_turn_id == turn_id && queued_action_id == action_id
                )
            })
    }

    /// Returns whether one native shell action already has a queued dispatch.
    fn native_shell_dispatch_is_already_queued(&self, turn_id: &str, action_id: &str) -> bool {
        self.service
            .pending_native_shell_action_marker(turn_id, action_id)
            .is_some_and(|marker| {
                self.offered_dispatch_sources
                    .contains(&super::SourceDispatch::Native(
                        turn_id.to_string(),
                        action_id.to_string(),
                        marker.to_string(),
                    ))
            })
            || self.side_effect_routes.any_provider(|effect| {
                matches!(
                    effect,
                    RuntimeSideEffect::DispatchNativeShellAction {
                        turn_id: queued_turn_id,
                        action_id: queued_action_id,
                    } if queued_turn_id == turn_id && queued_action_id == action_id
                )
            })
    }

    /// Reconciles pane-owned synchronized-output timers after a lifecycle mutation.
    pub(super) fn synchronized_output_timer_reconciliation_side_effects(
        &mut self,
    ) -> Vec<RuntimeSideEffect> {
        let owners = self
            .timers
            .synchronized_output
            .keys()
            .chain(self.timers.pending_synchronized_output.keys())
            .cloned()
            .collect::<std::collections::BTreeSet<_>>();
        owners
            .into_iter()
            .flat_map(|pane_id| self.synchronized_output_timer_side_effects_for_pane(&pane_id))
            .collect()
    }

    /// Runs the apply runtime client event operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    pub(super) fn apply_runtime_client_event(
        &mut self,
        client_event: ClientEvent,
    ) -> Result<RuntimeTransition> {
        match client_event {
            event @ ClientEvent::Resize { .. } => {
                let mut transition = self.service.apply_client_lifecycle_transition(event)?;
                transition
                    .side_effects
                    .extend(self.synchronized_output_timer_reconciliation_side_effects());
                Ok(transition)
            }
            ClientEvent::Disconnected { client_id, reason } => {
                let disconnected_client_id = client_id.clone();
                let mut transition =
                    self.service
                        .apply_client_lifecycle_transition(ClientEvent::Disconnected {
                            client_id,
                            reason,
                        })?;
                transition
                    .side_effects
                    .extend(self.synchronized_output_timer_reconciliation_side_effects());
                transition
                    .side_effects
                    .extend(self.status_refresh_timer_side_effects_for_client(
                        disconnected_client_id.as_str(),
                        0,
                    )?);
                Ok(transition)
            }
            ClientEvent::ResizeSignal { client_id } => Ok(self
                .apply_runtime_client_render_signal_event(
                    client_id,
                    RenderInvalidationReason::Resize,
                )),
            ClientEvent::OutputReady { client_id } => Ok(self
                .apply_runtime_client_render_signal_event(
                    client_id,
                    RenderInvalidationReason::PaneOutput,
                )),
            ClientEvent::Input { client_id, bytes } => self
                .service
                .apply_client_input_transition(&client_id, &bytes),
        }
    }

    /// Runs the apply runtime client render signal event operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    pub(super) fn apply_runtime_client_render_signal_event(
        &self,
        client_id: ClientId,
        reason: RenderInvalidationReason,
    ) -> RuntimeTransition {
        if !self
            .service
            .session()
            .clients()
            .iter()
            .any(|client| client.id == client_id && client.state == ClientState::Attached)
        {
            return RuntimeTransition::default();
        }
        RuntimeTransition {
            applied: true,
            side_effects: vec![RuntimeSideEffect::RenderClient { client_id, reason }],
        }
    }

    /// Runs the apply runtime client input event operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// Runs the attached client size operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    pub(super) fn attached_client_size(&self, client_id: &ClientId) -> Result<Option<Size>> {
        let Some(client) = self
            .service
            .session()
            .clients()
            .iter()
            .find(|client| client.id == *client_id && client.state == ClientState::Attached)
        else {
            return Ok(None);
        };
        if let Some(terminal) = client.terminal.as_ref() {
            return Size::new(terminal.columns, terminal.rows)
                .map(Some)
                .map_err(MezError::from);
        }
        Ok(self
            .service
            .session()
            .active_window()
            .map(|window| window.size))
    }

    /// Runs the client step application side effects operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// Runs the apply runtime hook event operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    pub(super) fn apply_runtime_hook_event(
        &mut self,
        hook_event: AsyncHookEvent,
    ) -> Result<RuntimeTransition> {
        // Required audit can revoke launch after the worker observed
        // nonissuance. Keep that exact claim fenced, not locally retired.
        let hook_event = if let AsyncHookEvent::RetainedPromptHookNotIssued { receipt } =
            &hook_event
            && self
                .side_effect_routes
                .retained_prompt_hook_owner(receipt)
                .is_some()
        {
            let refused = AsyncHookEvent::ProgramLaunchRefused {
                receipt: receipt.clone(),
            };
            if self.side_effect_routes.matches_program_hook_claim(&refused) {
                refused
            } else {
                hook_event
            }
        } else {
            hook_event
        };
        let retired_without_result = matches!(
            hook_event,
            AsyncHookEvent::ProgramCancelled { .. }
                | AsyncHookEvent::RetainedPromptHookNotIssued { .. }
        );
        if (retired_without_result
            || matches!(
                hook_event,
                AsyncHookEvent::ProgramCompleted { .. }
                    | AsyncHookEvent::ProgramLaunchRefused { .. }
                    | AsyncHookEvent::ProgramRetirementUnproven { .. }
            ))
            && !self
                .side_effect_routes
                .matches_program_hook_claim(&hook_event)
        {
            return Ok(RuntimeTransition::default());
        }
        if retired_without_result && self.service.has_retained_program_hook_result() {
            return Ok(RuntimeTransition::default());
        }
        if let AsyncHookEvent::RetainedPromptHookNotIssued { receipt } = &hook_event
            && let Some(owner) = self.side_effect_routes.retained_prompt_hook_owner(receipt)
        {
            self.service.cancel_retained_prompt_hook(owner);
        }
        let retained_owner = match &hook_event {
            AsyncHookEvent::ProgramCompleted {
                continuation:
                    Some(owner @ crate::runtime::ProgramHookContinuation::RetainedPrompt { .. }),
                ..
            } => Some((owner.clone(), hook_event.clone())),
            _ => None,
        };
        let result = self.service.apply_hook_transition(hook_event);
        if (result.is_ok() || retained_owner.is_some())
            && !self.service.has_retained_program_hook_result()
        {
            self.side_effect_routes
                .retire_program_hook_claim(retired_without_result);
            // Exercise a real consumed admission failure after the original
            // receipt has been adopted and the serial claim is already gone.
            #[cfg(test)]
            if result.as_ref().is_ok_and(|transition| transition.applied)
                && std::mem::take(&mut self.side_effect_routes.overflow_joined_hook_for_test)
            {
                if let Some(effect) = self
                    .side_effect_routes
                    .joined_hook_transcript_for_test
                    .take()
                {
                    self.queue_runtime_side_effects(vec![effect])?;
                }
                let excess = (0..=self.available_committed_side_effect_capacity())
                    .map(|i| RuntimeSideEffect::ScheduleTimer {
                        key: RuntimeTimerKey::new(
                            RuntimeTimerKind::PanePipeHealth,
                            format!("hook-pressure-{i}"),
                            1,
                        ),
                        delay_ms: 30_000,
                    })
                    .collect();
                self.admit_committed_side_effects(excess)?;
            }
            if let Some((owner, event)) = retained_owner
                && result.as_ref().is_ok_and(|transition| transition.applied)
            {
                match self.service.capture_retained_hook_policy(&owner) {
                    Ok(Some((work, permit))) => {
                        let sender = self.sender.clone();
                        self.spawn_history_worker(async move {
                            let observation = tokio::task::spawn_blocking(move || {
                                let _permit = permit;
                                work.observe()
                            })
                            .await
                            .map_err(|error| {
                                MezError::invalid_state(format!(
                                    "retained hook continuation worker failed: {error}"
                                ))
                            });
                            let _ = sender.send(super::AsyncRuntimeRequestEnvelope::new(
                                super::AsyncRuntimeRequest::CompleteRetainedPromptHookContinuation {
                                    event: Box::new(event),
                                    observation: Box::new(observation),
                                },
                            )).await;
                        });
                    }
                    Ok(None) => self.service.cancel_retained_prompt_hook(&owner),
                    Err(error) => {
                        self.service.cancel_retained_prompt_hook(&owner);
                        return Err(error);
                    }
                }
            }
        }
        result
    }

    /// Runs the apply runtime persistence event operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    pub(super) fn apply_runtime_persistence_event(
        &mut self,
        persistence_event: PersistenceEvent,
    ) -> Result<RuntimeTransition> {
        let (persistence_event, mut claim_id, attempt) = match persistence_event {
            PersistenceEvent::TranscriptClaim {
                claim_id,
                attempt,
                outcome,
            } => (*outcome, Some(claim_id), attempt),
            event => (event, None, None),
        };
        if let PersistenceEvent::SessionArchiveCompleted {
            conversation_id,
            operation,
            ..
        }
        | PersistenceEvent::SessionArchiveFailed {
            conversation_id,
            operation,
            ..
        } = &persistence_event
        {
            let Some((id, token)) = claim_id.take().zip(attempt.as_ref()) else {
                return Ok(RuntimeTransition::default());
            };
            if !self.side_effect_routes.settle_archive_attempt(
                id,
                token,
                conversation_id,
                *operation,
            ) {
                return Ok(RuntimeTransition::default());
            }
            self.resume_history_deferred_receipts();
        } else if let PersistenceEvent::SavedSessionRetentionCompleted { schedule_next, .. }
        | PersistenceEvent::SavedSessionRetentionFailed { schedule_next, .. } =
            &persistence_event
        {
            let Some((id, token)) = claim_id.take().zip(attempt.as_ref()) else {
                return Ok(RuntimeTransition::default());
            };
            if !self
                .side_effect_routes
                .settle_retention_attempt(id, token, *schedule_next)
            {
                return Ok(RuntimeTransition::default());
            }
            self.resume_history_deferred_receipts();
        }
        let metadata_owner = match &persistence_event {
            PersistenceEvent::AgentSessionMetadataCompleted {
                mezzanine_session_id,
                generation,
                path,
                ..
            } => Some((mezzanine_session_id, generation, path)),
            PersistenceEvent::AgentSessionMetadataFailed { effect, path, .. } => {
                match effect.as_ref() {
                    RuntimeSideEffect::PersistAgentSessionMetadata {
                        mezzanine_session_id,
                        generation,
                        ..
                    } => Some((mezzanine_session_id, generation, path)),
                    _ => return Ok(RuntimeTransition::default()),
                }
            }
            _ => None,
        };
        if let Some((session, generation, path)) = metadata_owner {
            let Some((id, token)) = claim_id.take().zip(attempt.as_ref()) else {
                return Ok(RuntimeTransition::default());
            };
            if !self.side_effect_routes.settle_metadata_attempt(
                id,
                token,
                session,
                *generation,
                path,
            ) {
                return Ok(RuntimeTransition::default());
            }
            self.resume_history_deferred_receipts();
        }
        match &persistence_event {
            PersistenceEvent::PresentationCompleted {
                conversation_id,
                path,
                attempts,
                entries,
                ..
            }
            | PersistenceEvent::PresentationFailed {
                conversation_id,
                path,
                attempts,
                entries,
                ..
            } if *entries != 0 => {
                let Some((id, token)) = claim_id.take().zip(attempt.as_ref()) else {
                    return Ok(RuntimeTransition::default());
                };
                if !self.side_effect_routes.settle_presentation_batch(
                    id,
                    token,
                    conversation_id,
                    path,
                    attempts,
                    *entries,
                ) {
                    return Ok(RuntimeTransition::default());
                }
                self.resume_history_deferred_receipts();
            }
            PersistenceEvent::SteeringPresentationSettled {
                conversation_id,
                path,
                generation,
                ..
            } => {
                let Some((id, token)) = claim_id.take().zip(attempt.as_ref()) else {
                    return Ok(RuntimeTransition::default());
                };
                if !self.side_effect_routes.settle_steering_attempt(
                    id,
                    token,
                    conversation_id,
                    path,
                    *generation,
                ) {
                    return Ok(RuntimeTransition::default());
                }
                self.resume_history_deferred_receipts();
            }
            _ => {}
        }
        let mut persistence_event = match persistence_event {
            PersistenceEvent::ReplayEpochCompleted { completion } => {
                if let Some(id) = claim_id {
                    if !attempt.as_ref().is_some_and(|token| {
                        self.side_effect_routes
                            .settle_replay_epoch_attempt(id, token, &completion)
                    }) {
                        return Ok(RuntimeTransition::default());
                    }
                    self.resume_history_deferred_receipts();
                }
                let pane = completion.pane().to_owned();
                let generation = completion.generation();
                if self
                    .service
                    .replay_epoch_publication(&pane, generation)
                    .is_none()
                {
                    return Ok(RuntimeTransition::default());
                }
                let mut transition = self.service.apply_persistence_transition(
                    PersistenceEvent::ReplayEpochCompleted { completion },
                )?;
                if transition.applied {
                    transition
                        .side_effects
                        .extend(self.refresh_replay_epoch_publication_timer(&pane, generation));
                    transition
                        .side_effects
                        .extend(self.pending_provider_dispatch_side_effects()?);
                }
                return Ok(transition);
            }
            event => event,
        };
        if matches!(
            &persistence_event,
            PersistenceEvent::InitialTranscriptCompleted { .. }
                | PersistenceEvent::InitialTranscriptFailed { .. }
        ) {
            return self.apply_initial_transcript_persistence_event(
                persistence_event,
                claim_id,
                attempt.as_ref(),
            );
        }
        let mut transcript_store = None;
        let mut direct_submission = false;
        if let Some(claim_id) = claim_id {
            let (entries, path) = match &persistence_event {
                PersistenceEvent::TranscriptCompleted {
                    batch: entries,
                    path,
                    ..
                }
                | PersistenceEvent::TranscriptFailed {
                    batch: entries,
                    path,
                    ..
                } => (entries, path),
                _ => return Ok(RuntimeTransition::default()),
            };
            if attempt.is_some() {
                let Some((store, direct)) = self
                    .side_effect_routes
                    .physical_transcript_claim_store(claim_id, entries, path)
                else {
                    return Ok(RuntimeTransition::default());
                };
                transcript_store = Some(store);
                direct_submission = direct;
            } else if !self
                .side_effect_routes
                .owns_claimed_transcript_id(claim_id, entries, path)
            {
                return Ok(RuntimeTransition::default());
            }
        }
        let completed_claim = match &persistence_event {
            PersistenceEvent::TranscriptCompleted {
                batch: entries,
                path,
                ..
            } => Some((entries.clone(), path.clone())),
            _ => None,
        };
        if let PersistenceEvent::TranscriptCompleted {
            conversation_id,
            first_sequence,
            batch: entries,
            ..
        }
        | PersistenceEvent::TranscriptFailed {
            conversation_id,
            first_sequence,
            batch: entries,
            ..
        } = &persistence_event
            && (entries.entries().first().is_none_or(|first| {
                first.conversation_id != *conversation_id || first.sequence != *first_sequence
            }) || entries
                .entries()
                .iter()
                .any(|entry| entry.conversation_id != *conversation_id))
        {
            return Ok(RuntimeTransition::default());
        }
        if let PersistenceEvent::TranscriptCompleted {
            batch: entries,
            path,
            ..
        }
        | PersistenceEvent::TranscriptFailed {
            batch: entries,
            path,
            ..
        } = &persistence_event
            && (!self
                .side_effect_routes
                .owns_claimed_transcript(entries, path)
                || (attempt.is_none()
                    && self
                        .service
                        .checked_archive_requires_transcript_attempt(path, entries))
                || (claim_id.is_none()
                    && (self
                        .side_effect_routes
                        .requires_transcript_attempt(entries, path)
                        || self
                            .service
                            .joined_archive_requires_transcript_claim(path, entries))))
        {
            return Ok(RuntimeTransition::default());
        }
        if let Some(id) = claim_id
            && !self
                .side_effect_routes
                .observe_transcript_attempt(id, attempt.as_ref())
        {
            return Ok(RuntimeTransition::default());
        }
        let observed_write_failure = match (&persistence_event, claim_id, attempt.as_ref()) {
            (
                PersistenceEvent::TranscriptFailed {
                    error, evidence, ..
                },
                Some(id),
                Some(_),
            ) => Some(
                self.side_effect_routes
                    .record_transcript_attempt_failure(id, *evidence, error),
            ),
            _ => None,
        };
        if let PersistenceEvent::TranscriptFailed {
            batch,
            path,
            error,
            retryable,
            ..
        } = &mut persistence_event
            && let Some(store) = transcript_store.as_ref()
            && self.service.is_reuse_archive_append(store, path, batch)
        {
            *retryable = false;
            *error =
                "original reuse archive append did not settle; start a fresh conversation".into();
        }
        if let PersistenceEvent::TranscriptFailed {
            batch,
            path,
            error,
            retryable,
            ..
        } = &mut persistence_event
            && *retryable
            && let (Some(id), Some(store)) = (claim_id, transcript_store.as_ref())
        {
            let archive = if self
                .service
                .owns_native_filesystem_archive_write(store, path, batch)
            {
                Some("native filesystem")
            } else if self.service.is_ordinary_mcp_archive_append(path, batch) {
                Some("ordinary MCP")
            } else {
                None
            };
            if let Some(archive) = archive
                && self
                    .side_effect_routes
                    .completion_archive_write_retry_exhausted(id)
            {
                *retryable = false;
                *error = format!("{archive} archive write retries exhausted: {error}");
            }
        }
        match &persistence_event {
            PersistenceEvent::TranscriptFailed {
                batch: entries,
                path,
                retryable: true,
                ..
            } => {
                if let Some(id) = claim_id {
                    self.side_effect_routes.retry_claimed_transcript_id(id);
                } else {
                    self.side_effect_routes
                        .retry_claimed_transcript(entries, path);
                }
            }
            PersistenceEvent::TranscriptFailed {
                batch: entries,
                path,
                retryable: false,
                ..
            } => {
                if let Some(id) = claim_id {
                    if transcript_store.as_ref().is_some_and(|store| {
                        self.service.is_reuse_archive_append(store, path, entries)
                    }) {
                        self.side_effect_routes.quarantine_reuse_archive_claim(id);
                    } else {
                        self.side_effect_routes
                            .block_claimed_transcript_id(id, entries, path);
                    }
                } else {
                    self.side_effect_routes
                        .block_claimed_transcript(entries, path);
                }
            }
            _ => {}
        }
        let mut transition = self.service.apply_persistence_transition_from_store(
            persistence_event,
            transcript_store.as_ref(),
            observed_write_failure,
            true,
        )?;
        if !transition.applied
            && direct_submission
            && let (Some(id), Some((entries, path))) = (claim_id, &completed_claim)
        {
            // The original physical callback was authenticated above. A direct
            // submission need not have a service write owner to retire its claim.
            self.side_effect_routes
                .settle_claimed_transcript_id(id, entries, path);
        }
        if transition.applied
            && let Some((entries, path)) = completed_claim
        {
            if let Some(id) = claim_id {
                self.side_effect_routes
                    .settle_claimed_transcript_id(id, &entries, &path);
            } else {
                self.side_effect_routes
                    .settle_claimed_transcript(&entries, &path);
            }
            self.service.start_ready_agent_turns()?;
            transition
                .side_effects
                .extend(self.pending_provider_dispatch_side_effects()?);
        }
        if transition.applied {
            // Successful settlement releases waits; exhausted writes report a
            // local loop failure while preserving their original source fence.
            self.dispatch_pending_agent_prompt_history();
        }
        self.queue_peer_message_delivery_timer_if_needed(async_runtime_current_unix_millis())?;
        Ok(transition)
    }

    /// Runs the apply runtime agent provider event operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    pub(super) async fn apply_runtime_agent_provider_event(
        &mut self,
        provider_event: AgentProviderEvent,
    ) -> Result<RuntimeTransition> {
        let (provider_event, budget_settlement) = match provider_event {
            AgentProviderEvent::BudgetSettled {
                completion,
                settlement,
            } => {
                if !matches!(
                    *completion,
                    AgentProviderEvent::Completed { .. }
                        | AgentProviderEvent::RoutingSelected { .. }
                ) {
                    return Err(MezError::invalid_args(
                        "budget settlement requires one successful provider result",
                    ));
                }
                if !settlement.matches_result(&completion) {
                    return Err(MezError::conflict(
                        "original budget completion result changed",
                    ));
                }
                (*completion, Some(settlement))
            }
            event => (event, None),
        };
        let (provider_event, local_request_failure) = match provider_event {
            AgentProviderEvent::LocalRequestFailure { failure } => {
                if !matches!(
                    *failure,
                    AgentProviderEvent::Failed { .. } | AgentProviderEvent::CanonicalFailure { .. }
                ) {
                    return Err(crate::MezError::invalid_args(
                        "local request wrapper requires one provider failure",
                    ));
                }
                (*failure, true)
            }
            event => (event, false),
        };
        let (provider_event, summary_stopped) = match provider_event {
            AgentProviderEvent::SummaryStopped { failure } => {
                if !matches!(
                    *failure,
                    AgentProviderEvent::Failed { .. } | AgentProviderEvent::CanonicalFailure { .. }
                ) {
                    return Err(MezError::invalid_args(
                        "summary stop wrapper requires one provider failure",
                    ));
                }
                (*failure, true)
            }
            event => (event, false),
        };
        let (provider_event, recovery, incurred_usage) = match provider_event {
            AgentProviderEvent::CanonicalFailure {
                failure,
                recovery,
                usage,
            } => {
                if !matches!(*failure, AgentProviderEvent::Failed { .. }) {
                    return Err(crate::MezError::invalid_args(
                        "canonical recovery wrapper requires one failure event",
                    ));
                }
                (*failure, Some(recovery), Some(usage))
            }
            event => (event, None, None),
        };
        match provider_event {
            AgentProviderEvent::CanonicalFailure { .. }
            | AgentProviderEvent::BudgetSettled { .. }
            | AgentProviderEvent::SummaryStopped { .. }
            | AgentProviderEvent::LocalRequestFailure { .. } => {
                unreachable!("the validated wrapper is unwrapped once above")
            }
            AgentProviderEvent::WireRequestObserved { observation } => self
                .service
                .apply_provider_wire_request_observation(*observation),
            AgentProviderEvent::RoutingSelected {
                agent_id,
                turn_id,
                claim_generation,
                mut selection,
            } => {
                let accounted = self.service.settle_provider_request_usage(
                    &agent_id,
                    &turn_id,
                    claim_generation,
                    &selection.routing_token_usage_by_model,
                );
                if budget_settlement.as_ref().is_some_and(|settlement| {
                    !self.service.budget_provider_settlement_matches(
                        &agent_id,
                        &turn_id,
                        claim_generation,
                        settlement,
                    )
                }) {
                    return Ok(RuntimeTransition::default());
                }
                if !self
                    .service
                    .agent_provider_claim_matches(&agent_id, &turn_id, claim_generation)
                {
                    return Ok(RuntimeTransition::default());
                }
                let claim_cancellations = self.provider_claim_cancel_timer_side_effects(&turn_id);
                self.service.clear_claimed_agent_provider_task(&turn_id);
                self.service
                    .clear_agent_provider_retry_attempt(turn_id.as_str());
                self.timers.provider_retry.remove(turn_id.as_str());
                if accounted {
                    // The issued accounting owner already charged these counters.
                    selection.routing_token_usage_by_model.clear();
                }
                let mut transition = self
                    .service
                    .apply_routing_selected_transition(&agent_id, &turn_id, *selection)?;
                if transition.applied {
                    transition
                        .side_effects
                        .extend(self.pending_provider_dispatch_side_effects()?);
                }
                transition.side_effects.extend(claim_cancellations);
                Ok(transition)
            }
            AgentProviderEvent::Failed {
                agent_id,
                turn_id,
                claim_generation,
                kind,
                message,
                provider_failure_json,
                provider_raw_text,
                provider_output_limit_state,
            } => {
                let rejected_model = self.service.claimed_provider_model_for_diagnostic(
                    &agent_id,
                    &turn_id,
                    claim_generation,
                );
                let accounted = if let Some(usage) = incurred_usage {
                    self.service.settle_provider_failure_usage(
                        &agent_id,
                        &turn_id,
                        claim_generation,
                        usage,
                    )
                } else {
                    self.service.settle_provider_cutoff_usage(
                        &agent_id,
                        &turn_id,
                        claim_generation,
                        provider_output_limit_state.as_deref(),
                    )
                };
                if !self
                    .service
                    .agent_provider_claim_matches(&agent_id, &turn_id, claim_generation)
                {
                    return Ok(RuntimeTransition::default());
                }
                let claim_cancellations = self.provider_claim_cancel_timer_side_effects(&turn_id);
                self.service.clear_claimed_agent_provider_task(&turn_id);
                self.service.ingest_provider_log(
                    "",
                    &turn_id,
                    crate::runtime::RuntimeProviderLogInput::DiscardProvisional,
                )?;
                let retry_class = match provider_event_error_kind(&kind) {
                    Some(parsed_kind) => provider_error_retry_class_from_parts(
                        parsed_kind,
                        &message,
                        provider_failure_json.as_deref(),
                    ),
                    None => ProviderErrorRetryClass::NonRetryable,
                };
                let mut error = provider_event_error_from_parts(
                    &kind,
                    &message,
                    provider_failure_json.as_deref(),
                    provider_raw_text.as_deref(),
                );
                if local_request_failure {
                    error = error.with_agent_request_assembly_failure();
                }
                if summary_stopped {
                    error = error.with_provider_summary_stop();
                }
                if let Some(state) = provider_output_limit_state {
                    error = error.with_provider_output_limit_state(*state);
                }
                if let Some(facts) = recovery.filter(|facts| {
                    facts.turn_id == turn_id
                        && facts.agent_id == agent_id.as_str()
                        && self
                            .service
                            .agent_turn_model_profile(&turn_id)
                            .is_some_and(|profile| {
                                facts.provider == profile.provider && facts.model == profile.model
                            })
                }) {
                    if let Some(turn) = self.service.agent_turn_ledger().turn(&turn_id).cloned() {
                        self.service.append_agent_trace_turn_event(
                            &turn.pane_id,
                            &turn_id,
                            &facts.diagnostic_line(),
                        )?;
                    }
                    error = error.with_recovery_facts(*facts);
                    if let Some(facts) = error.recovery_facts() {
                        self.service.record_agent_provider_invocation(facts);
                    }
                }
                if !accounted
                    && let Some(turn) = self.service.agent_turn_ledger().turn(&turn_id).cloned()
                {
                    self.service.record_agent_output_cutoff_usage(&turn, &error);
                }
                let recovery = decide_provider_failure_recovery(
                    &error,
                    retry_class,
                    self.service
                        .provider_failure_recovery_eligibility(agent_id.as_str(), &turn_id),
                );
                if recovery == ProviderFailureRecoveryDecision::Ignore {
                    return Ok(RuntimeTransition {
                        applied: false,
                        side_effects: claim_cancellations,
                    });
                }
                if recovery == ProviderFailureRecoveryDecision::RepairMaap
                    && let Some(mut application) = self
                        .service
                        .schedule_agent_provider_repair_transition(&agent_id, &turn_id, &error)?
                {
                    if application.applied {
                        application
                            .side_effects
                            .extend(self.render_side_effects(RenderInvalidationReason::FullRedraw));
                        application
                            .side_effects
                            .extend(self.pending_provider_dispatch_side_effects()?);
                    }
                    application.side_effects.extend(claim_cancellations);
                    return Ok(application);
                }
                if let ProviderFailureRecoveryDecision::OutputLimit { attempt } = recovery {
                    if self.service.recover_agent_provider_output_limit_failure(
                        &agent_id, &turn_id, &error, attempt,
                    )? && self.service.queue_agent_provider_retry_task(
                        &turn_id,
                        u64::from(attempt),
                        None,
                    )? {
                        let mut side_effects =
                            self.render_side_effects(RenderInvalidationReason::FullRedraw);
                        side_effects.extend(self.pending_provider_dispatch_side_effects()?);
                        side_effects.extend(claim_cancellations);
                        return Ok(RuntimeTransition {
                            applied: true,
                            side_effects,
                        });
                    }
                    self.service
                        .clear_agent_provider_retry_attempt(turn_id.as_str());
                    self.timers.provider_retry.remove(turn_id.as_str());
                    let mut transition = self
                        .service
                        .apply_agent_provider_failed_transition(&agent_id, &turn_id, &error)?;
                    transition.side_effects.extend(claim_cancellations);
                    return Ok(transition);
                }
                if matches!(
                    recovery,
                    ProviderFailureRecoveryDecision::ContextLimit
                        | ProviderFailureRecoveryDecision::RetryTransport
                ) && let Some(mut application) =
                    self.service.schedule_agent_provider_retry_with_evidence(
                        &agent_id,
                        &turn_id,
                        retry_class,
                        &mut error,
                    )?
                {
                    if application.applied {
                        application
                            .side_effects
                            .extend(self.render_side_effects(RenderInvalidationReason::FullRedraw));
                    } else {
                        self.timers.provider_retry.remove(turn_id.as_str());
                    }
                    application.side_effects.extend(claim_cancellations);
                    return Ok(application);
                }
                error.record_rejected_model_for_missing_compaction_budget(rejected_model);
                self.service
                    .clear_agent_provider_retry_attempt(turn_id.as_str());
                self.timers.provider_retry.remove(turn_id.as_str());
                let mut transition = self
                    .service
                    .apply_agent_provider_failed_transition(&agent_id, &turn_id, &error)?;
                transition.side_effects.extend(claim_cancellations);
                Ok(transition)
            }
            AgentProviderEvent::StreamingSay {
                agent_id,
                turn_id,
                pane_id,
                claim_generation,
                event,
            } => {
                if !self
                    .service
                    .agent_provider_claim_matches(&agent_id, &turn_id, claim_generation)
                {
                    return Ok(RuntimeTransition::default());
                }
                Ok(self.service.apply_agent_provider_streaming_say_transition(
                    &agent_id, &turn_id, &pane_id, &event,
                ))
            }
            AgentProviderEvent::Completed {
                agent_id,
                turn_id,
                claim_generation,
                execution,
            } => {
                let accounted = self.service.settle_provider_execution_usage(
                    &agent_id,
                    &turn_id,
                    claim_generation,
                    &execution,
                );
                if budget_settlement.as_ref().is_some_and(|settlement| {
                    !self.service.budget_provider_settlement_matches(
                        &agent_id,
                        &turn_id,
                        claim_generation,
                        settlement,
                    )
                }) {
                    return Ok(RuntimeTransition::default());
                }
                if !self
                    .service
                    .agent_provider_claim_matches(&agent_id, &turn_id, claim_generation)
                {
                    return Ok(RuntimeTransition::default());
                }
                let claim_cancellations = self.provider_claim_cancel_timer_side_effects(&turn_id);
                self.service
                    .clear_agent_provider_retry_attempt(turn_id.as_str());
                self.timers.provider_retry.remove(turn_id.as_str());
                let mut transition = if accounted {
                    self.service
                        .apply_accounted_provider_completed_transition(
                            &agent_id, &turn_id, *execution,
                        )
                        .await?
                } else {
                    self.service
                        .apply_agent_provider_completed_transition(&agent_id, &turn_id, *execution)
                        .await?
                };
                self.admit_provider_settlement_deadline(&turn_id, &mut transition)?;
                if transition.applied {
                    transition
                        .side_effects
                        .extend(self.pending_provider_dispatch_side_effects()?);
                }
                transition.side_effects.extend(claim_cancellations);
                Ok(transition)
            }
            AgentProviderEvent::PersistenceSettled { outcome } => {
                let turn_id = outcome.turn.turn_id.clone();
                let generation = outcome.generation;
                // Stale issued outcomes still require original diagnostic
                // custody. They may not cancel/rearm a replacement's timers.
                let was_current = self.service.agent_provider_persistence_generation(&turn_id)
                    == Some(generation);
                let mut transition = if self
                    .service
                    .independent_provider_bookkeeping_conflicted(&outcome)
                {
                    self.service.apply_agent_provider_persistence_failed_transition(
                        &turn_id, generation, &outcome.provider_id, "bookkeeping_conflict",
                        "transcript ownership changed during the independent read; result discarded without replay",
                    )?
                } else {
                    self.service
                        .apply_agent_provider_persistence_settled_transition(*outcome)
                        .await?
                };
                if was_current
                    && self.service.agent_provider_persistence_generation(&turn_id)
                        != Some(generation)
                {
                    transition.side_effects.extend(
                        self.provider_persistence_cancel_timer_side_effects(&turn_id, generation),
                    );
                    self.admit_provider_settlement_deadline(&turn_id, &mut transition)?;
                }
                if transition.applied {
                    transition
                        .side_effects
                        .extend(self.pending_provider_dispatch_side_effects()?);
                }
                Ok(transition)
            }
            AgentProviderEvent::PersistenceFailed {
                turn_id,
                generation,
                provider_id,
                kind,
                message,
            } => {
                let mut transition = self
                    .service
                    .apply_agent_provider_persistence_failed_transition(
                        &turn_id,
                        generation,
                        &provider_id,
                        &kind,
                        &message,
                    )?;
                if self.service.agent_provider_persistence_generation(&turn_id) != Some(generation)
                {
                    transition.side_effects.extend(
                        self.provider_persistence_cancel_timer_side_effects(&turn_id, generation),
                    );
                }
                if transition.applied {
                    transition
                        .side_effects
                        .extend(self.pending_provider_dispatch_side_effects()?);
                }
                Ok(transition)
            }
        }
    }

    /// Resume only original suffixes, then enroll their exact persistence
    /// generations before any deferred Work can leave the serialized actor.
    /// Existing fork-phase clocks survive the config gap; failure uses the
    /// ordinary queued-work retirement path rather than dispatch without a lease.
    pub(super) async fn resume_actor_config_continuations(&mut self) -> Result<RuntimeTransition> {
        let ids = self
            .service
            .retained_config_continuation_turn_ids()
            .cloned()
            .collect::<Vec<_>>();
        // Resumption is not transactional: a later owner's cleanup may fail
        // after an earlier suffix has already queued Work. Even on that error,
        // disposition every snapshotted generation before returning to ingress.
        let resumed = Box::pin(self.service.resume_retained_config_continuations()).await;
        let mut transition = RuntimeTransition {
            applied: resumed.as_ref().is_ok_and(|count| *count > 0),
            side_effects: Vec::new(),
        };
        let mut admission_error = None;
        for id in ids {
            // Admission withdraws queued Work before its fallible failure
            // settlement. One such error must not skip later owners' leases.
            if let Err(error) = self.admit_provider_settlement_deadline(&id, &mut transition) {
                admission_error.get_or_insert(error);
            }
        }
        // Finished/Stopped retained owners no longer require their suspended
        // response clocks. Do not leave an old same-generation callback live.
        let stale = self
            .timers
            .provider_persistence
            .iter()
            .filter(|(id, _)| {
                self.service
                    .agent_provider_persistence_generation(id)
                    .is_none()
                    && !self.service.retained_config_continuation_owns_turn(id)
            })
            .map(|(id, clock)| (id.clone(), clock.key.clone()))
            .collect::<Vec<_>>();
        for (id, key) in stale {
            self.timers.provider_persistence.remove(&id);
            transition
                .side_effects
                .push(RuntimeSideEffect::CancelTimer { key });
        }
        // Preserve the initiating resume error rather than replacing it with
        // later retirement diagnostics. Neither error permits effect replay.
        resumed?;
        if let Some(error) = admission_error {
            return Err(error);
        }
        Ok(transition)
    }

    /// Advance original action custody before exposing any resulting work.
    pub(super) async fn resume_actor_search_suffix(&mut self) -> Result<()> {
        if self.service.retained_search_suffix_recovery_needed() {
            let transition = Box::pin(self.resume_actor_config_continuations()).await?;
            self.queue_runtime_side_effects(transition.side_effects)?;
        }
        Ok(())
    }

    /// A new generation or delayed timer-worker offer cannot renew this allowance.
    /// Failed admission retires only that undispatched generation, including
    /// a second memory/issue phase created after a fork-history continuation.
    pub(super) fn admit_provider_settlement_deadline(
        &mut self,
        turn_id: &str,
        transition: &mut RuntimeTransition,
    ) -> Result<()> {
        let Some(generation) = self.service.agent_provider_persistence_generation(turn_id) else {
            return Ok(());
        };
        self.reconcile_persistence_budget_clock(turn_id);
        let held = self
            .timers
            .provider_persistence
            .get(turn_id)
            .is_some_and(|clock| clock.held());
        let original_deadline = self
            .timers
            .provider_persistence
            .get(turn_id)
            .map(|clock| clock.deadline)
            .unwrap_or_else(|| {
                tokio::time::Instant::now()
                    + std::time::Duration::from_millis(
                        super::DEFAULT_PROVIDER_PERSISTENCE_TIMEOUT_MS,
                    )
            });
        if !held && original_deadline <= tokio::time::Instant::now() {
            self.timers.provider_persistence.remove(turn_id);
            self.service
                .retire_queued_provider_settlement(turn_id, generation);
            self.side_effect_routes
                .retire_queued_provider_settlement(turn_id, generation);
            transition.side_effects.retain(|effect| {
                !matches!(effect, RuntimeSideEffect::SettleAgentProviderPersistence { work }
                    if work.turn.turn_id == turn_id && work.generation == generation)
            });
            let failure = match self.service.expire_reuse_terminal_persistence(
                turn_id,
                generation,
                "stage=before_continuation_admission",
            )? {
                Some(transition) => transition,
                None => self.service.apply_agent_provider_persistence_failed_transition(
                    turn_id, generation, "persistence_timeout", "persistence_timeout",
                    "original persistence deadline elapsed (stage=before_continuation_admission); earlier writes may have committed and must not be replayed",
                )?,
            };
            transition.applied |= failure.applied;
            transition.side_effects.extend(failure.side_effects);
            return Ok(());
        }
        let key = RuntimeTimerKey::new(RuntimeTimerKind::ProviderPersistence, turn_id, generation);
        let deadline = if held {
            RuntimeSideEffect::ScheduleTimer {
                key,
                delay_ms: 1000,
            }
        } else {
            RuntimeSideEffect::ScheduleTimerAt {
                key,
                deadline: original_deadline,
            }
        };
        if let Err(error) = self.queue_runtime_side_effects(vec![deadline]) {
            self.timers.provider_persistence.remove(turn_id);
            self.service
                .retire_queued_provider_settlement(turn_id, generation);
            self.side_effect_routes
                .retire_queued_provider_settlement(turn_id, generation);
            let failure = self.service.apply_agent_provider_persistence_failed_transition(
                turn_id, generation, "persistence_deadline_admission", "persistence_deadline_admission",
                &format!("persistence deadline could not be admitted: {}; writes may have committed and must not be replayed", error.message()),
            )?;
            transition.applied |= failure.applied;
            transition.side_effects.extend(failure.side_effects);
        }
        Ok(())
    }

    /// Runs the apply runtime shutdown event operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    pub(super) fn apply_runtime_shutdown_event(
        &mut self,
        shutdown: ShutdownEvent,
    ) -> Result<RuntimeTransition> {
        self.service.apply_shutdown_transition(shutdown)
    }
}
