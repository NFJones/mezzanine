//! Async Runtime Side Effects implementation.
//!
//! This module owns the async runtime side effects boundary for Mezzanine. It keeps related
//! state transitions and helper routines localized so neighboring modules
//! interact through typed APIs instead of duplicating subsystem details.

use super::{
    AsyncAttachedTerminalIo, AsyncHookEvent, AsyncRuntimeService, AsyncRuntimeServiceExit,
    AsyncRuntimeSessionHandle, AttachedTerminalFdRole, ClientId,
    DEFAULT_ATTACHED_TERMINAL_OUTPUT_WRITE_LIMIT_BYTES, Duration, MezError, PersistenceEvent,
    PersistenceTarget, PersistenceWriteMode, Result, RuntimeEvent, RuntimeEventBatch,
    RuntimeLifecycleState, RuntimeSideEffect, RuntimeTimerKey, TimerEvent, sleep,
};
#[cfg(test)]
use super::{ClientStatusLine, TerminalClientLoopConfig};
use futures_util::stream::{FuturesUnordered, StreamExt};
use std::collections::{BTreeMap, VecDeque};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};
use tokio::fs::{self, OpenOptions};
use tokio::io::AsyncWriteExt;
use tokio::sync::watch;
use tokio::task::JoinSet;
use tokio::time::Instant;

use crate::host::terminal::attached_terminal_output_disconnected;
use crate::host::terminal::read_host_clipboard_plan_async;
use crate::integrations::hooks::{
    HookExecutionPlan, ProgramHookLaunchOutcome, execute_offered_program_hook,
};
use crate::runtime::{
    MAX_CONCURRENT_PANE_STATUS_PROVIDERS, SessionArchiveOperation, TranscriptWriteFailureEvidence,
    apply_registry_update_async, execute_pane_status_provider_launch,
    execute_runtime_status_pill_refresh_plan_with_cancellation,
};
use crate::security::audit::AuditRetentionPolicy;
use crate::storage::transcript::AgentTranscriptStore;
#[cfg(test)]
use mez_agent::transcript::TranscriptEntry;

// Async side-effect worker scaffolding.

/// Configuration for the async runtime side-effect drain service.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AsyncRuntimeSideEffectServiceConfig {
    /// Maximum drain polls before the service returns.
    pub max_polls: u64,
    /// Maximum side effects drained from the actor in one poll.
    pub drain_limit: usize,
    /// Sleep interval after an empty drain.
    pub idle_interval: Duration,
}

impl Default for AsyncRuntimeSideEffectServiceConfig {
    /// Runs the default operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    fn default() -> Self {
        Self {
            max_polls: u64::MAX,
            drain_limit: 64,
            idle_interval: Duration::from_millis(100),
        }
    }
}

impl AsyncRuntimeSideEffectServiceConfig {
    /// Validates side-effect worker bounds.
    pub fn validate(self) -> Result<()> {
        if self.max_polls == 0 {
            return Err(MezError::invalid_args(
                "async side-effect service max_polls must be greater than zero",
            ));
        }
        if self.drain_limit == 0 {
            return Err(MezError::invalid_args(
                "async side-effect service drain limit must be greater than zero",
            ));
        }
        if self.idle_interval.is_zero() {
            return Err(MezError::invalid_args(
                "async side-effect service idle interval must be greater than zero",
            ));
        }
        Ok(())
    }
}

/// Report returned by the side-effect drain service.
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg(test)]
pub struct AsyncRuntimeSideEffectServiceReport {
    /// Number of actor drain polls attempted.
    pub polls: u64,
    /// Number of side effects drained from the actor.
    pub drained: u64,
    /// Number of side effects successfully handed to the worker callback.
    pub applied: u64,
    /// Runtime lifecycle state seen at service exit.
    pub terminal_state: RuntimeLifecycleState,
}

/// Carries Async Client Output Flush Service Report state for this subsystem.
///
/// The type keeps related data explicit so callers can inspect and move
/// structured runtime state without parsing display text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AsyncClientOutputFlushServiceReport {
    /// Stores the polls value for this data structure.
    ///
    /// The field is part of the structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub polls: u64,
    /// Stores the drained value for this data structure.
    ///
    /// The field is part of structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub drained: u64,
    /// Stores the flushed value for this data structure.
    ///
    /// The field is part of the structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub flushed: u64,
    /// Stores the bytes written value for this data structure.
    ///
    /// The field is part of structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub bytes_written: usize,
    /// Number of bounded output writes that left bytes pending.
    pub partial_writes: u64,
    /// Bytes retained by the attached terminal endpoint after this flush pass.
    pub pending_output_bytes: usize,
    /// Stores the output hangups value for this data structure.
    ///
    /// The field is part of the structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub output_hangups: u64,
    /// Stores the error roles value for this data structure.
    ///
    /// The field is part of structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub error_roles: Vec<AttachedTerminalFdRole>,
    /// Stores the terminal state value for this data structure.
    ///
    /// The field is part of the structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub terminal_state: RuntimeLifecycleState,
}

/// Report returned by the runtime timer side-effect worker.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AsyncRuntimeTimerServiceReport {
    /// Number of drain/deadline polls attempted.
    pub polls: u64,
    /// Number of timer side effects drained from the actor.
    pub drained: u64,
    /// Number of schedule requests accepted into the worker's timer table.
    pub scheduled: u64,
    /// Number of active timer entries cancelled before firing.
    pub cancelled: u64,
    /// Number of timers fired and submitted as runtime events.
    pub fired: u64,
    /// Number of timer events accepted by actor ingress.
    pub submitted_events: usize,
    /// Number of timer events that applied a state transition.
    pub applied_events: usize,
    /// Runtime lifecycle state seen at service exit.
    pub terminal_state: RuntimeLifecycleState,
}

/// Report returned by the async persistence side-effect worker.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AsyncPersistenceSideEffectServiceReport {
    /// Number of actor drain polls attempted.
    pub polls: u64,
    /// Number of persistence side effects drained from the actor.
    pub drained: u64,
    /// Number of compatible audit append batches durably persisted.
    pub audit_batches: u64,
    /// Number of audit retention scans completed after a durable append.
    pub audit_retention_runs: u64,
    /// Number of writes that completed successfully.
    pub completed: u64,
    /// Number of writes that failed and were reported through typed events.
    pub failed: u64,
    /// Number of payload bytes successfully written.
    pub bytes_written: usize,
    /// Number of persistence events accepted by actor ingress.
    pub submitted_events: usize,
    /// Number of persistence events that applied a state transition.
    pub applied_events: usize,
    /// Runtime lifecycle state seen at service exit.
    pub terminal_state: RuntimeLifecycleState,
}

/// Report returned by the async hook side-effect worker.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AsyncHookSideEffectServiceReport {
    /// Number of actor drain polls attempted.
    pub polls: u64,
    /// Number of hook side effects drained from the actor.
    pub drained: u64,
    /// Number of hook executions completed and submitted to the actor.
    pub completed: u64,
    /// Number of hook execution worker failures submitted to the actor.
    pub failed: u64,
    /// Number of hook events accepted by actor ingress.
    pub submitted_events: usize,
    /// Number of hook events that applied a state transition.
    pub applied_events: usize,
    /// Runtime lifecycle state seen at service exit.
    pub terminal_state: RuntimeLifecycleState,
}

/// Report returned by the bounded host-clipboard side-effect worker.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AsyncHostClipboardSideEffectServiceReport {
    /// Number of actor drain polls attempted.
    pub polls: u64,
    /// Number of clipboard reads drained from the actor.
    pub drained: u64,
    /// Number of completion events submitted to actor ingress.
    pub submitted_events: usize,
    /// Number of completion events applied by the actor.
    pub applied_events: usize,
    /// Runtime lifecycle state seen at service exit.
    pub terminal_state: RuntimeLifecycleState,
}

/// Report returned by the command-backed status-pill worker.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AsyncStatusPillSideEffectServiceReport {
    /// Number of actor drain polls attempted.
    pub polls: u64,
    /// Number of refresh plans drained from the actor.
    pub drained: u64,
    /// Number of completion events submitted to actor ingress.
    pub submitted_events: usize,
    /// Number of completion events applied by the actor.
    pub applied_events: usize,
    /// Runtime lifecycle state seen at service exit.
    pub terminal_state: RuntimeLifecycleState,
}

/// Drains queued runtime side effects and hands each item to a worker callback.
///
/// This is the generic service boundary used while concrete render, pane I/O,
/// provider, hook, and persistence workers are split out. The callback is
/// synchronous by design: it should enqueue into a specific worker or update a
/// fake test sink, not perform blocking I/O inline.
#[cfg(test)]
pub async fn run_async_runtime_side_effect_service<A, S>(
    handle: &AsyncRuntimeSessionHandle,
    config: AsyncRuntimeSideEffectServiceConfig,
    mut apply: A,
    mut should_stop: S,
) -> Result<AsyncRuntimeSideEffectServiceReport>
where
    A: FnMut(RuntimeSideEffect) -> Result<()>,
    S: FnMut(u64, RuntimeLifecycleState) -> bool,
{
    config.validate()?;
    let mut lifecycle_watcher = handle.lifecycle_state_watcher();
    let mut side_effect_watcher = handle.side_effect_delivery_watcher();
    let mut report = AsyncRuntimeSideEffectServiceReport {
        polls: 0,
        drained: 0,
        applied: 0,
        terminal_state: *lifecycle_watcher.borrow(),
    };

    while report.polls < config.max_polls {
        let state = *lifecycle_watcher.borrow_and_update();
        report.terminal_state = state;
        if should_stop(report.polls, state) {
            return Ok(report);
        }

        report.polls = report.polls.saturating_add(1);
        let effects = handle
            .drain_runtime_side_effects(config.drain_limit)
            .await?;
        if effects.is_empty() {
            if report.polls >= config.max_polls {
                return Ok(report);
            }
            if should_stop(report.polls, state) {
                return Ok(report);
            }
            wait_for_side_effects_or_bounded_idle(
                &mut lifecycle_watcher,
                &mut side_effect_watcher,
                config,
            )
            .await;
            continue;
        }
        report.drained = report
            .drained
            .saturating_add(u64::try_from(effects.len()).unwrap_or(u64::MAX));
        for effect in effects {
            apply(effect)?;
            report.applied = report.applied.saturating_add(1);
        }
    }

    report.terminal_state = *lifecycle_watcher.borrow();
    Ok(report)
}

/// Builds an auxiliary supervised service for draining runtime side effects.
#[cfg(test)]
#[allow(
    dead_code,
    reason = "test-only adapter retained for focused boundary coverage"
)]
pub fn build_async_runtime_side_effect_service<A>(
    name: impl Into<String>,
    handle: AsyncRuntimeSessionHandle,
    config: AsyncRuntimeSideEffectServiceConfig,
    apply: A,
) -> Result<AsyncRuntimeService>
where
    A: FnMut(RuntimeSideEffect) -> Result<()> + Send + 'static,
{
    config.validate()?;
    let mut apply = apply;
    Ok(AsyncRuntimeService::new_auxiliary(name, async move {
        let report =
            run_async_runtime_side_effect_service(&handle, config, &mut apply, |_, state| {
                is_terminal_runtime_lifecycle_state(state)
            })
            .await?;
        Ok(AsyncRuntimeServiceExit::completed(report.applied))
    }))
}

/// Drains timer side effects, maintains active Tokio deadlines, and submits
/// `TimerEvent` values through the runtime actor when deadlines expire.
///
/// The worker owns only timer deadlines. Timer effects stay in the actor queue
/// until this worker drains them, and timer firings re-enter actor state through
/// normal typed event ingress so stale generation checks and side effects remain
/// centralized.
pub async fn run_async_runtime_timer_side_effect_service<S>(
    handle: &AsyncRuntimeSessionHandle,
    config: AsyncRuntimeSideEffectServiceConfig,
    base_now_ms: u64,
    mut should_stop: S,
) -> Result<AsyncRuntimeTimerServiceReport>
where
    S: FnMut(u64, RuntimeLifecycleState) -> bool,
{
    config.validate()?;
    let start = Instant::now();
    let mut active_timers: BTreeMap<RuntimeTimerKey, Instant> = BTreeMap::new();
    let mut lifecycle_watcher = handle.lifecycle_state_watcher();
    let mut side_effect_watcher = handle.side_effect_delivery_watcher();
    let mut report = AsyncRuntimeTimerServiceReport {
        polls: 0,
        drained: 0,
        scheduled: 0,
        cancelled: 0,
        fired: 0,
        submitted_events: 0,
        applied_events: 0,
        terminal_state: *lifecycle_watcher.borrow(),
    };

    while report.polls < config.max_polls {
        let state = *lifecycle_watcher.borrow_and_update();
        report.terminal_state = state;
        if should_stop(report.polls, state) {
            return Ok(report);
        }

        report.polls = report.polls.saturating_add(1);
        let effects = handle.drain_timer_side_effects(config.drain_limit).await?;
        let had_effects = !effects.is_empty();
        if had_effects {
            report.drained = report
                .drained
                .saturating_add(u64::try_from(effects.len()).unwrap_or(u64::MAX));
            apply_timer_side_effects(&mut active_timers, effects, &mut report);
        }

        let fired = drain_due_timers(&mut active_timers, Instant::now());
        if !fired.is_empty() {
            let mut batch = RuntimeEventBatch::new();
            for key in fired {
                batch.push(RuntimeEvent::Timer(TimerEvent {
                    key,
                    now_ms: runtime_timer_now_ms(start, base_now_ms),
                }));
            }
            let ingress = super::pane_io::submit_pane_runtime_events_bounded(handle, batch).await?;
            report.fired = report
                .fired
                .saturating_add(u64::try_from(ingress.accepted).unwrap_or(u64::MAX));
            report.submitted_events = report.submitted_events.saturating_add(ingress.accepted);
            report.applied_events = report.applied_events.saturating_add(ingress.applied);
            continue;
        }

        if !had_effects {
            if report.polls >= config.max_polls {
                return Ok(report);
            }
            if should_stop(report.polls, state) {
                return Ok(report);
            }
            if let Some(delay) = next_timer_delay(&active_timers, Instant::now()) {
                tokio::select! {
                    result = side_effect_watcher.changed() => {
                        let _ = result;
                    }
                    result = lifecycle_watcher.changed() => {
                        let _ = result;
                    }
                    _ = sleep(delay) => {}
                }
            } else {
                wait_for_side_effects_or_bounded_idle(
                    &mut lifecycle_watcher,
                    &mut side_effect_watcher,
                    config,
                )
                .await;
            }
        }
    }

    report.terminal_state = *lifecycle_watcher.borrow();
    Ok(report)
}

/// Builds an auxiliary supervised service for runtime timer side effects.
pub fn build_async_runtime_timer_side_effect_service(
    name: impl Into<String>,
    handle: AsyncRuntimeSessionHandle,
    config: AsyncRuntimeSideEffectServiceConfig,
    base_now_ms: u64,
) -> Result<AsyncRuntimeService> {
    config.validate()?;
    Ok(AsyncRuntimeService::new_auxiliary(name, async move {
        let report = run_async_runtime_timer_side_effect_service(
            &handle,
            config,
            base_now_ms,
            |_, state| is_terminal_runtime_lifecycle_state(state),
        )
        .await?;
        Ok(AsyncRuntimeServiceExit::completed(report.fired))
    }))
}

/// Drains program-hook side effects, executes them outside the actor, and
/// reports completion through typed hook events.
pub async fn run_async_hook_side_effect_service<S>(
    handle: &AsyncRuntimeSessionHandle,
    config: AsyncRuntimeSideEffectServiceConfig,
    should_stop: S,
) -> Result<AsyncHookSideEffectServiceReport>
where
    S: FnMut(u64, RuntimeLifecycleState) -> bool,
{
    run_async_hook_side_effect_service_inner(
        handle,
        config,
        should_stop,
        #[cfg(test)]
        None,
        #[cfg(test)]
        None,
        #[cfg(test)]
        None,
    )
    .await
}

#[cfg(test)]
pub(crate) async fn run_async_hook_worker_with_held_offer_for_tests(
    handle: &AsyncRuntimeSessionHandle,
    held: tokio::sync::oneshot::Sender<()>,
    release: tokio::sync::oneshot::Receiver<()>,
) -> Result<AsyncHookSideEffectServiceReport> {
    run_async_hook_side_effect_service_inner(
        handle,
        AsyncRuntimeSideEffectServiceConfig {
            max_polls: 1000,
            drain_limit: 1,
            idle_interval: Duration::from_millis(1),
        },
        |_, _| false,
        Some((held, release)),
        None,
        None,
    )
    .await
}

/// Holds an authorized retained hook before its last launch check.
#[cfg(test)]
pub(crate) async fn run_async_hook_worker_with_held_grant_for_tests(
    handle: &AsyncRuntimeSessionHandle,
    held: tokio::sync::oneshot::Sender<()>,
    release: tokio::sync::oneshot::Receiver<()>,
) -> Result<AsyncHookSideEffectServiceReport> {
    run_async_hook_side_effect_service_inner(
        handle,
        AsyncRuntimeSideEffectServiceConfig {
            max_polls: 1000,
            drain_limit: 1,
            idle_interval: Duration::from_millis(1),
        },
        |_, _| false,
        None,
        Some((held, release)),
        None,
    )
    .await
}

/// Copies the original worker event to the fixture only after actor ingress.
#[cfg(test)]
pub(super) async fn run_async_hook_worker_with_event_observer_for_tests(
    handle: &AsyncRuntimeSessionHandle,
    config: AsyncRuntimeSideEffectServiceConfig,
    observer: tokio::sync::oneshot::Sender<AsyncHookEvent>,
) -> Result<AsyncHookSideEffectServiceReport> {
    run_async_hook_side_effect_service_inner(
        handle,
        config,
        |_, _| false,
        None,
        None,
        Some((observer, false)),
    )
    .await
}

/// Stop observing after the child has returned, before waiting for the actor.
#[cfg(test)]
pub(super) async fn interrupt_hook_delivery_for_tests(
    handle: &AsyncRuntimeSessionHandle,
    observer: tokio::sync::oneshot::Sender<AsyncHookEvent>,
) -> Result<AsyncHookSideEffectServiceReport> {
    run_async_hook_side_effect_service_inner(
        handle,
        AsyncRuntimeSideEffectServiceConfig::default(),
        |_, _| false,
        None,
        None,
        Some((observer, true)),
    )
    .await
}

async fn run_async_hook_side_effect_service_inner<S>(
    handle: &AsyncRuntimeSessionHandle,
    config: AsyncRuntimeSideEffectServiceConfig,
    mut should_stop: S,
    #[cfg(test)] mut held_offer: Option<(
        tokio::sync::oneshot::Sender<()>,
        tokio::sync::oneshot::Receiver<()>,
    )>,
    #[cfg(test)] mut held_grant: Option<(
        tokio::sync::oneshot::Sender<()>,
        tokio::sync::oneshot::Receiver<()>,
    )>,
    #[cfg(test)] mut event_observer: Option<(tokio::sync::oneshot::Sender<AsyncHookEvent>, bool)>,
) -> Result<AsyncHookSideEffectServiceReport>
where
    S: FnMut(u64, RuntimeLifecycleState) -> bool,
{
    config.validate()?;
    let mut lifecycle_watcher = handle.lifecycle_state_watcher();
    let mut side_effect_watcher = handle.side_effect_delivery_watcher();
    let mut report = AsyncHookSideEffectServiceReport {
        polls: 0,
        drained: 0,
        completed: 0,
        failed: 0,
        submitted_events: 0,
        applied_events: 0,
        terminal_state: *lifecycle_watcher.borrow(),
    };

    #[cfg(test)]
    let single_barrier_offer = held_offer.is_some() || held_grant.is_some();
    while report.polls < config.max_polls {
        let state = *lifecycle_watcher.borrow_and_update();
        report.terminal_state = state;
        if should_stop(report.polls, state) {
            return Ok(report);
        }

        report.polls = report.polls.saturating_add(1);
        let Some(mut offer) = handle.offer_program_hook().await? else {
            if report.polls >= config.max_polls {
                return Ok(report);
            }
            if should_stop(report.polls, state) {
                return Ok(report);
            }
            wait_for_side_effects_or_bounded_idle(
                &mut lifecycle_watcher,
                &mut side_effect_watcher,
                config,
            )
            .await;
            continue;
        };

        #[cfg(test)]
        if let Some((held, release)) = held_offer.take() {
            held.send(()).expect("fixture still observing worker");
            release.await.expect("fixture releases held offer");
        }

        let authority = offer.launch_authority();
        let mut delivery = offer.take_delivery();
        let mut prelaunch = offer.retain_prelaunch_proof();
        let Some((
            receipt,
            RuntimeSideEffect::RunProgramHook {
                plan,
                triggering_event_completed,
                continuation,
            },
        )) = offer.begin()
        else {
            return Err(MezError::invalid_state("invalid program hook offer"));
        };
        report.drained = report.drained.saturating_add(1);
        let cancellation_turn_id = match continuation.as_ref() {
            Some(crate::runtime::ProgramHookContinuation::Shell(owner)) => {
                Some(owner.turn_id.as_str())
            }
            _ => None,
        };
        let retained_prompt = matches!(
            continuation.as_ref(),
            Some(crate::runtime::ProgramHookContinuation::RetainedPrompt { .. })
        );
        let (permit, authorization_error) = if retained_prompt {
            match handle.authorize_retained_prompt_hook(receipt.clone()).await {
                Ok(permit) => (permit, None),
                Err(error) => (None, Some(error)),
            }
        } else {
            (None, None)
        };
        #[cfg(test)]
        if let Some((held, release)) = held_grant.take() {
            assert!(permit.is_some(), "fixture requires a granted retained hook");
            held.send(()).expect("fixture still observing grant");
            release.await.expect("fixture releases held grant");
        }
        let mut prompt_refused = false;
        let event = if retained_prompt && permit.is_none() {
            if authority.load(std::sync::atomic::Ordering::SeqCst) {
                AsyncHookEvent::RetainedPromptHookNotIssued { receipt }
            } else {
                report.failed = report.failed.saturating_add(1);
                AsyncHookEvent::ProgramLaunchRefused { receipt }
            }
        } else {
            match execute_program_hook_on_async_worker(handle, &plan, cancellation_turn_id, || {
                use std::sync::atomic::Ordering::SeqCst;
                if !authority.load(SeqCst) {
                    return false;
                }
                if let Some(permit) = &permit {
                    prompt_refused = !permit.swap(false, SeqCst);
                }
                if prompt_refused || !authority.load(SeqCst) {
                    return false;
                }
                prelaunch.commit_issuance();
                delivery.issued(receipt.clone());
                true
            })
            .await
            {
                Ok(ProgramHookLaunchOutcome::Executed(Some(result))) => {
                    report.completed = report.completed.saturating_add(1);
                    AsyncHookEvent::ProgramCompleted {
                        receipt,
                        plan,
                        result: Box::new(result),
                        triggering_event_completed,
                        continuation,
                    }
                }
                Ok(ProgramHookLaunchOutcome::Executed(None)) => {
                    AsyncHookEvent::ProgramCancelled { receipt }
                }
                Ok(ProgramHookLaunchOutcome::Refused)
                    if prompt_refused && authority.load(std::sync::atomic::Ordering::SeqCst) =>
                {
                    AsyncHookEvent::RetainedPromptHookNotIssued { receipt }
                }
                Ok(ProgramHookLaunchOutcome::Refused) => {
                    report.failed = report.failed.saturating_add(1);
                    AsyncHookEvent::ProgramLaunchRefused { receipt }
                }
                Err(error) => {
                    report.failed = report.failed.saturating_add(1);
                    AsyncHookEvent::ProgramRetirementUnproven {
                        receipt,
                        error: error.to_string(),
                    }
                }
            }
        };
        #[cfg(test)]
        let observed_event = event.clone();
        let result = delivery
            .publish(event)
            .map_err(|error| authorization_error.clone().unwrap_or(error))?;
        #[cfg(test)]
        let observation = match event_observer.take() {
            Some((observer, true)) => {
                observer.send(observed_event).unwrap();
                return Ok(report);
            }
            Some((observer, false)) => Some((observer, observed_event)),
            None => None,
        };
        let ingress = result.await;
        // Retire this known unissued claim if the actor is reachable, but
        // never convert a shared authorization error into local success.
        if let Some(error) = authorization_error {
            return Err(error);
        }
        let ingress = ingress.map_err(|_| {
            MezError::invalid_state("hook actor lost before result acknowledgement")
        })??;
        #[cfg(test)]
        if let Some((observer, event)) = observation {
            observer
                .send(event)
                .expect("fixture still observing hook ingress");
        }
        report.submitted_events = report.submitted_events.saturating_add(ingress.accepted);
        report.applied_events = report.applied_events.saturating_add(ingress.applied);
        // A barrier fixture may wait for the overlay worker to publish its
        // offer, but must not consume a second hook after that one settles.
        #[cfg(test)]
        if single_barrier_offer {
            break;
        }
    }

    report.terminal_state = *lifecycle_watcher.borrow();
    Ok(report)
}

/// Builds an auxiliary supervised service for program-hook side effects.
pub fn build_async_hook_side_effect_service(
    name: impl Into<String>,
    handle: AsyncRuntimeSessionHandle,
    config: AsyncRuntimeSideEffectServiceConfig,
) -> Result<AsyncRuntimeService> {
    config.validate()?;
    Ok(AsyncRuntimeService::new_auxiliary(name, async move {
        let report = run_async_hook_side_effect_service(&handle, config, |_, state| {
            is_terminal_runtime_lifecycle_state(state)
        })
        .await?;
        Ok(AsyncRuntimeServiceExit::completed(
            report.completed.saturating_add(report.failed),
        ))
    }))
}

/// Drains bounded host-clipboard reads and reports typed completions.
pub async fn run_async_host_clipboard_side_effect_service<S>(
    handle: &AsyncRuntimeSessionHandle,
    config: AsyncRuntimeSideEffectServiceConfig,
    mut should_stop: S,
) -> Result<AsyncHostClipboardSideEffectServiceReport>
where
    S: FnMut(u64, RuntimeLifecycleState) -> bool,
{
    config.validate()?;
    let mut lifecycle_watcher = handle.lifecycle_state_watcher();
    let mut side_effect_watcher = handle.side_effect_delivery_watcher();
    let mut report = AsyncHostClipboardSideEffectServiceReport {
        polls: 0,
        drained: 0,
        submitted_events: 0,
        applied_events: 0,
        terminal_state: *lifecycle_watcher.borrow(),
    };

    while report.polls < config.max_polls {
        let state = *lifecycle_watcher.borrow_and_update();
        report.terminal_state = state;
        if should_stop(report.polls, state) {
            return Ok(report);
        }

        report.polls = report.polls.saturating_add(1);
        let effects = handle
            .drain_host_clipboard_side_effects(config.drain_limit)
            .await?;
        if effects.is_empty() {
            if report.polls >= config.max_polls || should_stop(report.polls, state) {
                return Ok(report);
            }
            wait_for_side_effects_or_bounded_idle(
                &mut lifecycle_watcher,
                &mut side_effect_watcher,
                config,
            )
            .await;
            continue;
        }

        report.drained = report
            .drained
            .saturating_add(u64::try_from(effects.len()).unwrap_or(u64::MAX));
        let mut batch = RuntimeEventBatch::new();
        for effect in effects {
            let RuntimeSideEffect::ReadHostClipboard { generation, plan } = effect else {
                continue;
            };
            let content = read_host_clipboard_plan_async(plan).await;
            batch.push(RuntimeEvent::HostClipboard(
                crate::runtime::HostClipboardEvent::ReadCompleted {
                    generation,
                    content,
                },
            ));
        }
        if !batch.events.is_empty() {
            let ingress = super::pane_io::submit_pane_runtime_events_bounded(handle, batch).await?;
            report.submitted_events = report.submitted_events.saturating_add(ingress.accepted);
            report.applied_events = report.applied_events.saturating_add(ingress.applied);
        }
    }

    report.terminal_state = *lifecycle_watcher.borrow();
    Ok(report)
}

/// Builds the supervised bounded host-clipboard worker service.
pub fn build_async_host_clipboard_side_effect_service(
    name: impl Into<String>,
    handle: AsyncRuntimeSessionHandle,
    config: AsyncRuntimeSideEffectServiceConfig,
) -> Result<AsyncRuntimeService> {
    config.validate()?;
    Ok(AsyncRuntimeService::new_auxiliary(name, async move {
        let report = run_async_host_clipboard_side_effect_service(&handle, config, |_, state| {
            is_terminal_runtime_lifecycle_state(state)
        })
        .await?;
        Ok(AsyncRuntimeServiceExit::completed(report.drained))
    }))
}

/// Drains status-pill refresh plans, executes each drained batch concurrently,
/// and reports typed completions to the serialized actor.
async fn submit_status_pill_worker_event(
    handle: &AsyncRuntimeSessionHandle,
    report: &mut AsyncStatusPillSideEffectServiceReport,
    event: RuntimeEvent,
) -> Result<()> {
    let mut batch = RuntimeEventBatch::new();
    batch.push(event);
    let ingress = super::pane_io::submit_pane_runtime_events_bounded(handle, batch).await?;
    report.submitted_events = report.submitted_events.saturating_add(ingress.accepted);
    report.applied_events = report.applied_events.saturating_add(ingress.applied);
    Ok(())
}

/// Cancels all pane work owned by a drained batch on every exit path.
/// Blocking tasks observe these fences even if their async wrappers are aborted.
struct PaneStatusBatchCancellation(Vec<crate::runtime::RuntimePaneStatusProviderCancellation>);

impl Drop for PaneStatusBatchCancellation {
    /// Signals queued and dispatched plans without waiting on actor availability.
    fn drop(&mut self) {
        for cancellation in &self.0 {
            cancellation.cancel();
        }
    }
}

/// Starts pane work only while the continuous concurrency bound has capacity.
fn spawn_bounded_pane_status_provider_tasks<P>(
    tasks: &mut JoinSet<Result<Option<RuntimeEvent>>>,
    failures: &mut StatusTaskFailures,
    queue: &mut VecDeque<Box<crate::runtime::RuntimePaneStatusProviderRefreshPlan>>,
    lifecycle: &watch::Receiver<RuntimeLifecycleState>,
    permits: &std::sync::Arc<tokio::sync::Semaphore>,
    execute: &P,
) where
    P: Fn(
            crate::runtime::RuntimePaneStatusProviderRefreshPlan,
        ) -> Option<crate::runtime::RuntimePaneStatusProviderEvent>
        + Clone
        + Send
        + 'static,
{
    if is_terminal_runtime_lifecycle_state(*lifecycle.borrow()) {
        for plan in queue.drain(..) {
            plan.cancellation.cancel();
        }
        return;
    }
    while tasks.len() < MAX_CONCURRENT_PANE_STATUS_PROVIDERS {
        let Some(plan) = queue.pop_front() else {
            break;
        };
        let cancellation = plan.cancellation.clone();
        let failure = RuntimeEvent::PaneStatusProvider(plan.failed_event());
        let blocking_failure = failure.clone();
        let mut lifecycle = lifecycle.clone();
        let permits = permits.clone();
        let task_cancellation = PaneStatusBatchCancellation(vec![cancellation.clone()]);
        let execute = execute.clone();
        let task = tasks.spawn(async move {
            let _task_cancellation = task_cancellation;
            if is_terminal_runtime_lifecycle_state(*lifecycle.borrow()) {
                cancellation.cancel();
                return Ok(None);
            }
            // Private capacity is never closed; a violated invariant is fatal.
            let permit = tokio::select! {
                permit = permits.acquire_owned() => permit.map_err(|_| {
                    MezError::invalid_state("pane status worker capacity ownership is unavailable")
                })?,
                () = async {
                    let mut lifecycle = lifecycle.clone();
                    loop {
                        if is_terminal_runtime_lifecycle_state(*lifecycle.borrow())
                            || lifecycle.changed().await.is_err()
                        {
                            return;
                        }
                    }
                } => return Ok(None),
            };
            if is_terminal_runtime_lifecycle_state(*lifecycle.borrow()) {
                return Ok(None);
            }
            let worker = tokio::task::spawn_blocking(move || {
                let _permit = permit;
                execute(*plan).map(RuntimeEvent::PaneStatusProvider)
            });
            tokio::pin!(worker);
            loop {
                tokio::select! {
                    completion = &mut worker => {
                        return Ok(match completion {
                            Ok(event) => event,
                            Err(_) => {
                                eprintln!("mez host: pane status child failed; refresh unavailable");
                                Some(blocking_failure)
                            }
                        });
                    }
                    changed = lifecycle.changed() => {
                        if changed.is_err()
                            || is_terminal_runtime_lifecycle_state(*lifecycle.borrow())
                        {
                            cancellation.cancel();
                            if (&mut worker).await.is_err() {
                                eprintln!("mez host: cancelled pane status child failed");
                            }
                            return Ok(None);
                        }
                    }
                }
            }
        });
        failures.insert(task.id(), failure);
    }
}

/// Task-owned failure identities remain outside child futures, including panic
/// and unexpected cancellation paths. Entries are bounded by the batch size.
type StatusTaskFailures = std::collections::HashMap<tokio::task::Id, RuntimeEvent>;

#[cfg(test)]
#[path = "tests/services/status_child_ownership.rs"]
mod status_child_ownership_tests;

/// Settles one exact task once. Missing identity indicates ownership corruption,
/// not an optional worker error, and must remain fatal to this service.
fn settle_status_task(
    completion: std::result::Result<
        (tokio::task::Id, Option<RuntimeEvent>),
        tokio::task::JoinError,
    >,
    failures: &mut StatusTaskFailures,
) -> Result<Option<RuntimeEvent>> {
    let id = match &completion {
        Ok((id, _)) => *id,
        Err(error) => error.id(),
    };
    let failure = failures.remove(&id).ok_or_else(|| {
        MezError::invalid_state("status child completion has no retained refresh identity")
    })?;
    match completion {
        Ok((_, event)) => Ok(event),
        Err(_) => {
            eprintln!("mez host: status child failed; exact refresh unavailable");
            Ok(Some(failure))
        }
    }
}

/// Runs optional status children outside actor ownership. Child join failures
/// settle exact refreshes; actor drain/ingress errors remain service failures.
pub async fn run_async_status_pill_side_effect_service<S>(
    handle: &AsyncRuntimeSessionHandle,
    config: AsyncRuntimeSideEffectServiceConfig,
    should_stop: S,
) -> Result<AsyncStatusPillSideEffectServiceReport>
where
    S: FnMut(u64, RuntimeLifecycleState) -> bool,
{
    run_status_pill_service_with_executors(
        handle,
        config,
        should_stop,
        execute_window_status_plan,
        execute_pane_status_provider_launch,
    )
    .await
}

/// Executes a window command with the actor's terminal lifecycle fence.
async fn execute_window_status_plan(
    plan: crate::runtime::RuntimeStatusPillRefreshPlan,
    mut cancellation: watch::Receiver<RuntimeLifecycleState>,
) -> Option<crate::runtime::RuntimeStatusPillEvent> {
    execute_runtime_status_pill_refresh_plan_with_cancellation(plan, async move {
        loop {
            let state = *cancellation.borrow();
            if is_terminal_runtime_lifecycle_state(state) || cancellation.changed().await.is_err() {
                return;
            }
        }
    })
    .await
}

/// Keeps executor injection service-local; actor ingress remains non-optional.
pub(super) async fn run_status_pill_service_with_executors<S, W, F, P>(
    handle: &AsyncRuntimeSessionHandle,
    config: AsyncRuntimeSideEffectServiceConfig,
    mut should_stop: S,
    execute_window: W,
    execute_pane: P,
) -> Result<AsyncStatusPillSideEffectServiceReport>
where
    S: FnMut(u64, RuntimeLifecycleState) -> bool,
    W: Fn(
            crate::runtime::RuntimeStatusPillRefreshPlan,
            watch::Receiver<RuntimeLifecycleState>,
        ) -> F
        + Clone
        + Send
        + 'static,
    F: std::future::Future<Output = Option<crate::runtime::RuntimeStatusPillEvent>>
        + Send
        + 'static,
    P: Fn(
            crate::runtime::RuntimePaneStatusProviderRefreshPlan,
        ) -> Option<crate::runtime::RuntimePaneStatusProviderEvent>
        + Clone
        + Send
        + 'static,
{
    config.validate()?;
    let mut lifecycle_watcher = handle.lifecycle_state_watcher();
    let mut side_effect_watcher = handle.side_effect_delivery_watcher();
    let mut report = AsyncStatusPillSideEffectServiceReport {
        polls: 0,
        drained: 0,
        submitted_events: 0,
        applied_events: 0,
        terminal_state: *lifecycle_watcher.borrow(),
    };
    // Detached blocking children retain permits until actual exit, across batches.
    let pane_permits = std::sync::Arc::new(tokio::sync::Semaphore::new(
        MAX_CONCURRENT_PANE_STATUS_PROVIDERS,
    ));

    while report.polls < config.max_polls {
        let state = *lifecycle_watcher.borrow_and_update();
        report.terminal_state = state;
        if should_stop(report.polls, state) {
            return Ok(report);
        }

        report.polls = report.polls.saturating_add(1);
        let effects = handle
            .drain_status_pill_side_effects(config.drain_limit)
            .await?;
        if effects.is_empty() {
            if report.polls >= config.max_polls || should_stop(report.polls, state) {
                return Ok(report);
            }
            wait_for_side_effects_or_bounded_idle(
                &mut lifecycle_watcher,
                &mut side_effect_watcher,
                config,
            )
            .await;
            continue;
        }

        report.drained = report
            .drained
            .saturating_add(u64::try_from(effects.len()).unwrap_or(u64::MAX));
        let mut window_tasks = JoinSet::new();
        let mut pane_tasks = JoinSet::new();
        let mut window_failures = StatusTaskFailures::new();
        let mut pane_failures = StatusTaskFailures::new();
        let mut pane_plans = VecDeque::new();
        let _batch_cancellation = PaneStatusBatchCancellation(
            effects
                .iter()
                .filter_map(|effect| match effect {
                    RuntimeSideEffect::RefreshPaneStatusProvider { plan } => {
                        Some(plan.cancellation.clone())
                    }
                    _ => None,
                })
                .collect(),
        );
        for effect in effects {
            match effect {
                RuntimeSideEffect::RefreshStatusPill { plan } => {
                    let cancellation = handle.lifecycle_state_watcher();
                    let failure = RuntimeEvent::StatusPill(plan.failed_event());
                    let execute = execute_window.clone();
                    let task = window_tasks.spawn(async move {
                        execute(plan, cancellation)
                            .await
                            .map(RuntimeEvent::StatusPill)
                    });
                    window_failures.insert(task.id(), failure);
                }
                RuntimeSideEffect::RefreshPaneStatusProvider { plan } => {
                    pane_plans.push_back(plan);
                }
                _ => {}
            }
        }
        spawn_bounded_pane_status_provider_tasks(
            &mut pane_tasks,
            &mut pane_failures,
            &mut pane_plans,
            &lifecycle_watcher,
            &pane_permits,
            &execute_pane,
        );
        while !window_tasks.is_empty() || !pane_tasks.is_empty() || !pane_plans.is_empty() {
            tokio::select! {
                completion = window_tasks.join_next_with_id(), if !window_tasks.is_empty() => {
                    let Some(completion) = completion else {
                        return Err(MezError::invalid_state(
                            "non-empty window status task set yielded no completion",
                        ));
                    };
                    let event = settle_status_task(completion, &mut window_failures)?;
                    if let Some(event) = event {
                        submit_status_pill_worker_event(handle, &mut report, event).await?;
                    }
                }
                completion = pane_tasks.join_next_with_id(), if !pane_tasks.is_empty() => {
                    let Some(completion) = completion else {
                        return Err(MezError::invalid_state(
                            "non-empty pane status task set yielded no completion",
                        ));
                    };
                    let completion = match completion {
                        Ok((id, event)) => Ok((id, event?)),
                        Err(error) => Err(error),
                    };
                    let event = settle_status_task(completion, &mut pane_failures)?;
                    if let Some(event) = event {
                        submit_status_pill_worker_event(handle, &mut report, event).await?;
                    }
                    spawn_bounded_pane_status_provider_tasks(
                        &mut pane_tasks,
                        &mut pane_failures,
                        &mut pane_plans,
                        &lifecycle_watcher,
                        &pane_permits,
                        &execute_pane,
                    );
                }
            }
        }
    }

    report.terminal_state = *lifecycle_watcher.borrow();
    Ok(report)
}

/// Builds the supervised command-backed status-pill refresh service.
pub fn build_async_status_pill_side_effect_service(
    name: impl Into<String>,
    handle: AsyncRuntimeSessionHandle,
    config: AsyncRuntimeSideEffectServiceConfig,
) -> Result<AsyncRuntimeService> {
    config.validate()?;
    Ok(AsyncRuntimeService::new_auxiliary(name, async move {
        let report = run_async_status_pill_side_effect_service(&handle, config, |_, state| {
            is_terminal_runtime_lifecycle_state(state)
        })
        .await?;
        Ok(AsyncRuntimeServiceExit::completed(report.drained))
    }))
}

/// Drains persistence side effects, performs bounded Tokio file writes, and
/// reports completion or failure back through typed actor events.
#[cfg(test)]
pub async fn run_async_persistence_side_effect_service<S>(
    handle: &AsyncRuntimeSessionHandle,
    config: AsyncRuntimeSideEffectServiceConfig,
    should_stop: S,
) -> Result<AsyncPersistenceSideEffectServiceReport>
where
    S: FnMut(u64, RuntimeLifecycleState) -> bool,
{
    run_async_persistence_side_effect_service_with_retirement(
        handle,
        config,
        should_stop,
        || true,
        None,
    )
    .await
}

/// Separates stop/admission from an empty-queue retirement barrier. Observed
/// stop suppresses new optional cache jobs immediately; registered publishers
/// may still enqueue essential records until their actual retirement finishes.
/// Configuration and I/O/actor errors retain the public runner's semantics.
pub(super) async fn run_async_persistence_side_effect_service_with_retirement<S, F>(
    handle: &AsyncRuntimeSessionHandle,
    config: AsyncRuntimeSideEffectServiceConfig,
    should_stop: S,
    can_finish: F,
    provider_phase: Option<&super::persistence_retirement::ProviderPhaseCustody>,
) -> Result<AsyncPersistenceSideEffectServiceReport>
where
    S: FnMut(u64, RuntimeLifecycleState) -> bool,
    F: FnMut() -> bool,
{
    run_ordered_persistence_worker(
        handle,
        config,
        should_stop,
        can_finish,
        provider_phase,
        #[cfg(test)]
        None,
        #[cfg(test)]
        None,
    )
    .await
}

#[cfg(test)]
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum WithheldPersistenceAck {
    Presentation,
    Transcript,
    Restore,
}

/// Hands the first success of the chosen family to the fixture instead of the actor.
#[cfg(test)]
pub(crate) async fn run_persistence_with_withheld_ack_for_tests<S>(
    handle: &AsyncRuntimeSessionHandle,
    config: AsyncRuntimeSideEffectServiceConfig,
    family: WithheldPersistenceAck,
    ack: tokio::sync::oneshot::Sender<PersistenceEvent>,
    should_stop: S,
) -> Result<AsyncPersistenceSideEffectServiceReport>
where
    S: FnMut(u64, RuntimeLifecycleState) -> bool,
{
    run_ordered_persistence_worker(
        handle,
        config,
        should_stop,
        || true,
        None,
        Some((family, ack)),
        None,
    )
    .await
}

/// Stops once after an empty lateral offer, immediately before the fallback.
#[cfg(test)]
pub(in crate::host::async_runtime) async fn run_persistence_with_fallback_gate_for_tests<S>(
    handle: &AsyncRuntimeSessionHandle,
    config: AsyncRuntimeSideEffectServiceConfig,
    gate: PersistenceFallbackGate,
    should_stop: S,
) -> Result<AsyncPersistenceSideEffectServiceReport>
where
    S: FnMut(u64, RuntimeLifecycleState) -> bool,
{
    run_ordered_persistence_worker(handle, config, should_stop, || true, None, None, Some(gate))
        .await
}

#[cfg(test)]
pub(in crate::host::async_runtime) type PersistenceFallbackGate = (
    tokio::sync::oneshot::Sender<()>,
    tokio::sync::oneshot::Receiver<()>,
);

async fn run_ordered_persistence_worker<S, F>(
    handle: &AsyncRuntimeSessionHandle,
    config: AsyncRuntimeSideEffectServiceConfig,
    mut should_stop: S,
    mut can_finish: F,
    provider_phase: Option<&super::persistence_retirement::ProviderPhaseCustody>,
    #[cfg(test)] mut withheld_ack: Option<(
        WithheldPersistenceAck,
        tokio::sync::oneshot::Sender<PersistenceEvent>,
    )>,
    #[cfg(test)] mut fallback_gate: Option<PersistenceFallbackGate>,
) -> Result<AsyncPersistenceSideEffectServiceReport>
where
    S: FnMut(u64, RuntimeLifecycleState) -> bool,
    F: FnMut() -> bool,
{
    config.validate()?;
    let mut lifecycle_watcher = handle.lifecycle_state_watcher();
    let mut side_effect_watcher = handle.side_effect_delivery_watcher();
    let mut report = AsyncPersistenceSideEffectServiceReport {
        polls: 0,
        drained: 0,
        audit_batches: 0,
        audit_retention_runs: 0,
        completed: 0,
        failed: 0,
        bytes_written: 0,
        submitted_events: 0,
        applied_events: 0,
        terminal_state: *lifecycle_watcher.borrow(),
    };
    let mut audit_retention_schedule = BTreeMap::<PathBuf, AuditRetentionSchedule>::new();

    // Only the sole replacement worker requests replay. The actor restores
    // claimed transcript writes ahead of later queued persistence work; each
    // append reconciles its durable prefix off-actor before writing a suffix.
    // Retried receipts stay held, but do not delay starting the real writer.
    handle.start_transcript_writer().await?;

    let mut appends = FuturesUnordered::new();
    let mut append_ingress_error = None;
    let mut append_backoff_until = None;
    let mut recovery_poll = std::time::Instant::now();
    while (append_ingress_error.is_none() && report.polls < config.max_polls) || !appends.is_empty()
    {
        let state = *lifecycle_watcher.borrow_and_update();
        report.terminal_state = state;
        let stopping = should_stop(report.polls, state);
        let has_budget = append_ingress_error.is_none() && report.polls < config.max_polls;
        if has_budget && !stopping && std::time::Instant::now() >= recovery_poll {
            recovery_poll = std::time::Instant::now() + std::time::Duration::from_millis(50);
            if let Some(crate::runtime::PresentationIndexRecoveryClaim::Ready(work)) =
                handle.poll_recorded_presentation_recovery().await?
            {
                // The ticket follows the blocking operation through actor adoption.
                // A replacement service cannot issue another concurrent recovery.
                let owner = handle.clone();
                drop(tokio::spawn(async move {
                    if let Ok(Some(result)) =
                        tokio::task::spawn_blocking(move || work.execute()).await
                    {
                        let _ = owner.adopt_resize_presentation_index_recovery(result).await;
                    }
                }));
            }
        }
        let separate_bookkeeping =
            provider_phase.is_some_and(|phase| phase.has_bookkeeping_reader());
        // Sample before either offer: a reader can publish follow-up work
        // and retire while an actor request is in flight.
        let final_drain = stopping && !separate_bookkeeping && can_finish();
        let backoff = append_backoff_until.filter(|until| *until > tokio::time::Instant::now());
        let append_limit = config
            .drain_limit
            .min(super::actor::receipt_frontier::MAX_OWNERS);
        let mut offered_append = false;

        // With no outstanding appends, the ordered request below both probes
        // for parallel work and observes final drain in the same actor turn.
        // A separate empty probe can finish a bounded scan only to have the
        // ordered request restart it, hiding exhaustion on every shutdown poll.
        if has_budget
            && backoff.is_none()
            && appends.len() < append_limit
            && (!final_drain || !appends.is_empty())
        {
            match handle.drain_parallel_append(final_drain).await {
                Ok(Some((effect, attempt))) => {
                    offered_append = true;
                    report.polls = report.polls.saturating_add(1);
                    report.drained = report.drained.saturating_add(1);
                    appends.push(execute_parallel_append(effect, attempt));
                }
                Ok(None) => {}
                Err(error) => {
                    append_ingress_error = Some(error);
                }
            }
        }

        if !appends.is_empty() {
            // Never drain the serial lane across an unsettled append. Only
            // actor-issued independent work may enter while these are live.
            let completion = tokio::select! {
                biased;
                completion = appends.next() => completion,
                // Poll the newly launched write first. A successful offer
                // can have ready siblings already queued with no new wake.
                // An empty offer below returns to ordinary bounded waiting.
                _ = std::future::ready(()), if offered_append
                    && appends.len() < append_limit && report.polls < config.max_polls => None,
                _ = async {
                    if let Some(until) = backoff {
                        tokio::time::sleep_until(until).await;
                    }
                }, if has_budget && backoff.is_some() => None,
                _ = wait_for_side_effects_or_bounded_idle(
                    &mut lifecycle_watcher, &mut side_effect_watcher, config,
                ), if has_budget && backoff.is_none() && append_ingress_error.is_none() => None,
            };
            if let Some((event, started)) = completion {
                handle.record_latency_phase(
                    crate::host::async_runtime::AsyncRuntimeLatencyPhase::PersistenceOperation,
                    u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
                );
                let mut batch = RuntimeEventBatch::new();
                if let Some(event) = account_ordinary_append(
                    event,
                    &mut report,
                    #[cfg(test)]
                    provider_phase,
                    #[cfg(test)]
                    &mut withheld_ack,
                )
                .await
                {
                    batch.push(RuntimeEvent::Persistence(event));
                    let failed = persistence_batch_has_transcript_failure(&batch);
                    match super::pane_io::submit_pane_runtime_events_bounded(handle, batch).await {
                        Ok(ingress) => {
                            report.submitted_events =
                                report.submitted_events.saturating_add(ingress.accepted);
                            report.applied_events =
                                report.applied_events.saturating_add(ingress.applied);
                            if failed && append_ingress_error.is_none() {
                                // Pace new dispatch, not delivery of sibling
                                // results already owed to the actor.
                                append_backoff_until =
                                    Some(tokio::time::Instant::now() + config.idle_interval);
                            }
                        }
                        Err(error) => {
                            // The first error stops new work, not the original
                            // joins or the other already-issued completions.
                            append_ingress_error.get_or_insert(error);
                        }
                    }
                }
            }
            continue;
        }

        if append_ingress_error.is_some() {
            break;
        }

        if let Some(until) = backoff {
            tokio::time::sleep_until(until).await;
            continue;
        }

        if let Some(work) = handle.poll_objective_mirror(!stopping).await? {
            // Deliberately do not await optional cache I/O in the essential
            // persistence loop. The actor-issued guard owns the ONE physical
            // slot until the blocking closure finishes or actually drops, and
            // retains its receipt for this or a replacement service to collect.
            // Dropping this JoinHandle does not release logical/physical capacity.
            drop(tokio::task::spawn_blocking(move || work.execute()));
        }

        #[cfg(test)]
        if let Some((entered, resume)) = fallback_gate.take() {
            entered.send(()).expect("fixture still observing fallback");
            resume.await.expect("fixture releases fallback");
        }

        let audit_batch = handle.observe_ordered_audit_batch();
        let (mut effects, drained) = handle
            .drain_ordered_persistence_attempts_observed(
                config.drain_limit,
                separate_bookkeeping,
                final_drain,
                audit_batch.witness(),
            )
            .await?;
        if let [(_, Some(attempt))] = effects.as_slice()
            && attempt.parallel
        {
            let (effect, attempt) = effects.pop().expect("one concurrent append offer");
            report.polls = report.polls.saturating_add(1);
            report.drained = report.drained.saturating_add(1);
            appends.push(execute_parallel_append(effect, attempt));
            continue;
        }
        if effects.is_empty() {
            audit_batch.finish();
            if drained {
                return Ok(report);
            }
            report.polls = report.polls.saturating_add(1);
            if report.polls >= config.max_polls {
                return Ok(report);
            }
            wait_for_side_effects_or_bounded_idle(
                &mut lifecycle_watcher,
                &mut side_effect_watcher,
                config,
            )
            .await;
            continue;
        }

        report.polls = report.polls.saturating_add(1);

        report.drained = report
            .drained
            .saturating_add(u64::try_from(effects.len()).unwrap_or(u64::MAX));
        let mut batch = RuntimeEventBatch::new();
        let mut transcript_failed = false;
        let mut effects = effects.into_iter().peekable();
        let persistence_batch_started = std::time::Instant::now();
        while let Some((effect, attempt)) = effects.next() {
            let claim_id = attempt.as_ref().map(|attempt| attempt.claim_id);
            let persistence_operation_started = std::time::Instant::now();
            // Retention marks entry in its blocking closure, which also owns
            // its retained result. Other history families conservatively mark
            // issuance before handing the original descriptor to the worker.
            if !matches!(
                &effect,
                RuntimeSideEffect::PersistSavedSessionRetention { .. }
            ) && let Some(attempt) = &attempt
            {
                attempt.begin_history_write();
            }
            match effect {
                RuntimeSideEffect::PersistConfig { receipt } if receipt.claim() => {
                    let byte_count = receipt.bytes().len();
                    let writer = receipt.clone();
                    let result = tokio::task::spawn_blocking(move || writer.publish())
                        .await
                        .unwrap_or_else(|_| {
                            Err(MezError::invalid_state(
                                "configuration writer did not return",
                            ))
                        });
                    receipt.settle(&result);
                    let target = if receipt.is_project_rule() {
                        PersistenceTarget::ProjectConfig
                    } else {
                        PersistenceTarget::Config
                    };
                    match result {
                        Ok(()) => {
                            report.completed = report.completed.saturating_add(1);
                            report.bytes_written = report.bytes_written.saturating_add(byte_count);
                            batch.push(RuntimeEvent::Persistence(PersistenceEvent::Completed {
                                target,
                                path: receipt.path().to_path_buf(),
                                bytes: byte_count,
                            }));
                        }
                        Err(error) => {
                            report.failed = report.failed.saturating_add(1);
                            batch.push(RuntimeEvent::Persistence(PersistenceEvent::Failed {
                                target,
                                path: receipt.path().to_path_buf(),
                                error: error.message().to_string(),
                            }));
                        }
                    }
                    if receipt.is_project_rule() {
                        batch.push(RuntimeEvent::Persistence(
                            PersistenceEvent::ProjectRuleWriteObserved { receipt },
                        ));
                    }
                }
                RuntimeSideEffect::PersistConfig { .. } => {}
                RuntimeSideEffect::MaintainRevokedHomes { work } => {
                    match tokio::task::spawn_blocking(move || work.execute()).await {
                        Ok(Ok(())) => report.completed = report.completed.saturating_add(1),
                        Ok(Err(_)) | Err(_) => report.failed = report.failed.saturating_add(1),
                    }
                }
                RuntimeSideEffect::Persist {
                    target,
                    path,
                    bytes,
                    mode,
                } => {
                    let byte_count = bytes.len();
                    match persist_side_effect_bytes(target, path.as_path(), &bytes, mode).await {
                        Ok(()) => {
                            report.completed = report.completed.saturating_add(1);
                            report.bytes_written = report.bytes_written.saturating_add(byte_count);
                            batch.push(RuntimeEvent::Persistence(PersistenceEvent::Completed {
                                target,
                                path,
                                bytes: byte_count,
                            }));
                        }
                        Err(error) => {
                            report.failed = report.failed.saturating_add(1);
                            batch.push(RuntimeEvent::Persistence(PersistenceEvent::Failed {
                                target,
                                path,
                                error: error.message().to_string(),
                            }));
                        }
                    }
                }
                RuntimeSideEffect::PersistTrackedAuditLog { work } => {
                    let receipt = work.receipt()?;
                    let byte_count = work.byte_count();
                    let previously_joined = receipt.worker_joined();
                    match work.execute_owned().await {
                        Ok((crate::security::audit::AuditAppendStatus::Accepted, performed)) => {
                            if performed {
                                report.completed = report.completed.saturating_add(1);
                                report.audit_batches = report.audit_batches.saturating_add(1);
                                if work.has_retention_policy() {
                                    report.audit_retention_runs =
                                        report.audit_retention_runs.saturating_add(1);
                                }
                                report.bytes_written =
                                    report.bytes_written.saturating_add(byte_count);
                            }
                        }
                        Ok((
                            crate::security::audit::AuditAppendStatus::ReturnedFailure(_)
                            | crate::security::audit::AuditAppendStatus::Failed(_),
                            performed,
                        )) => {
                            if performed {
                                report.failed = report.failed.saturating_add(1);
                            }
                        }
                        Ok(_) => {}
                        Err(_) => {
                            if !previously_joined {
                                report.failed = report.failed.saturating_add(1);
                            }
                        }
                    }
                    batch.push(RuntimeEvent::Persistence(
                        PersistenceEvent::AuditAppendObserved { receipt },
                    ));
                }
                RuntimeSideEffect::PersistAuditLog {
                    path,
                    mut bytes,
                    retention,
                } => {
                    let mut byte_counts = vec![bytes.len()];
                    while matches!(
                        effects.peek(),
                        Some((RuntimeSideEffect::PersistAuditLog {
                            path: next_path,
                            retention: next_retention,
                            ..
                        }, _)) if next_path == &path && next_retention == &retention
                    ) {
                        let Some((
                            RuntimeSideEffect::PersistAuditLog {
                                bytes: next_bytes, ..
                            },
                            _,
                        )) = effects.next()
                        else {
                            unreachable!(
                                "peeked audit side effect must remain an audit side effect"
                            );
                        };
                        byte_counts.push(next_bytes.len());
                        bytes.extend_from_slice(&next_bytes);
                    }
                    let effect_count = u64::try_from(byte_counts.len()).unwrap_or(u64::MAX);
                    let byte_count = bytes.len();
                    let enforce_retention = audit_retention_schedule
                        .entry(path.clone())
                        .or_default()
                        .observe(&retention, effect_count, byte_count);
                    match persist_audit_log_side_effect(
                        path.clone(),
                        &bytes,
                        retention,
                        enforce_retention,
                    )
                    .await
                    {
                        Ok(retention_enforced) => {
                            report.audit_batches = report.audit_batches.saturating_add(1);
                            if retention_enforced {
                                report.audit_retention_runs =
                                    report.audit_retention_runs.saturating_add(1);
                                if let Some(schedule) = audit_retention_schedule.get_mut(&path) {
                                    schedule.mark_enforced();
                                }
                            }
                            report.completed = report.completed.saturating_add(effect_count);
                            report.bytes_written = report.bytes_written.saturating_add(byte_count);
                            for bytes in byte_counts {
                                batch.push(RuntimeEvent::Persistence(
                                    PersistenceEvent::Completed {
                                        target: PersistenceTarget::AuditLog,
                                        path: path.clone(),
                                        bytes,
                                    },
                                ));
                            }
                        }
                        Err(error) => {
                            report.failed = report.failed.saturating_add(effect_count);
                            for _ in byte_counts {
                                batch.push(RuntimeEvent::Persistence(PersistenceEvent::Failed {
                                    target: PersistenceTarget::AuditLog,
                                    path: path.clone(),
                                    error: error.message().to_string(),
                                }));
                            }
                        }
                    }
                }
                RuntimeSideEffect::PersistInitialTranscript {
                    store,
                    path,
                    batch: initial_batch,
                } => {
                    let result = if let Some(id) = claim_id.filter(|id| *id != 0) {
                        let batch = initial_batch.clone();
                        let worker_path = path.clone();
                        let reservation = attempt.as_ref().unwrap().physical.clone();
                        tokio::task::spawn_blocking(move || {
                            let _reservation = reservation;
                            if !batch.has_initial_authority() {
                                return Err(MezError::invalid_args(
                                    "initial transcript effect has no projection",
                                ));
                            }
                            if store
                                .transcript_path(batch.conversation_id())
                                .map_err(MezError::from)?
                                != worker_path
                            {
                                return Err(MezError::invalid_state(
                                    "initial transcript settlement target changed",
                                ));
                            }
                            // Admission already made rows and epoch durable before
                            // releasing this claim. The worker retires its exact
                            // receipt; it writes no new historical rows or actions.
                            store
                                .settle_transcript_append_receipt(&batch, id)
                                .map_err(MezError::from)
                        })
                        .await
                        .map_err(|error| {
                            MezError::invalid_state(format!(
                                "initial transcript settlement worker failed: {error}"
                            ))
                        })
                        .and_then(|result| result)
                    } else {
                        Err(MezError::invalid_state(
                            "initial transcript worker received an unclaimed publication",
                        ))
                    };
                    let outcome = match result {
                        Ok(()) => {
                            report.completed = report.completed.saturating_add(1);
                            PersistenceEvent::InitialTranscriptCompleted {
                                batch: initial_batch,
                                path,
                            }
                        }
                        Err(error) => {
                            report.failed = report.failed.saturating_add(1);
                            // The publication already passed admission. Only I/O
                            // can make the same retirement attempt succeed later;
                            // state/authority mismatches need explicit repair.
                            let retryable = error.kind() == crate::error::MezErrorKind::Io;
                            PersistenceEvent::InitialTranscriptFailed {
                                batch: initial_batch,
                                path,
                                error: error.message().to_string(),
                                retryable,
                            }
                        }
                    };
                    batch.push(RuntimeEvent::Persistence(
                        PersistenceEvent::TranscriptClaim {
                            claim_id: claim_id.unwrap_or(0),
                            attempt: attempt.map(|attempt| attempt.occurrence),
                            outcome: Box::new(outcome),
                        },
                    ));
                }
                RuntimeSideEffect::PersistReplayEpoch {
                    attempt: publication,
                } => {
                    let work = publication.work().clone();
                    let number = publication.number();
                    let worker = work.clone();
                    let (physical, witness) = attempt.map_or((None, None), |attempt| {
                        (
                            Some(attempt.physical),
                            Some((attempt.claim_id, attempt.occurrence)),
                        )
                    });
                    let completion = match tokio::task::spawn_blocking(move || {
                        let _physical = physical;
                        // Keep the failure with the original work before
                        // dropping the writer witness, even if delivery is lost.
                        match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                            publication.execute()
                        })) {
                            Ok(completion) => completion,
                            Err(_) => worker
                                .failed(number, "canonical publication worker panicked".into()),
                        }
                    })
                    .await
                    {
                        Ok(completion) => completion,
                        Err(error) => work.failed(
                            number,
                            format!("canonical publication worker failed: {error}"),
                        ),
                    };
                    if completion.error().is_some() {
                        report.failed = report.failed.saturating_add(1);
                    } else {
                        report.completed = report.completed.saturating_add(1);
                    }
                    let outcome = PersistenceEvent::ReplayEpochCompleted { completion };
                    let event = if let Some((claim_id, occurrence)) = witness {
                        PersistenceEvent::TranscriptClaim {
                            claim_id,
                            attempt: Some(occurrence),
                            outcome: Box::new(outcome),
                        }
                    } else {
                        outcome
                    };
                    batch.push(RuntimeEvent::Persistence(event));
                }
                RuntimeSideEffect::PersistTranscriptEntries {
                    store,
                    path,
                    batch: append,
                } => {
                    let event = execute_ordinary_append(store, path, append, attempt).await;
                    if let Some(event) = account_ordinary_append(
                        event,
                        &mut report,
                        #[cfg(test)]
                        provider_phase,
                        #[cfg(test)]
                        &mut withheld_ack,
                    )
                    .await
                    {
                        batch.push(RuntimeEvent::Persistence(event));
                    }
                }
                RuntimeSideEffect::PersistAgentSessionMetadata {
                    store,
                    mezzanine_session_id,
                    generation,
                    retry_attempt,
                    records,
                } => {
                    let attempt = attempt.ok_or_else(|| {
                        MezError::invalid_state("metadata worker received an unclaimed checkpoint")
                    })?;
                    let path = store.agent_session_metadata_checkpoint_file(&mezzanine_session_id);
                    let outcome = match persist_agent_session_metadata(
                        store.clone(),
                        mezzanine_session_id.clone(),
                        records.clone(),
                        attempt.physical,
                        attempt.history,
                    )
                    .await
                    {
                        Ok(bytes) => {
                            report.completed = report.completed.saturating_add(1);
                            report.bytes_written = report.bytes_written.saturating_add(bytes);
                            PersistenceEvent::AgentSessionMetadataCompleted {
                                mezzanine_session_id,
                                generation,
                                path,
                                records: records.len(),
                                bytes,
                            }
                        }
                        Err(error) => {
                            report.failed = report.failed.saturating_add(1);
                            PersistenceEvent::AgentSessionMetadataFailed {
                                effect: Box::new(RuntimeSideEffect::PersistAgentSessionMetadata {
                                    store,
                                    mezzanine_session_id,
                                    generation,
                                    retry_attempt,
                                    records,
                                }),
                                path,
                                error: error.message().to_string(),
                            }
                        }
                    };
                    batch.push(RuntimeEvent::Persistence(
                        PersistenceEvent::TranscriptClaim {
                            claim_id: attempt.claim_id,
                            attempt: Some(attempt.occurrence),
                            outcome: Box::new(outcome),
                        },
                    ));
                }
                RuntimeSideEffect::PersistPresentationEntries {
                    store,
                    path,
                    mut entries,
                    attempt: presentation_attempt,
                    ..
                } => {
                    let mut attempts = vec![presentation_attempt];
                    while matches!(
                        effects.peek(),
                        Some((RuntimeSideEffect::PersistPresentationEntries {
                            store: next_store,
                            path: next_path,
                            entries: next_entries,
                            ..
                        }, _)) if next_store == &store
                            && next_path == &path
                            && store.records_presentation_batch(next_entries) == store.records_presentation_batch(&entries)
                            && next_entries.first().map(|entry| &entry.conversation_id)
                                == entries.first().map(|entry| &entry.conversation_id)
                    ) {
                        let Some((
                            RuntimeSideEffect::PersistPresentationEntries {
                                entries: next_entries,
                                attempt: next_attempt,
                                ..
                            },
                            _,
                        )) = effects.next()
                        else {
                            unreachable!("peeked presentation effect must remain compatible");
                        };
                        entries.extend(next_entries);
                        attempts.push(next_attempt);
                    }
                    let conversation_id = entries
                        .first()
                        .map(|entry| entry.conversation_id.clone())
                        .unwrap_or_default();
                    let entry_count = entries.len();
                    let custody = attempt.as_ref().and_then(|attempt| attempt.history.clone());
                    let (witness, physical) = match attempt {
                        Some(attempt) => (
                            Some((attempt.claim_id, attempt.occurrence)),
                            Some(attempt.physical),
                        ),
                        None if entries.is_empty() => (None, None),
                        None => {
                            return Err(MezError::invalid_state(
                                "presentation worker received an unclaimed batch",
                            ));
                        }
                    };
                    if let Some(outcome) = refuse_quarantined_presentation(
                        custody.as_deref(),
                        &conversation_id,
                        &path,
                        &attempts,
                        entry_count,
                    ) {
                        drop(physical);
                        let (claim_id, occurrence) =
                            witness.expect("quarantine refusal has a witness");
                        report.failed = report.failed.saturating_add(1);
                        batch.push(RuntimeEvent::Persistence(
                            PersistenceEvent::TranscriptClaim {
                                claim_id,
                                attempt: Some(occurrence),
                                outcome: Box::new(outcome),
                            },
                        ));
                        continue;
                    }
                    let receipt = if custody.as_ref().is_some_and(|owner| {
                        owner.parked.load(std::sync::atomic::Ordering::Acquire)
                    }) {
                        mez_transcript_store::store::PresentationAttempt::parked()
                    } else {
                        mez_transcript_store::store::PresentationAttempt::default()
                    };
                    if store.records_presentation_batch(&entries)
                        && let Some(owner) = &custody
                    {
                        let _ = owner.presentation.set((
                            receipt.clone(),
                            attempts.clone(),
                            entry_count,
                        ));
                    }
                    let delivery = custody.clone();
                    let result = if entries.is_empty() {
                        Ok(0)
                    } else {
                        // A completion names the queued destination, so only
                        // issue writes when the store resolves that same path.
                        match store.presentation_path(&conversation_id) {
                            Ok(expected) if expected == path => {
                                let destination = path.clone();
                                let cid = conversation_id.clone();
                                let members = attempts.clone();
                                let retained = custody.clone();
                                let joined = store
                                    .append_presentation_with_return(&entries, physical, receipt, move |result| {
                                        let Some(custody) = custody else { return; };
                                        let outcome = match result {
                                            Ok(bytes) => PersistenceEvent::PresentationCompleted {
                                                conversation_id: cid, path: destination, attempts: members,
                                                entries: entry_count, bytes: *bytes,
                                            },
                                            Err(error) => PersistenceEvent::PresentationFailed {
                                                conversation_id: cid, path: destination,
                                                evidence: crate::runtime::PresentationFailureEvidence::capture(&members, error),
                                                attempts: members, entries: entry_count,
                                                stage: crate::runtime::PresentationAppendFailureStage::from(error),
                                                error: error.to_string(),
                                            },
                                        };
                                        let _ = custody.outcome.set(outcome);
                                    })
                                    .await;
                                // An unwind after the return slot was filled cannot
                                // replace a durable success with join uncertainty.
                                match retained.as_ref().and_then(|slot| slot.outcome.get()) {
                                    Some(PersistenceEvent::PresentationCompleted {
                                        bytes, ..
                                    }) => Ok(*bytes),
                                    _ => joined,
                                }
                            }
                            Ok(_) => Err(mez_transcript_store::TranscriptStoreError::conflict(
                                "ordinary presentation write target changed",
                            )
                            .into()),
                            Err(error) => Err(error.into()),
                        }
                    };
                    let outcome = match result {
                        Ok(bytes) => {
                            report.completed = report.completed.saturating_add(1);
                            report.bytes_written = report.bytes_written.saturating_add(bytes);
                            PersistenceEvent::PresentationCompleted {
                                conversation_id,
                                path,
                                attempts,
                                entries: entry_count,
                                bytes,
                            }
                        }
                        Err(error) => {
                            report.failed = report.failed.saturating_add(1);
                            let evidence = crate::runtime::PresentationFailureEvidence::capture(
                                &attempts, &error,
                            );
                            PersistenceEvent::PresentationFailed {
                                conversation_id,
                                path,
                                attempts,
                                entries: entry_count,
                                stage: crate::runtime::PresentationAppendFailureStage::from(&error),
                                evidence,
                                error: error.into_error().message().to_string(),
                            }
                        }
                    };
                    if let Some(owner) = delivery
                        && owner.presentation.get().is_some()
                        && owner.outcome.get().is_none()
                        && let PersistenceEvent::PresentationFailed {
                            stage: crate::runtime::PresentationAppendFailureStage::NotIssued,
                            ..
                        } = &outcome
                    {
                        let _ = owner.outcome.set(outcome.clone());
                    }
                    let event = if let Some((claim_id, occurrence)) = witness {
                        PersistenceEvent::TranscriptClaim {
                            claim_id,
                            attempt: Some(occurrence),
                            outcome: Box::new(outcome),
                        }
                    } else {
                        outcome
                    };
                    #[cfg(test)]
                    if withheld_ack
                        .as_ref()
                        .is_some_and(|(family, _)| *family == WithheldPersistenceAck::Presentation)
                    {
                        let (_, ack) = withheld_ack.take().unwrap();
                        ack.send(event)
                            .expect("fixture still observing writer result");
                        continue;
                    }
                    batch.push(RuntimeEvent::Persistence(event));
                }
                RuntimeSideEffect::PersistSteeringPresentation {
                    store,
                    path,
                    entry,
                    generation,
                    ..
                } => {
                    let attempt = attempt.ok_or_else(|| {
                        MezError::invalid_state("steering writer received an unclaimed occurrence")
                    })?;
                    let conversation_id = entry.conversation_id.clone();
                    let source = crate::storage::transcript::steering::Source::decode(
                        entry.source_text.as_deref().unwrap_or_default(),
                    )?;
                    let written = if attempt.history.as_ref().is_some_and(|owner| {
                        owner
                            .reuse_presentation_refused
                            .load(std::sync::atomic::Ordering::Acquire)
                    }) {
                        None
                    } else {
                        store
                            .append_presentation_many_guarded_async(
                                &[*entry],
                                Some(attempt.physical),
                            )
                            .await
                            .ok()
                    };
                    let success = written.is_some();
                    if let Some(bytes) = written {
                        report.completed = report.completed.saturating_add(1);
                        report.bytes_written = report.bytes_written.saturating_add(bytes);
                    } else {
                        report.failed = report.failed.saturating_add(1);
                    }
                    batch.push(RuntimeEvent::Persistence(
                        PersistenceEvent::TranscriptClaim {
                            claim_id: attempt.claim_id,
                            attempt: Some(attempt.occurrence),
                            outcome: Box::new(PersistenceEvent::SteeringPresentationSettled {
                                conversation_id,
                                receipt_id: source.receipt.id,
                                generation,
                                path,
                                success,
                            }),
                        },
                    ));
                }
                RuntimeSideEffect::PersistSessionArchive {
                    store,
                    conversation_id,
                    operation,
                } => {
                    let attempt = attempt.ok_or_else(|| {
                        MezError::invalid_state("archive worker received an unclaimed operation")
                    })?;
                    if let Some(owner) = attempt
                        .history
                        .as_ref()
                        .filter(|owner| owner.reuse_archive_refused)
                    {
                        let outcome = PersistenceEvent::SessionArchiveFailed {
                            conversation_id,
                            operation,
                            error: "original reuse history is quarantined; archive operation not issued".into(),
                        };
                        let _ = owner.outcome.set(outcome.clone());
                        drop(attempt.physical);
                        report.failed = report.failed.saturating_add(1);
                        batch.push(RuntimeEvent::Persistence(
                            PersistenceEvent::TranscriptClaim {
                                claim_id: attempt.claim_id,
                                attempt: Some(attempt.occurrence),
                                outcome: Box::new(outcome),
                            },
                        ));
                        continue;
                    }
                    let result = persist_session_archive_operation(
                        store,
                        conversation_id.clone(),
                        operation,
                        attempt.physical,
                    )
                    .await;
                    let outcome = match result {
                        Ok(bytes) => {
                            report.completed = report.completed.saturating_add(1);
                            report.bytes_written = report.bytes_written.saturating_add(bytes);
                            PersistenceEvent::SessionArchiveCompleted {
                                conversation_id,
                                operation,
                                bytes,
                            }
                        }
                        Err(error) => {
                            report.failed = report.failed.saturating_add(1);
                            PersistenceEvent::SessionArchiveFailed {
                                conversation_id,
                                operation,
                                error: error.message().to_string(),
                            }
                        }
                    };
                    let event = PersistenceEvent::TranscriptClaim {
                        claim_id: attempt.claim_id,
                        attempt: Some(attempt.occurrence),
                        outcome: Box::new(outcome),
                    };
                    #[cfg(test)]
                    if withheld_ack.as_ref().is_some_and(|(family, _)| {
                        *family == WithheldPersistenceAck::Restore
                            && matches!(&event, PersistenceEvent::TranscriptClaim { outcome, .. }
                                if matches!(outcome.as_ref(), PersistenceEvent::SessionArchiveCompleted {
                                    operation: SessionArchiveOperation::Restore, ..
                                }))
                    }) && let Some((_, reply)) = withheld_ack.take()
                    {
                        let _ = reply.send(event);
                        continue;
                    }
                    batch.push(RuntimeEvent::Persistence(event));
                }
                RuntimeSideEffect::PersistSavedSessionRetention {
                    store,
                    now_unix_seconds,
                    protected_conversation_ids,
                    schedule_next,
                } => {
                    let attempt = attempt.ok_or_else(|| {
                        MezError::invalid_state("retention worker received an unclaimed operation")
                    })?;
                    let custody = attempt.history.ok_or_else(|| {
                        MezError::invalid_state("retention worker received no result slot")
                    })?;
                    let physical = attempt.physical;
                    let outcome = tokio::task::spawn_blocking(move || {
                        let _physical = physical;
                        custody
                            .started
                            .store(true, std::sync::atomic::Ordering::Release);
                        let outcome = match store.enforce_saved_session_retention(
                            now_unix_seconds,
                            &protected_conversation_ids,
                        ) {
                            Ok(retention_report) => {
                                PersistenceEvent::SavedSessionRetentionCompleted {
                                    report: retention_report,
                                    schedule_next,
                                }
                            }
                            Err(error) => PersistenceEvent::SavedSessionRetentionFailed {
                                error: error.message().to_string(),
                                schedule_next,
                            },
                        };
                        // Keep the result even if the async waiter disappears.
                        let _ = custody.outcome.set(outcome.clone());
                        outcome
                    })
                    .await
                    .map_err(|_| {
                        MezError::invalid_state(
                            "saved-session retention worker did not return an outcome",
                        )
                    })?;
                    if matches!(
                        &outcome,
                        PersistenceEvent::SavedSessionRetentionCompleted { .. }
                    ) {
                        report.completed = report.completed.saturating_add(1);
                    } else {
                        report.failed = report.failed.saturating_add(1);
                    }
                    batch.push(RuntimeEvent::Persistence(
                        PersistenceEvent::TranscriptClaim {
                            claim_id: attempt.claim_id,
                            attempt: Some(attempt.occurrence),
                            outcome: Box::new(outcome),
                        },
                    ));
                }
                RuntimeSideEffect::PersistTokenUsage { store, event } => {
                    let path = store.path().to_path_buf();
                    match persist_token_usage_event(store, event).await {
                        Ok(()) => {
                            report.completed = report.completed.saturating_add(1);
                            batch.push(RuntimeEvent::Persistence(PersistenceEvent::Completed {
                                target: PersistenceTarget::TokenUsage,
                                path,
                                bytes: 0,
                            }));
                        }
                        Err(error) => {
                            report.failed = report.failed.saturating_add(1);
                            batch.push(RuntimeEvent::Persistence(PersistenceEvent::Failed {
                                target: PersistenceTarget::TokenUsage,
                                path,
                                error: error.message().to_string(),
                            }));
                        }
                    }
                }
                RuntimeSideEffect::PersistExternalSourceRetirement { work } => {
                    let path = work.path().to_path_buf();
                    match persist_external_source_retirement(work).await {
                        Ok(()) => {
                            report.completed = report.completed.saturating_add(1);
                            batch.push(RuntimeEvent::Persistence(PersistenceEvent::Completed {
                                target: PersistenceTarget::TokenUsage,
                                path,
                                bytes: 0,
                            }));
                        }
                        Err(error) => {
                            report.failed = report.failed.saturating_add(1);
                            batch.push(RuntimeEvent::Persistence(PersistenceEvent::Failed {
                                target: PersistenceTarget::TokenUsage,
                                path,
                                error: error.message().to_string(),
                            }));
                        }
                    }
                }
                RuntimeSideEffect::PersistExternalSourceRenewal { work } => {
                    if work.execute_persistence().await {
                        report.completed = report.completed.saturating_add(1);
                    } else {
                        report.failed = report.failed.saturating_add(1);
                    }
                    batch.push(RuntimeEvent::Persistence(
                        PersistenceEvent::ExternalSourceRenewalCompleted { work },
                    ));
                }
                RuntimeSideEffect::SettleAgentProviderPersistence { work } => {
                    if let Some(custody) = provider_phase {
                        // Preserve earlier completion order before this phase
                        // publishes independently of the driver's remaining batch.
                        if !batch.events.is_empty() {
                            transcript_failed |= persistence_batch_has_transcript_failure(&batch);
                            let prior = super::pane_io::submit_pane_runtime_events_bounded(
                                handle,
                                std::mem::take(&mut batch),
                            )
                            .await?;
                            report.submitted_events =
                                report.submitted_events.saturating_add(prior.accepted);
                            report.applied_events =
                                report.applied_events.saturating_add(prior.applied);
                        }
                        let phase = custody.execute(handle, work).await?;
                        report.completed = report.completed.saturating_add(phase.completed);
                        report.failed = report.failed.saturating_add(phase.failed);
                        report.submitted_events =
                            report.submitted_events.saturating_add(phase.submitted);
                        report.applied_events = report.applied_events.saturating_add(phase.applied);
                    } else {
                        let turn_id = work.turn.turn_id.clone();
                        let generation = work.generation;
                        let provider_id = work.provider_id.clone();
                        let settlement = match handle.claim_budget_persistence_work(work).await {
                            Ok(Some(work)) => settle_agent_provider_persistence(work).await,
                            Ok(None) => Ok(None),
                            Err(error) => Err(error),
                        };
                        match settlement {
                            Ok(Some(outcome)) => {
                                report.completed = report.completed.saturating_add(1);
                                // Keep prior outcomes ahead of the adoption, but
                                // do not wait for its history-fenced follow-up.
                                if !batch.events.is_empty() {
                                    transcript_failed |=
                                        persistence_batch_has_transcript_failure(&batch);
                                    let prior = super::pane_io::submit_pane_runtime_events_bounded(
                                        handle,
                                        std::mem::take(&mut batch),
                                    )
                                    .await?;
                                    report.submitted_events =
                                        report.submitted_events.saturating_add(prior.accepted);
                                    report.applied_events =
                                        report.applied_events.saturating_add(prior.applied);
                                }
                                let ingress =
                                    super::pane_io::submit_persistence_bookkeeping_result_bounded(
                                        handle,
                                        super::AgentProviderEvent::PersistenceSettled {
                                            outcome: Box::new(outcome),
                                        },
                                    )
                                    .await?;
                                report.submitted_events =
                                    report.submitted_events.saturating_add(ingress.accepted);
                                report.applied_events =
                                    report.applied_events.saturating_add(ingress.applied);
                            }
                            // Consume only this delivery, without a success or
                            // failure event for the genuine phase/deadline owner.
                            Ok(None) => {
                                report.completed = report.completed.saturating_add(1);
                            }
                            Err(error) => {
                                report.failed = report.failed.saturating_add(1);
                                batch.push(RuntimeEvent::AgentProvider(
                                    super::AgentProviderEvent::PersistenceFailed {
                                        turn_id,
                                        generation,
                                        provider_id,
                                        kind: "persistence".to_string(),
                                        message: error.message().to_string(),
                                    },
                                ));
                            }
                        }
                    }
                }
                RuntimeSideEffect::PersistPromptHistory {
                    store,
                    path,
                    conversation_id,
                    prompt,
                } => match persist_prompt_history(store, conversation_id, prompt).await {
                    Ok(bytes) => {
                        report.completed = report.completed.saturating_add(1);
                        report.bytes_written = report.bytes_written.saturating_add(bytes);
                        batch.push(RuntimeEvent::Persistence(PersistenceEvent::Completed {
                            target: PersistenceTarget::Transcript,
                            path,
                            bytes,
                        }));
                    }
                    Err(error) => {
                        report.failed = report.failed.saturating_add(1);
                        batch.push(RuntimeEvent::Persistence(PersistenceEvent::Failed {
                            target: PersistenceTarget::Transcript,
                            path,
                            error: error.message().to_string(),
                        }));
                    }
                },
                RuntimeSideEffect::PersistCommandPromptHistory {
                    store,
                    path,
                    command,
                } => match persist_command_prompt_history(store, command).await {
                    Ok(bytes) => {
                        report.completed = report.completed.saturating_add(1);
                        report.bytes_written = report.bytes_written.saturating_add(bytes);
                        batch.push(RuntimeEvent::Persistence(PersistenceEvent::Completed {
                            target: PersistenceTarget::Transcript,
                            path,
                            bytes,
                        }));
                    }
                    Err(error) => {
                        report.failed = report.failed.saturating_add(1);
                        batch.push(RuntimeEvent::Persistence(PersistenceEvent::Failed {
                            target: PersistenceTarget::Transcript,
                            path,
                            error: error.message().to_string(),
                        }));
                    }
                },
                RuntimeSideEffect::PersistRegistry { registry, update } => {
                    let path = registry.registry_file();
                    match apply_registry_update_async(&registry, &update).await {
                        Ok(_changed) => {
                            report.completed = report.completed.saturating_add(1);
                            batch.push(RuntimeEvent::Persistence(PersistenceEvent::Completed {
                                target: PersistenceTarget::Registry,
                                path,
                                bytes: 0,
                            }));
                        }
                        Err(error) => {
                            report.failed = report.failed.saturating_add(1);
                            batch.push(RuntimeEvent::Persistence(PersistenceEvent::Failed {
                                target: PersistenceTarget::Registry,
                                path,
                                error: error.message().to_string(),
                            }));
                        }
                    }
                }
                _ => {}
            }
            handle.record_latency_phase(
                crate::host::async_runtime::AsyncRuntimeLatencyPhase::PersistenceOperation,
                u64::try_from(persistence_operation_started.elapsed().as_millis())
                    .unwrap_or(u64::MAX),
            );
        }
        handle.record_latency_phase(
            crate::host::async_runtime::AsyncRuntimeLatencyPhase::PersistenceBatch,
            u64::try_from(persistence_batch_started.elapsed().as_millis()).unwrap_or(u64::MAX),
        );
        // Actual operations returned; callback delivery is not physical proof.
        audit_batch.finish();
        transcript_failed |= persistence_batch_has_transcript_failure(&batch);
        if !batch.events.is_empty() {
            let ingress = super::pane_io::submit_pane_runtime_events_bounded(handle, batch).await?;
            report.submitted_events = report.submitted_events.saturating_add(ingress.accepted);
            report.applied_events = report.applied_events.saturating_add(ingress.applied);
        }
        if transcript_failed {
            tokio::time::sleep(config.idle_interval).await;
        }
    }

    if append_ingress_error.is_none()
        && let Some(until) = append_backoff_until
    {
        // A finite poll budget ending on a failure still owes its pacing.
        tokio::time::sleep_until(until).await;
    }
    report.terminal_state = *lifecycle_watcher.borrow();
    append_ingress_error.map_or(Ok(report), Err)
}

/// Runs one actor-qualified concurrent append with its original witness.
async fn execute_parallel_append(
    effect: RuntimeSideEffect,
    attempt: Option<super::actor::routes::TranscriptWriteAttempt>,
) -> (PersistenceEvent, std::time::Instant) {
    let RuntimeSideEffect::PersistTranscriptEntries { store, path, batch } = effect else {
        unreachable!("parallel writer received an unordered effect")
    };
    let started = std::time::Instant::now();
    (
        execute_ordinary_append(store, path, batch, attempt).await,
        started,
    )
}

/// Executes the original store proposal with the same physical reservation in
/// either writer lane. Dropping the observer does not retire a blocking write.
pub(super) async fn execute_ordinary_append(
    store: AgentTranscriptStore,
    path: PathBuf,
    batch: crate::storage::transcript::TranscriptAppendBatch,
    attempt: Option<super::actor::routes::TranscriptWriteAttempt>,
) -> PersistenceEvent {
    let conversation_id = batch.conversation_id().to_string();
    let first_sequence = batch.first_sequence();
    let result = match (&attempt, store.transcript_path(&conversation_id)) {
        (Some(attempt), Ok(expected)) if expected == path && attempt.receipt.is_some() => {
            persist_transcript_batch_with_generation(
                store,
                batch.clone(),
                attempt.claim_id,
                attempt.physical.clone(),
                attempt.receipt.clone().expect("matched a live receipt"),
                attempt.no_replay,
            )
            .await
        }
        (Some(_), Ok(expected)) if expected == path => Err((
            MezError::invalid_args("ordinary transcript write lacks its original journal"),
            TranscriptWriteFailureEvidence::NotDispatched,
        )),
        (Some(_), Ok(_)) => Err((
            MezError::invalid_args("ordinary transcript write target changed"),
            TranscriptWriteFailureEvidence::NotDispatched,
        )),
        (Some(_), Err(error)) => Err((
            MezError::from(error),
            TranscriptWriteFailureEvidence::NotDispatched,
        )),
        (None, _) => Err((
            MezError::invalid_state("transcript worker received an unclaimed append"),
            TranscriptWriteFailureEvidence::NotDispatched,
        )),
    };
    let outcome = match result {
        Ok(bytes) => PersistenceEvent::TranscriptCompleted {
            conversation_id,
            first_sequence,
            batch,
            path,
            bytes,
        },
        Err((error, evidence)) => PersistenceEvent::TranscriptFailed {
            conversation_id,
            first_sequence,
            batch,
            path,
            retryable: !matches!(
                error.kind(),
                crate::error::MezErrorKind::Conflict | crate::error::MezErrorKind::InvalidArgs
            ),
            error: error.message().to_string(),
            evidence: Some(evidence),
        },
    };
    PersistenceEvent::TranscriptClaim {
        claim_id: attempt.as_ref().map_or(0, |attempt| attempt.claim_id),
        attempt: attempt.map(|attempt| attempt.occurrence),
        outcome: Box::new(outcome),
    }
}

/// Updates the writer report, preserving the original completion event and
/// the test-only ability to withhold its delivery after the physical write.
#[cfg_attr(
    not(test),
    allow(clippy::unused_async, reason = "the test acknowledgement gate awaits")
)]
async fn account_ordinary_append(
    event: PersistenceEvent,
    report: &mut AsyncPersistenceSideEffectServiceReport,
    #[cfg(test)] provider_phase: Option<&super::persistence_retirement::ProviderPhaseCustody>,
    #[cfg(test)] withheld_ack: &mut Option<(
        WithheldPersistenceAck,
        tokio::sync::oneshot::Sender<PersistenceEvent>,
    )>,
) -> Option<PersistenceEvent> {
    let PersistenceEvent::TranscriptClaim { outcome, .. } = &event else {
        unreachable!("ordinary append returns its original claim")
    };
    if let PersistenceEvent::TranscriptCompleted { bytes, .. } = outcome.as_ref() {
        report.completed = report.completed.saturating_add(1);
        report.bytes_written = report.bytes_written.saturating_add(*bytes);
        #[cfg(test)]
        if let Some(phase) = provider_phase {
            phase.observe_saved_sqlite_ack_for_tests(&event).await;
        }
        #[cfg(test)]
        if withheld_ack
            .as_ref()
            .is_some_and(|(family, _)| *family == WithheldPersistenceAck::Transcript)
        {
            let (_, ack) = withheld_ack.take().unwrap();
            ack.send(event)
                .expect("fixture still observing writer result");
            return None;
        }
    } else {
        report.failed = report.failed.saturating_add(1);
    }
    Some(event)
}

/// Publication can split a drain into several batches. Failure backoff belongs
/// to the whole drain, including an earlier batch already handed to the actor.
fn persistence_batch_has_transcript_failure(batch: &RuntimeEventBatch) -> bool {
    batch.events.iter().any(|event| match event {
        RuntimeEvent::Persistence(PersistenceEvent::TranscriptFailed { .. }) => true,
        RuntimeEvent::Persistence(PersistenceEvent::TranscriptClaim { outcome, .. }) => {
            matches!(outcome.as_ref(), PersistenceEvent::TranscriptFailed { .. })
        }
        _ => false,
    })
}

/// Builds an auxiliary wrapper with independently retained ordered-writer custody.
///
/// Invalid drain configuration returns an error before work starts. The supervisor
/// binds same-actor publisher dependencies before polling wrappers and rejects
/// duplicate writers for one actor. Normal poll/lifecycle completion can finish
/// this wrapper while the same actual writer serves final publisher records;
/// supervised retirement then observes its final drain and cached actual join.
/// Wrapper cancellation alone is neither writer termination nor a storage ack.
pub fn build_async_persistence_side_effect_service(
    name: impl Into<String>,
    handle: AsyncRuntimeSessionHandle,
    config: AsyncRuntimeSideEffectServiceConfig,
) -> Result<AsyncRuntimeService> {
    config.validate()?;
    let retirement =
        super::persistence_retirement::PersistenceServiceRetirement::new(handle, config);
    let owned = retirement.clone();
    let mut service =
        AsyncRuntimeService::new_auxiliary(name, async move { owned.run_wrapper().await });
    service.persistence_retirement = Some(retirement);
    Ok(service)
}

/// Drains render invalidation effects, composes frames through the actor, and
/// hands resulting client-output flush effects to a concrete output worker.
///
/// This service is the Phase 6 render boundary. It deliberately drains only
/// `RenderClient` effects, leaving provider, pane I/O, timer, persistence, and
/// other side-effect families queued for their own workers.
#[cfg(test)]
pub async fn run_async_render_side_effect_service<A, P, S>(
    handle: &AsyncRuntimeSessionHandle,
    config: AsyncRuntimeSideEffectServiceConfig,
    terminal_config: TerminalClientLoopConfig,
    mut status_provider: P,
    mut apply: A,
    mut should_stop: S,
) -> Result<AsyncRuntimeSideEffectServiceReport>
where
    A: FnMut(RuntimeSideEffect) -> Result<()>,
    P: FnMut(&ClientId, u64) -> Result<Option<ClientStatusLine>>,
    S: FnMut(u64, RuntimeLifecycleState) -> bool,
{
    config.validate()?;
    let mut lifecycle_watcher = handle.lifecycle_state_watcher();
    let mut side_effect_watcher = handle.side_effect_delivery_watcher();
    let mut report = AsyncRuntimeSideEffectServiceReport {
        polls: 0,
        drained: 0,
        applied: 0,
        terminal_state: *lifecycle_watcher.borrow(),
    };

    while report.polls < config.max_polls {
        let state = *lifecycle_watcher.borrow_and_update();
        report.terminal_state = state;
        if should_stop(report.polls, state) {
            return Ok(report);
        }

        report.polls = report.polls.saturating_add(1);
        let effects = handle.drain_render_side_effects(config.drain_limit).await?;
        if effects.is_empty() {
            if report.polls >= config.max_polls {
                return Ok(report);
            }
            if should_stop(report.polls, state) {
                return Ok(report);
            }
            wait_for_side_effects_or_bounded_idle(
                &mut lifecycle_watcher,
                &mut side_effect_watcher,
                config,
            )
            .await;
            continue;
        }
        report.drained = report
            .drained
            .saturating_add(u64::try_from(effects.len()).unwrap_or(u64::MAX));
        for effect in effects {
            let RuntimeSideEffect::RenderClient { client_id, reason } = effect else {
                continue;
            };
            let status = status_provider(&client_id, report.applied)?;
            let Some(flush) = handle
                .render_client_side_effect(client_id, reason, terminal_config.clone(), status, 0)
                .await?
            else {
                continue;
            };
            apply(RuntimeSideEffect::FlushClientOutput {
                client_id: flush.client_id,
                presentation_ids: flush.presentation_ids,
                lines: flush.lines,
                line_style_spans: flush.line_style_spans,
                modes: flush.modes,
            })?;
            report.applied = report.applied.saturating_add(1);
        }
    }

    report.terminal_state = *lifecycle_watcher.borrow();
    Ok(report)
}

/// Builds an auxiliary supervised service for render side effects.
#[cfg(test)]
#[allow(
    dead_code,
    reason = "test-only adapter retained for focused boundary coverage"
)]
pub fn build_async_render_side_effect_service<A, P>(
    name: impl Into<String>,
    handle: AsyncRuntimeSessionHandle,
    config: AsyncRuntimeSideEffectServiceConfig,
    terminal_config: TerminalClientLoopConfig,
    mut status_provider: P,
    mut apply: A,
) -> Result<AsyncRuntimeService>
where
    A: FnMut(RuntimeSideEffect) -> Result<()> + Send + 'static,
    P: FnMut(&ClientId, u64) -> Result<Option<ClientStatusLine>> + Send + 'static,
{
    config.validate()?;
    Ok(AsyncRuntimeService::new_auxiliary(name, async move {
        let report = run_async_render_side_effect_service(
            &handle,
            config,
            terminal_config,
            &mut status_provider,
            &mut apply,
            |_, state| is_terminal_runtime_lifecycle_state(state),
        )
        .await?;
        Ok(AsyncRuntimeServiceExit::completed(report.applied))
    }))
}

/// Drains styled client-output flush effects and writes them to an attached
/// terminal I/O endpoint.
pub async fn run_async_client_output_flush_service<I, S>(
    handle: &AsyncRuntimeSessionHandle,
    client_id: ClientId,
    io: &mut I,
    config: AsyncRuntimeSideEffectServiceConfig,
    mut should_stop: S,
) -> Result<AsyncClientOutputFlushServiceReport>
where
    I: AsyncAttachedTerminalIo,
    S: FnMut(u64, RuntimeLifecycleState) -> bool,
{
    config.validate()?;
    let mut lifecycle_watcher = handle.lifecycle_state_watcher();
    let mut side_effect_watcher = handle.side_effect_delivery_watcher();
    let mut report = AsyncClientOutputFlushServiceReport {
        polls: 0,
        drained: 0,
        flushed: 0,
        bytes_written: 0,
        partial_writes: 0,
        pending_output_bytes: 0,
        output_hangups: 0,
        error_roles: Vec::new(),
        terminal_state: *lifecycle_watcher.borrow(),
    };

    while report.polls < config.max_polls {
        let state = *lifecycle_watcher.borrow_and_update();
        report.terminal_state = state;
        if should_stop(report.polls, state) {
            return Ok(report);
        }

        report.polls = report.polls.saturating_add(1);
        let effects = handle
            .drain_client_output_flush_side_effects(Some(client_id.clone()), config.drain_limit)
            .await?;
        if effects.is_empty() {
            if io.pending_output_bytes() > 0 {
                let flush_started = std::time::Instant::now();
                let write_result = io
                    .flush_pending_output(DEFAULT_ATTACHED_TERMINAL_OUTPUT_WRITE_LIMIT_BYTES)
                    .await;
                handle.record_latency_phase(
                    crate::host::async_runtime::AsyncRuntimeLatencyPhase::OutputFlush,
                    u64::try_from(flush_started.elapsed().as_millis()).unwrap_or(u64::MAX),
                );
                let write_report = write_result?;
                let committed_ids = io.take_committed_presentation_ids();
                if !committed_ids.is_empty() {
                    handle
                        .acknowledge_zen_focus_label_presentations(
                            client_id.clone(),
                            committed_ids,
                            crate::runtime::current_unix_millis(),
                        )
                        .await?;
                }
                report.bytes_written = report
                    .bytes_written
                    .saturating_add(write_report.bytes_written);
                report.pending_output_bytes = write_report.pending_bytes;
                if write_report.is_partial() {
                    report.partial_writes = report.partial_writes.saturating_add(1);
                    return Ok(report);
                }
                if write_report.bytes_written > 0 {
                    report.flushed = report.flushed.saturating_add(1);
                }
            }
            if report.polls >= config.max_polls {
                return Ok(report);
            }
            if should_stop(report.polls, state) {
                return Ok(report);
            }
            wait_for_side_effects_or_bounded_idle(
                &mut lifecycle_watcher,
                &mut side_effect_watcher,
                config,
            )
            .await;
            continue;
        }
        report.drained = report
            .drained
            .saturating_add(u64::try_from(effects.len()).unwrap_or(u64::MAX));
        for effect in effects {
            let RuntimeSideEffect::FlushClientOutput {
                presentation_ids,
                lines,
                line_style_spans,
                modes,
                ..
            } = effect
            else {
                continue;
            };
            let flush_started = std::time::Instant::now();
            let write_result = io
                .write_owned_styled_output_with_modes_bounded_and_receipts(
                    lines,
                    line_style_spans,
                    modes,
                    presentation_ids,
                    DEFAULT_ATTACHED_TERMINAL_OUTPUT_WRITE_LIMIT_BYTES,
                )
                .await;
            handle.record_latency_phase(
                crate::host::async_runtime::AsyncRuntimeLatencyPhase::OutputFlush,
                u64::try_from(flush_started.elapsed().as_millis()).unwrap_or(u64::MAX),
            );
            match write_result {
                Ok(write_report) => {
                    let committed_ids = io.take_committed_presentation_ids();
                    if !committed_ids.is_empty() {
                        handle
                            .acknowledge_zen_focus_label_presentations(
                                client_id.clone(),
                                committed_ids,
                                crate::runtime::current_unix_millis(),
                            )
                            .await?;
                    }
                    report.bytes_written = report
                        .bytes_written
                        .saturating_add(write_report.bytes_written);
                    report.pending_output_bytes = write_report.pending_bytes;
                    if write_report.is_partial() {
                        report.partial_writes = report.partial_writes.saturating_add(1);
                        return Ok(report);
                    }
                    if write_report.bytes_written > 0 {
                        report.flushed = report.flushed.saturating_add(1);
                    }
                }
                Err(error) if attached_terminal_output_disconnected(&error) => {
                    report.output_hangups = report.output_hangups.saturating_add(1);
                }
                Err(error) => return Err(error),
            }
        }
    }

    report.terminal_state = *lifecycle_watcher.borrow();
    Ok(report)
}

/// Builds an auxiliary supervised service for client output flushes.
#[cfg(test)]
#[allow(
    dead_code,
    reason = "test-only adapter retained for focused boundary coverage"
)]
pub fn build_async_client_output_flush_service<I>(
    name: impl Into<String>,
    handle: AsyncRuntimeSessionHandle,
    client_id: ClientId,
    mut io: I,
    config: AsyncRuntimeSideEffectServiceConfig,
) -> Result<AsyncRuntimeService>
where
    I: AsyncAttachedTerminalIo + Send + 'static,
{
    config.validate()?;
    Ok(AsyncRuntimeService::new_auxiliary(name, async move {
        let report = run_async_client_output_flush_service(
            &handle,
            client_id,
            &mut io,
            config,
            |_, state| is_terminal_runtime_lifecycle_state(state),
        )
        .await?;
        Ok(AsyncRuntimeServiceExit::completed(report.flushed))
    }))
}

/// Runs the wait for side effects or bounded idle operation for this subsystem.
///
/// The function keeps parsing, state changes, and error propagation in
/// the owning module so callers receive typed results instead of relying
/// on duplicated control-flow logic.
async fn wait_for_side_effects_or_bounded_idle(
    lifecycle_watcher: &mut watch::Receiver<RuntimeLifecycleState>,
    side_effect_watcher: &mut watch::Receiver<u64>,
    config: AsyncRuntimeSideEffectServiceConfig,
) {
    tokio::select! {
        result = side_effect_watcher.changed() => {
            let _ = result;
        }
        result = lifecycle_watcher.changed() => {
            let _ = result;
        }
        _ = sleep(config.idle_interval) => {}
    }
}

/// Runs the apply timer side effects operation for this subsystem.
///
/// The function keeps parsing, state changes, and error propagation in
/// the owning module so callers receive typed results instead of relying
/// on duplicated control-flow logic.
fn apply_timer_side_effects(
    active_timers: &mut BTreeMap<RuntimeTimerKey, Instant>,
    effects: Vec<RuntimeSideEffect>,
    report: &mut AsyncRuntimeTimerServiceReport,
) {
    for effect in effects {
        match effect {
            RuntimeSideEffect::ScheduleTimer { key, delay_ms } => {
                let delay = Duration::from_millis(delay_ms.max(1));
                active_timers.insert(key, Instant::now() + delay);
                report.scheduled = report.scheduled.saturating_add(1);
            }
            RuntimeSideEffect::ScheduleTimerAt { key, deadline } => {
                active_timers.insert(key, deadline);
                report.scheduled = report.scheduled.saturating_add(1);
            }
            RuntimeSideEffect::CancelTimer { key } if active_timers.remove(&key).is_some() => {
                report.cancelled = report.cancelled.saturating_add(1);
            }
            _ => {}
        }
    }
}

/// File-system behavior required for one persistence target.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct PersistenceFilePolicy {
    /// Whether parent directories should be created.
    ensure_parent: bool,
    /// Whether parent directories should be made private.
    private_parent: bool,
    /// Whether the destination file should be made private after writing.
    private_file: bool,
    /// Whether the file should be durably synchronized before completion.
    sync_all: bool,
    /// Whether the destination file must not be a symbolic link.
    reject_file_symlink: bool,
}

/// Returns the persistence file policy for a target.
fn persistence_file_policy(target: PersistenceTarget) -> PersistenceFilePolicy {
    match target {
        PersistenceTarget::AuditLog
        | PersistenceTarget::Transcript
        | PersistenceTarget::TokenUsage
        | PersistenceTarget::Snapshot
        | PersistenceTarget::Config
        | PersistenceTarget::Registry => PersistenceFilePolicy {
            ensure_parent: true,
            private_parent: true,
            private_file: true,
            sync_all: true,
            reject_file_symlink: matches!(target, PersistenceTarget::Config),
        },
        PersistenceTarget::PanePipe => PersistenceFilePolicy {
            ensure_parent: false,
            private_parent: false,
            private_file: false,
            sync_all: false,
            reject_file_symlink: false,
        },
        PersistenceTarget::ProjectConfig => PersistenceFilePolicy {
            ensure_parent: true,
            private_parent: false,
            private_file: false,
            sync_all: true,
            reject_file_symlink: true,
        },
        PersistenceTarget::ProjectInstruction => PersistenceFilePolicy {
            ensure_parent: false,
            private_parent: false,
            private_file: false,
            sync_all: true,
            reject_file_symlink: true,
        },
    }
}

/// Persists byte payloads using the filesystem policy for the target.
async fn persist_side_effect_bytes(
    target: PersistenceTarget,
    path: &Path,
    bytes: &[u8],
    mode: PersistenceWriteMode,
) -> Result<()> {
    let policy = persistence_file_policy(target);
    if policy.reject_file_symlink {
        reject_persistence_file_symlink(path).await?;
    }
    if policy.ensure_parent {
        if policy.private_parent {
            ensure_private_persistence_parent(path).await?;
        } else {
            ensure_persistence_parent(path).await?;
        }
    }

    if mode == PersistenceWriteMode::Replace {
        return atomic_replace_side_effect_bytes(path, bytes, policy).await;
    }

    let mut options = OpenOptions::new();
    options.write(true);
    match mode {
        PersistenceWriteMode::Append => {
            options.create(true).append(true);
        }
        PersistenceWriteMode::Replace => {
            options.create(true).truncate(true);
        }
        PersistenceWriteMode::CreateNew => {
            options.create_new(true);
        }
    }
    let mut file = options.open(path).await?;
    file.write_all(bytes).await?;
    file.flush().await?;
    if policy.private_file {
        set_private_persistence_file_permissions(path).await?;
    }
    if policy.sync_all {
        file.sync_all().await?;
    }
    Ok(())
}

/// Appends one idempotent provider token-usage event on Tokio's blocking pool.
async fn persist_token_usage_event(
    store: crate::storage::token_usage::TokenUsageStore,
    event: crate::storage::token_usage::TokenUsageEvent,
) -> Result<()> {
    tokio::task::spawn_blocking(move || store.append(&event))
        .await
        .map_err(|error| {
            MezError::invalid_state(format!(
                "token-usage persistence worker join failed: {error}"
            ))
        })??;
    Ok(())
}

/// Retires one actor-sealed source on the existing persistence blocking lane.
/// Join failure retains truthful uncertainty, never raw panic payloads or replay.
async fn persist_external_source_retirement(
    work: crate::runtime::ExternalSourceRetirementWork,
) -> Result<()> {
    tokio::task::spawn_blocking(move || work.execute())
        .await
        .map_err(|_| MezError::invalid_state("external source retirement worker join failed"))?
}

/// Settles actor-validated work on the blocking pool. Duplicate delivery returns
/// no settlement, not an error that could consume the genuine phase owner.
pub(super) async fn settle_agent_provider_persistence(
    work: Box<crate::runtime::RuntimeAgentProviderPersistenceWork>,
) -> Result<Option<crate::runtime::RuntimeAgentProviderPersistenceOutcome>> {
    let outcome = tokio::task::spawn_blocking(move || {
        crate::runtime::execute_agent_provider_persistence_work(*work)
    })
    .await
    .map_err(|error| {
        // Executor unwind has its own original-outcome boundary. A panic
        // outside it still cannot expose arbitrary payloads via actor events.
        let cause = if error.is_panic() {
            "panic"
        } else {
            "cancelled"
        };
        MezError::invalid_state(format!("provider persistence worker join failed: {cause}"))
    })??;
    Ok((!outcome.duplicate_delivery && !outcome.withdrawn_delivery).then_some(outcome))
}

/// Atomically replaces one persistence target with a sibling temp-file rename.
///
/// # Parameters
/// - `path`: Destination file to replace.
/// - `bytes`: Complete replacement contents.
/// - `policy`: File posture required by the persistence target.
async fn atomic_replace_side_effect_bytes(
    path: &Path,
    bytes: &[u8],
    policy: PersistenceFilePolicy,
) -> Result<()> {
    let temp_path = persistence_temp_path(path);
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&temp_path)
        .await?;
    let write_result = async {
        file.write_all(bytes).await?;
        file.flush().await?;
        if policy.private_file {
            set_private_persistence_file_permissions(&temp_path).await?;
        }
        if policy.sync_all {
            file.sync_all().await?;
        }
        fs::rename(&temp_path, path).await?;
        if policy.private_file {
            set_private_persistence_file_permissions(path).await?;
        }
        if policy.sync_all {
            sync_persistence_parent(path).await;
        }
        Ok(())
    }
    .await;
    if write_result.is_err() {
        let _ = fs::remove_file(&temp_path).await;
    }
    write_result
}

/// Builds a sibling temporary path used for atomic replacement.
///
/// # Parameters
/// - `path`: Destination file.
fn persistence_temp_path(path: &Path) -> PathBuf {
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or_default();
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("persist");
    path.with_file_name(format!(
        ".{file_name}.mez-tmp-{}-{nonce}",
        std::process::id()
    ))
}

/// Best-effort directory fsync after a successful atomic replacement.
///
/// # Parameters
/// - `path`: File whose parent directory should be synchronized.
async fn sync_persistence_parent(path: &Path) {
    if let Some(parent) = path.parent()
        && let Ok(directory) = fs::File::open(parent).await
    {
        let _ = directory.sync_all().await;
    }
}

/// Maximum audit records accepted between bounded retention scans.
const AUDIT_RETENTION_RECORD_INTERVAL: u64 = 64;
/// Maximum audit payload bytes accepted between bounded retention scans.
const AUDIT_RETENTION_BYTE_INTERVAL: usize = 64 * 1024;
/// Maximum elapsed time between retention scans while audit writes continue.
const AUDIT_RETENTION_TIME_INTERVAL: Duration = Duration::from_secs(30);

/// Cross-drain scheduling state for one audit destination.
#[derive(Debug, Default)]
struct AuditRetentionSchedule {
    /// Policy used by the most recently observed audit append.
    policy: Option<AuditRetentionPolicy>,
    /// Records appended since the most recent successful retention scan.
    pending_records: u64,
    /// Bytes appended since the most recent successful retention scan.
    pending_bytes: usize,
    /// Time at which retention last completed successfully.
    last_enforced: Option<Instant>,
}

impl AuditRetentionSchedule {
    /// Records one durable batch candidate and reports whether retention is due.
    fn observe(&mut self, policy: &AuditRetentionPolicy, records: u64, bytes: usize) -> bool {
        if self.policy.as_ref() != Some(policy) {
            self.policy = Some(policy.clone());
            self.pending_records = 0;
            self.pending_bytes = 0;
            self.last_enforced = None;
        }
        if audit_retention_policy_disabled(policy) {
            return false;
        }

        self.pending_records = self.pending_records.saturating_add(records);
        self.pending_bytes = self.pending_bytes.saturating_add(bytes);
        let record_interval = policy
            .max_records
            .and_then(|limit| u64::try_from(limit).ok())
            .unwrap_or(AUDIT_RETENTION_RECORD_INTERVAL)
            .clamp(1, AUDIT_RETENTION_RECORD_INTERVAL);
        let byte_interval = policy
            .max_bytes
            .and_then(|limit| usize::try_from(limit).ok())
            .unwrap_or(AUDIT_RETENTION_BYTE_INTERVAL)
            .clamp(1, AUDIT_RETENTION_BYTE_INTERVAL);
        self.last_enforced.is_none()
            || self.pending_records >= record_interval
            || self.pending_bytes >= byte_interval
            || self
                .last_enforced
                .is_some_and(|last| last.elapsed() >= AUDIT_RETENTION_TIME_INTERVAL)
    }

    /// Resets pending thresholds after retention completes successfully.
    fn mark_enforced(&mut self) {
        self.pending_records = 0;
        self.pending_bytes = 0;
        self.last_enforced = Some(Instant::now());
    }
}

/// Appends an audit JSONL batch and optionally enforces retention off actor state.
async fn persist_audit_log_side_effect(
    path: PathBuf,
    bytes: &[u8],
    retention: AuditRetentionPolicy,
    enforce_retention: bool,
) -> Result<bool> {
    persist_side_effect_bytes(
        PersistenceTarget::AuditLog,
        path.as_path(),
        bytes,
        PersistenceWriteMode::Append,
    )
    .await?;
    if !enforce_retention || audit_retention_policy_disabled(&retention) {
        return Ok(false);
    }
    retention.enforce_jsonl_async(path.as_path()).await?;
    Ok(true)
}

/// Returns whether an audit retention policy has no active pruning rules.
fn audit_retention_policy_disabled(retention: &AuditRetentionPolicy) -> bool {
    retention.max_age_days.is_none()
        && retention.max_records.is_none()
        && retention.max_bytes.is_none()
}

/// Appends transcript entries through the transcript store's async filesystem API.
#[cfg(test)]
#[cfg(test)]
async fn persist_transcript_entries(
    store: AgentTranscriptStore,
    entries: Vec<TranscriptEntry>,
) -> Result<usize> {
    persist_transcript_entries_with_generation(store, entries, 1).await
}

/// Commits the original batch proposal on the blocking pool. Join uncertainty
/// retains the same batch in its actual claim for journal-qualified recovery.
async fn persist_transcript_batch_with_generation(
    store: AgentTranscriptStore,
    batch: crate::storage::transcript::TranscriptAppendBatch,
    generation: u64,
    reservation: std::sync::Arc<()>,
    receipt: std::sync::Arc<super::actor_types::LiveTranscriptReceipt>,
    no_replay: bool,
) -> std::result::Result<usize, (MezError, TranscriptWriteFailureEvidence)> {
    tokio::task::spawn_blocking(move || {
        let _reservation = reservation;
        let commit =
            || store.commit_selected_ordinary_receipt(&batch, generation, &receipt.selection);
        let first_error = match commit() {
            Ok(bytes) => return Ok(bytes),
            Err(error) => error,
        };
        let first = first_error.ordinary_append_stage();
        let recovered_prior_history = first_error.recovered_prior_history();
        // Only a first-call refusal qualifies here. A retry's overlap mismatch
        // cannot classify what the first call did or why it failed. A completed
        // prior recovery can change RAW or placement before the overlap scan.
        if first == Some(mez_transcript_store::OrdinaryAppendFailureStage::ReceiptAdmission)
            && first_error.is_verified_receipt_overlap_mismatch()
            && !recovered_prior_history
        {
            return Err((
                MezError::from(first_error),
                TranscriptWriteFailureEvidence::VerifiedReceiptOverlapMismatch,
            ));
        }
        if no_replay
            || matches!(
                first_error.kind(),
                mez_transcript_store::TranscriptStoreErrorKind::Conflict
                    | mez_transcript_store::TranscriptStoreErrorKind::InvalidArgs
            )
        {
            return Err((
                MezError::from(first_error),
                TranscriptWriteFailureEvidence::Store {
                    first,
                    retry: None,
                    recovered_prior_history,
                },
            ));
        }
        // Reconcile under the existing original receipt. Keep the first stage:
        // the retry can stop earlier even though the first call changed rows.
        commit().map_err(|error| {
            let retry = Some(error.ordinary_append_stage());
            let recovered_prior_history =
                recovered_prior_history || error.recovered_prior_history();
            (
                MezError::from(error).with_context(format!(
                    "original transcript append failed: {}; same-receipt retry failed",
                    first_error.message()
                )),
                TranscriptWriteFailureEvidence::Store {
                    first,
                    retry,
                    recovered_prior_history,
                },
            )
        })
    })
    .await
    .map_err(|error| {
        (
            MezError::invalid_state(format!("transcript batch worker join failed: {error}")),
            TranscriptWriteFailureEvidence::JoinUncertain,
        )
    })?
}

/// Reconciles one legacy unaccounted fixture with its exact receipt generation.
#[cfg(test)]
async fn persist_transcript_entries_with_generation(
    store: AgentTranscriptStore,
    entries: Vec<TranscriptEntry>,
    generation: u64,
) -> Result<usize> {
    // Journal before the worker touches the archive. A lost worker result can
    // then be reconciled on startup without guessing whether a prefix landed.
    let journal_store = store.clone();
    let journal_entries = entries.clone();
    tokio::task::spawn_blocking(move || {
        journal_store.accept_append_receipt(&journal_entries, generation)
    })
    .await
    .map_err(|error| {
        MezError::invalid_state(format!("transcript receipt worker join failed: {error}"))
    })??;
    let result = match store.append_many_async(&entries).await {
        // A conflicting durable row or invalid batch cannot become valid by
        // replaying the same immutable work. Keep the original diagnostic.
        Err(error)
            if matches!(
                error.kind(),
                mez_transcript_store::TranscriptStoreErrorKind::Conflict
                    | mez_transcript_store::TranscriptStoreErrorKind::InvalidArgs
            ) =>
        {
            Err(error)
        }
        // The first attempt can have committed a prefix (including a row whose
        // metadata update failed). The store reconciles the exact batch under
        // its conversation lock before any retry writes the missing suffix.
        Err(_) => store.append_many_async(&entries).await,
        result => result,
    };
    if result.is_ok() {
        let journal_store = store.clone();
        tokio::task::spawn_blocking(move || {
            journal_store.settle_append_receipt(&entries, generation)
        })
        .await
        .map_err(|error| {
            MezError::invalid_state(format!(
                "transcript receipt settlement worker join failed: {error}"
            ))
        })??;
    }
    result.map_err(MezError::from)
}

/// Refuses the original queued presentation before acquiring any store lease.
/// Retains the exact negative result before the caller releases its witness.
pub(super) fn refuse_quarantined_presentation(
    custody: Option<&super::actor::routes::HistoryWriteCustody>,
    conversation: &str,
    path: &Path,
    attempts: &[u64],
    entries: usize,
) -> Option<PersistenceEvent> {
    let owner = custody.filter(|owner| {
        owner
            .reuse_presentation_refused
            .load(std::sync::atomic::Ordering::Acquire)
    })?;
    let outcome = PersistenceEvent::PresentationFailed {
        conversation_id: conversation.to_owned(),
        path: path.to_owned(),
        attempts: attempts.to_vec(),
        entries,
        stage: crate::runtime::PresentationAppendFailureStage::NotIssued,
        evidence: None,
        error: "presentation not written: original reuse history is quarantined".into(),
    };
    let _ = owner.outcome.set(outcome.clone());
    Some(outcome)
}

/// Persists an immutable active-session metadata snapshot on the blocking pool.
pub(super) async fn persist_agent_session_metadata(
    store: AgentTranscriptStore,
    mezzanine_session_id: String,
    records: Vec<mez_agent::transcript::AgentSessionMetadata>,
    physical: std::sync::Arc<()>,
    custody: Option<std::sync::Arc<super::actor::routes::HistoryWriteCustody>>,
) -> Result<usize> {
    tokio::task::spawn_blocking(move || {
        let _physical = physical;
        match custody.as_ref() {
            Some(custody) if !custody.checkpoint_protected.is_empty() => store
                .save_agent_session_metadata_checkpoint_preserving_history(
                    &mezzanine_session_id,
                    &records,
                    &custody.checkpoint_protected,
                ),
            _ => store.save_agent_session_metadata_checkpoint(&mezzanine_session_id, &records),
        }
    })
    .await
    .map_err(|error| {
        MezError::invalid_state(format!(
            "agent session metadata worker join failed: {error}"
        ))
    })?
    .map_err(MezError::from)
}

/// Executes compression, verification, extraction, and archive deletion on the blocking pool.
async fn persist_session_archive_operation(
    store: AgentTranscriptStore,
    conversation_id: String,
    operation: SessionArchiveOperation,
    physical: std::sync::Arc<()>,
) -> Result<usize> {
    tokio::task::spawn_blocking(move || {
        let _physical = physical;
        match operation {
            SessionArchiveOperation::Archive {
                archived_at_unix_seconds,
            } => store
                .archive_session(&conversation_id, archived_at_unix_seconds)
                .and_then(|info| {
                    usize::try_from(info.compressed_bytes).map_err(|_| {
                        mez_transcript_store::TranscriptStoreError::invalid_state(
                            "session archive size exceeds this platform",
                        )
                    })
                }),
            SessionArchiveOperation::Restore => {
                store.restore_archived_session(&conversation_id).map(|_| 0)
            }
            SessionArchiveOperation::Delete => {
                store.delete_archived_session(&conversation_id).map(|_| 0)
            }
        }
    })
    .await
    .map_err(|error| {
        MezError::invalid_state(format!("session archive worker join failed: {error}"))
    })?
    .map_err(MezError::from)
}

/// Appends one shared prompt-history item through the async transcript store.
async fn persist_prompt_history(
    store: AgentTranscriptStore,
    conversation_id: String,
    prompt: mez_mux::readline::ReadlineHistoryEntry,
) -> Result<usize> {
    let byte_count = prompt.text.len();
    store
        .append_structured_prompt_history_async(&conversation_id, prompt)
        .await
        .map_err(MezError::from)
        .map(|changed| if changed { byte_count } else { 0 })
}

/// Appends one shared command prompt history item through the async transcript
/// store.
async fn persist_command_prompt_history(
    store: AgentTranscriptStore,
    command: mez_mux::readline::ReadlineHistoryEntry,
) -> Result<usize> {
    let byte_count = command.text.len();
    store
        .append_structured_command_prompt_history_async(command)
        .await
        .map_err(MezError::from)
        .map(|changed| if changed { byte_count } else { 0 })
}

/// Rejects symlink destinations for targets that require direct private files.
async fn reject_persistence_file_symlink(path: &Path) -> Result<()> {
    match fs::symlink_metadata(path).await {
        Ok(metadata) if metadata.file_type().is_symlink() => Err(MezError::config(format!(
            "persistence file {} must not be a symlink",
            path.display()
        ))),
        Ok(_) => Ok(()),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error.into()),
    }
}

/// Ensures the destination's parent directory exists without changing permissions.
async fn ensure_persistence_parent(path: &Path) -> Result<()> {
    let Some(parent) = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    else {
        return Ok(());
    };
    ensure_persistence_dir(parent).await
}

/// Ensures a persistence directory exists and is not a symlink.
async fn ensure_persistence_dir(path: &Path) -> Result<()> {
    match fs::symlink_metadata(path).await {
        Ok(metadata) => {
            if metadata.file_type().is_symlink() {
                return Err(MezError::config(format!(
                    "persistence directory {} must not be a symlink",
                    path.display()
                )));
            }
            if !metadata.is_dir() {
                return Err(MezError::config(format!(
                    "persistence path {} exists but is not a directory",
                    path.display()
                )));
            }
            Ok(())
        }
        Err(error) if error.kind() == ErrorKind::NotFound => {
            fs::create_dir_all(path).await?;
            Ok(())
        }
        Err(error) => Err(error.into()),
    }
}

/// Ensures the destination's parent directory exists with private permissions.
async fn ensure_private_persistence_parent(path: &Path) -> Result<()> {
    let Some(parent) = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    else {
        return Ok(());
    };
    ensure_private_persistence_dir(parent).await
}

/// Ensures a persistence directory exists, is not a symlink, and is private.
async fn ensure_private_persistence_dir(path: &Path) -> Result<()> {
    match fs::symlink_metadata(path).await {
        Ok(metadata) => {
            if metadata.file_type().is_symlink() {
                return Err(MezError::config(format!(
                    "persistence directory {} must not be a symlink",
                    path.display()
                )));
            }
            if !metadata.is_dir() {
                return Err(MezError::config(format!(
                    "persistence path {} exists but is not a directory",
                    path.display()
                )));
            }
        }
        Err(error) if error.kind() == ErrorKind::NotFound => {
            fs::create_dir_all(path).await?;
        }
        Err(error) => return Err(error.into()),
    }

    set_private_persistence_dir_permissions(path).await
}

/// Applies private directory permissions for persistence storage.
async fn set_private_persistence_dir_permissions(path: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, std::fs::Permissions::from_mode(0o700)).await?;
    }
    #[cfg(not(unix))]
    {
        let _ = path;
    }
    Ok(())
}

/// Applies private file permissions for persistence storage.
async fn set_private_persistence_file_permissions(path: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).await?;
    }
    #[cfg(not(unix))]
    {
        let _ = path;
    }
    Ok(())
}

/// Runs the execute program hook on async worker operation for this subsystem.
///
/// The function keeps parsing, state changes, and error propagation in
/// the owning module so callers receive typed results instead of relying
/// on duplicated control-flow logic.
async fn execute_program_hook_on_async_worker(
    handle: &AsyncRuntimeSessionHandle,
    plan: &HookExecutionPlan,
    cancellation_turn_id: Option<&str>,
    authorize_launch: impl FnOnce() -> bool,
) -> Result<ProgramHookLaunchOutcome> {
    let cancellation = async {
        let Some(turn_id) = cancellation_turn_id else {
            std::future::pending::<()>().await;
            return;
        };
        loop {
            tokio::time::sleep(Duration::from_millis(25)).await;
            match handle.agent_turn_is_running(turn_id).await {
                Ok(true) => {}
                Ok(false) | Err(_) => return,
            }
        }
    };
    execute_offered_program_hook(plan, cancellation, authorize_launch).await
}

/// Runs the drain due timers operation for this subsystem.
///
/// The function keeps parsing, state changes, and error propagation in
/// the owning module so callers receive typed results instead of relying
/// on duplicated control-flow logic.
fn drain_due_timers(
    active_timers: &mut BTreeMap<RuntimeTimerKey, Instant>,
    now: Instant,
) -> Vec<RuntimeTimerKey> {
    let due = active_timers
        .iter()
        .filter(|(_, deadline)| **deadline <= now)
        .map(|(key, _)| key.clone())
        .collect::<Vec<_>>();
    for key in &due {
        active_timers.remove(key);
    }
    due
}

/// Runs the next timer delay operation for this subsystem.
///
/// The function keeps parsing, state changes, and error propagation in
/// the owning module so callers receive typed results instead of relying
/// on duplicated control-flow logic.
fn next_timer_delay(
    active_timers: &BTreeMap<RuntimeTimerKey, Instant>,
    now: Instant,
) -> Option<Duration> {
    active_timers
        .values()
        .min()
        .map(|deadline| deadline.saturating_duration_since(now))
}

/// Runs the runtime timer now ms operation for this subsystem.
///
/// The function keeps parsing, state changes, and error propagation in
/// the owning module so callers receive typed results instead of relying
/// on duplicated control-flow logic.
fn runtime_timer_now_ms(start: Instant, base_now_ms: u64) -> u64 {
    let elapsed_ms = u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX);
    base_now_ms.saturating_add(elapsed_ms)
}

/// Runs the is terminal runtime lifecycle state operation for this subsystem.
///
/// The function keeps parsing, state changes, and error propagation in
/// the owning module so callers receive typed results instead of relying
/// on duplicated control-flow logic.
fn is_terminal_runtime_lifecycle_state(state: RuntimeLifecycleState) -> bool {
    matches!(
        state,
        RuntimeLifecycleState::Stopping
            | RuntimeLifecycleState::Killed
            | RuntimeLifecycleState::Failed
    )
}

#[cfg(test)]
mod transcript_settlement_tests {
    use super::*;
    use mez_agent::transcript::TranscriptRole;

    /// A rejected receipt-directory boundary must fail before the worker
    /// appends any transcript row, preserving the archive for recovery.
    #[cfg(unix)]
    #[tokio::test]
    async fn queued_transcript_write_rejects_unjournaled_append() {
        use std::os::unix::fs::symlink;

        let root = std::env::temp_dir().join(format!(
            "mez-async-transcript-unjournaled-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let outside = root.with_extension("outside");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        symlink(&outside, root.join(".append-receipts")).unwrap();
        let store = AgentTranscriptStore::new(root.clone());
        let row = TranscriptEntry {
            conversation_id: "unjournaled-test".to_string(),
            sequence: 1,
            created_at_unix_seconds: 1,
            role: TranscriptRole::User,
            turn_id: "turn-1".to_string(),
            agent_id: "agent-%1".to_string(),
            pane_id: "%1".to_string(),
            content: "must not append".to_string(),
        };
        assert!(
            persist_transcript_entries(store.clone(), vec![row.clone()])
                .await
                .is_err()
        );
        assert!(
            !store
                .transcript_path(&row.conversation_id)
                .unwrap()
                .exists()
        );
        assert!(std::fs::read_dir(&outside).unwrap().next().is_none());
        let _ = std::fs::remove_dir_all(root);
        let _ = std::fs::remove_dir_all(outside);
    }

    /// Repeated worker attempts for the same immutable claim keep one durable
    /// recovery receipt; retries cannot multiply replay work.
    #[tokio::test]
    async fn queued_transcript_repeated_failures_reuse_exact_receipt() {
        let root = std::env::temp_dir().join(format!(
            "mez-async-transcript-duplicate-receipts-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let store = AgentTranscriptStore::new(root.clone());
        let row = TranscriptEntry {
            conversation_id: "duplicate-receipts".to_string(),
            sequence: 1,
            created_at_unix_seconds: 1,
            role: TranscriptRole::Assistant,
            turn_id: "turn-1".to_string(),
            agent_id: "agent-%1".to_string(),
            pane_id: "%1".to_string(),
            content: "accepted response".to_string(),
        };
        store.fail_transcript_append_attempts(4);
        for _ in 0..2 {
            assert!(
                persist_transcript_entries(store.clone(), vec![row.clone()])
                    .await
                    .is_err()
            );
        }
        assert_eq!(store.pending_append_receipts().unwrap(), vec![vec![row]]);
        let _ = std::fs::remove_dir_all(root);
    }

    /// Identical batches with different claims retain independent journals
    /// after uncertain failures, rather than aliasing the first worker's receipt.
    #[tokio::test]
    async fn queued_transcript_distinct_failed_claims_keep_distinct_receipts() {
        let root = std::env::temp_dir().join(format!(
            "mez-async-transcript-distinct-claims-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let store = AgentTranscriptStore::new(root.clone());
        let row = TranscriptEntry {
            conversation_id: "distinct-claims".to_string(),
            sequence: 1,
            created_at_unix_seconds: 1,
            role: TranscriptRole::User,
            turn_id: "turn-1".to_string(),
            agent_id: "agent-%1".to_string(),
            pane_id: "%1".to_string(),
            content: "accepted".to_string(),
        };
        store.fail_transcript_append_attempts(4);
        for generation in [1, 2] {
            assert!(
                persist_transcript_entries_with_generation(
                    store.clone(),
                    vec![row.clone()],
                    generation
                )
                .await
                .is_err()
            );
        }
        assert_eq!(
            store.pending_append_receipts().unwrap(),
            vec![vec![row.clone()], vec![row]]
        );
        let _ = std::fs::remove_dir_all(root);
    }

    /// A later identical claim can commit the rows without retiring an earlier
    /// uncertain claim's journal; restart may reconcile that older claim safely.
    #[tokio::test]
    async fn queued_transcript_later_success_preserves_older_uncertain_receipt() {
        let root = std::env::temp_dir().join(format!(
            "mez-async-transcript-mixed-claims-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let store = AgentTranscriptStore::new(root.clone());
        let row = TranscriptEntry {
            conversation_id: "mixed-claims".to_string(),
            sequence: 1,
            created_at_unix_seconds: 1,
            role: TranscriptRole::User,
            turn_id: "turn-1".to_string(),
            agent_id: "agent-%1".to_string(),
            pane_id: "%1".to_string(),
            content: "accepted".to_string(),
        };
        store.fail_transcript_append_attempts(2);
        assert!(
            persist_transcript_entries_with_generation(store.clone(), vec![row.clone()], 1)
                .await
                .is_err()
        );
        persist_transcript_entries_with_generation(store.clone(), vec![row.clone()], 2)
            .await
            .unwrap();
        assert_eq!(
            store.pending_append_receipts().unwrap(),
            vec![vec![row.clone()]]
        );
        AgentTranscriptStore::new(root.clone())
            .recover_append_receipts()
            .unwrap();
        assert_eq!(store.inspect(&row.conversation_id).unwrap(), vec![row]);
        assert!(store.pending_append_receipts().unwrap().is_empty());
        let _ = std::fs::remove_dir_all(root);
    }

    /// A later identical claim has a distinct durable generation; a worker
    /// processing the old claim must not retire the later receipt.
    #[tokio::test]
    async fn queued_transcript_write_preserves_newer_identical_receipt() {
        let root = std::env::temp_dir().join(format!(
            "mez-async-transcript-newer-receipt-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let store = AgentTranscriptStore::new(root.clone());
        let row = TranscriptEntry {
            conversation_id: "newer-receipt".to_string(),
            sequence: 1,
            created_at_unix_seconds: 1,
            role: TranscriptRole::User,
            turn_id: "turn-1".to_string(),
            agent_id: "agent-%1".to_string(),
            pane_id: "%1".to_string(),
            content: "accepted".to_string(),
        };
        store
            .accept_append_receipt(std::slice::from_ref(&row), 2)
            .unwrap();
        persist_transcript_entries_with_generation(store.clone(), vec![row.clone()], 1)
            .await
            .unwrap();
        assert_eq!(
            store.pending_append_receipts().unwrap(),
            vec![vec![row.clone()]]
        );
        store.recover_append_receipts().unwrap();
        assert_eq!(store.inspect(&row.conversation_id).unwrap(), vec![row]);
        let _ = std::fs::remove_dir_all(root);
    }

    /// Two transient precommit failures leave the worker's exact receipt
    /// available for restart recovery without repeating a provider action.
    #[tokio::test]
    async fn queued_transcript_write_retains_receipt_after_exhausted_retries() {
        let root = std::env::temp_dir().join(format!(
            "mez-async-transcript-exhausted-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let store = AgentTranscriptStore::new(root.clone());
        let row = TranscriptEntry {
            conversation_id: "exhausted-test".to_string(),
            sequence: 1,
            created_at_unix_seconds: 1,
            role: TranscriptRole::Assistant,
            turn_id: "turn-1".to_string(),
            agent_id: "agent-%1".to_string(),
            pane_id: "%1".to_string(),
            content: "accepted response".to_string(),
        };
        store.fail_transcript_append_attempts(2);
        assert!(
            persist_transcript_entries(store.clone(), vec![row.clone()])
                .await
                .is_err()
        );
        assert_eq!(
            store.pending_append_receipts().unwrap(),
            vec![vec![row.clone()]]
        );
        let restarted = AgentTranscriptStore::new(root.clone());
        restarted.recover_append_receipts().unwrap();
        assert_eq!(restarted.inspect(&row.conversation_id).unwrap(), vec![row]);
        assert!(restarted.pending_append_receipts().unwrap().is_empty());
        let _ = std::fs::remove_dir_all(root);
    }

    /// A pre-append worker fault may retry the identical batch, but must not
    /// create two records or manufacture a provider failure.
    #[tokio::test]
    async fn queued_transcript_write_retries_proven_precommit_fault_once() {
        let root = std::env::temp_dir().join(format!(
            "mez-async-transcript-precommit-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let store = AgentTranscriptStore::new(root.clone());
        let entry = TranscriptEntry {
            conversation_id: "precommit-test".to_string(),
            sequence: 1,
            created_at_unix_seconds: 1,
            role: TranscriptRole::Assistant,
            turn_id: "turn-1".to_string(),
            agent_id: "agent-%1".to_string(),
            pane_id: "%1".to_string(),
            content: "accepted response".to_string(),
        };
        store.fail_next_transcript_append();
        assert!(
            persist_transcript_entries(store.clone(), vec![entry.clone()])
                .await
                .unwrap()
                > 0
        );
        assert_eq!(store.inspect("precommit-test").unwrap(), vec![entry]);
        let _ = std::fs::remove_dir_all(root);
    }

    /// A worker failure after a durable prefix reconciles the same exact batch
    /// before reporting completion, rather than leaving a gap for later work.
    #[tokio::test]
    async fn queued_transcript_write_recovers_partial_commit() {
        let root = std::env::temp_dir().join(format!(
            "mez-async-transcript-partial-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let store = AgentTranscriptStore::new(root.clone());
        let entries = (1..=2)
            .map(|sequence| TranscriptEntry {
                conversation_id: "partial-test".to_string(),
                sequence,
                created_at_unix_seconds: sequence,
                role: TranscriptRole::Assistant,
                turn_id: "turn-1".to_string(),
                agent_id: "agent-%1".to_string(),
                pane_id: "%1".to_string(),
                content: format!("accepted response {sequence}"),
            })
            .collect::<Vec<_>>();
        store.fail_transcript_append_after_first();
        assert!(
            persist_transcript_entries(store.clone(), entries.clone())
                .await
                .unwrap()
                > 0
        );
        assert_eq!(store.inspect("partial-test").unwrap(), entries);
        let _ = std::fs::remove_dir_all(root);
    }

    /// A worker failure after row sync but before derived metadata publication
    /// must reconcile the exact receipt and repair metadata before completion.
    #[tokio::test]
    async fn queued_transcript_write_repairs_metadata_after_sync_failure() {
        let root = std::env::temp_dir().join(format!(
            "mez-async-transcript-metadata-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let store = AgentTranscriptStore::new(root.clone());
        let row = TranscriptEntry {
            conversation_id: "metadata-test".to_string(),
            sequence: 1,
            created_at_unix_seconds: 1,
            role: TranscriptRole::User,
            turn_id: "turn-1".to_string(),
            agent_id: "agent-%1".to_string(),
            pane_id: "%1".to_string(),
            content: "accepted".to_string(),
        };
        store.fail_transcript_append_before_summary();
        persist_transcript_entries(store.clone(), vec![row.clone()])
            .await
            .unwrap();
        assert_eq!(
            store.inspect(&row.conversation_id).unwrap(),
            vec![row.clone()]
        );
        assert!(store.pending_append_receipts().unwrap().is_empty());
        assert_eq!(
            store
                .summary(&row.conversation_id)
                .unwrap()
                .unwrap()
                .entries,
            1
        );
        let _ = std::fs::remove_dir_all(root);
    }

    /// A durable row with the same sequence but different contents is a
    /// permanent conflict, not an uncertain append prefix to replay.
    #[tokio::test]
    async fn queued_transcript_write_rejects_conflicting_durable_row() {
        let root = std::env::temp_dir().join(format!(
            "mez-async-transcript-conflict-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let store = AgentTranscriptStore::new(root.clone());
        let original = TranscriptEntry {
            conversation_id: "conflict-test".to_string(),
            sequence: 1,
            created_at_unix_seconds: 1,
            role: TranscriptRole::User,
            turn_id: "turn-1".to_string(),
            agent_id: "agent-%1".to_string(),
            pane_id: "%1".to_string(),
            content: "original".to_string(),
        };
        store.append(&original).unwrap();
        let mut conflicting = original.clone();
        conflicting.content = "replacement".to_string();
        let error = persist_transcript_entries(store.clone(), vec![conflicting])
            .await
            .unwrap_err();
        assert_eq!(error.kind(), crate::error::MezErrorKind::Conflict);
        assert_eq!(store.inspect("conflict-test").unwrap(), vec![original]);
        let _ = std::fs::remove_dir_all(root);
    }
}
