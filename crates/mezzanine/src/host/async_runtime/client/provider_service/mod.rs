//! Agent-provider worker scheduling, dispatch execution, recovery, and accounting.
//!
//! Request-local tasks contain provider unwinds while monitors retain exact
//! completion identities, observation delivery and cancellation ownership. Actor
//! ingress and shared monitor failures remain outside those unwind boundaries;
//! request failure never authorizes replay or successful auxiliary publication.

use super::{
    AgentCompactionEvent, AgentId, AgentProviderEvent, AgentRememberEvent, AgentTurnLedger,
    AgentTurnRecord, AgentTurnRunner, AgentTurnState, AsyncAgentProviderPollReport,
    AsyncAgentProviderServiceConfig, AsyncModelProvider, AsyncRuntimeSessionHandle, JoinSet,
    MezError, MezErrorKind, ModelProfile, ModelRequest, ModelResponse, ProviderErrorRetryClass,
    ReqwestProviderHttpTransport, Result, RuntimeAgentCompactionDispatch,
    RuntimeAgentProviderDispatch, RuntimeAgentProviderDispatchProvider,
    RuntimeAgentRememberDispatch, RuntimeApprovedExternalActionDispatch,
    RuntimeApprovedExternalActionOutcome, RuntimeEvent, RuntimeEventBatch, RuntimeLifecycleState,
    RuntimeNativeShellDispatch, RuntimeNativeShellOutcome, RuntimeSideEffect,
    is_terminal_runtime_lifecycle_state, provider_error_retry_class,
    runtime_execute_auto_sizing_with_async_provider, sleep, watch,
};
use crate::integrations::agent::network::execute_planned_network_action;
use crate::integrations::agent::provider::{
    ObservedAsyncModelProvider, PendingProviderWireObservations, ProviderRequestPurpose,
    ProviderWireRequestObservation, ProviderWireRequestObserver,
    STREAMING_SAY_TEXT_CHUNK_LIMIT_BYTES, SharedProviderReportedUsage,
};
use crate::runtime::{
    AgentSessionTitleEvent, AgentSessionTitleOutcome, RuntimeAgentCommandAsyncOutcome,
    RuntimeAgentProviderWorkerOutcome, RuntimeAgentSessionTitleDispatch,
    RuntimeApprovedExternalActionProgress,
};
#[cfg(test)]
use mez_agent::ContextSourceKind;
use std::future::Future;
use std::pin::Pin;
use std::time::{Duration, Instant};

#[cfg_attr(
    not(test),
    allow(dead_code, reason = "production budget activation remains staged")
)]
mod budget_admission;
mod worker_ownership;
#[cfg(test)]
use worker_ownership::record_owned_agent_provider_worker;
use worker_ownership::{
    AgentProviderJoined, AgentProviderWorkerOwners, ProviderCleanupFailures,
    ProviderObservationOwner, ProviderWorkerOwner, finish_provider_service_result,
    retire_agent_provider_workers, spawn_owned_agent_provider_worker,
    spawn_owned_native_agent_worker, take_completed_auxiliary_usage,
    with_reported_auxiliary_failure_usage,
};

#[cfg_attr(
    not(test),
    allow(dead_code, reason = "physical-attempt assembly remains staged")
)]
mod budget_receipts;
mod filesystem_ownership;
mod native_ownership;
use native_ownership::NativeWorkerOwner;
mod producer_join;
use producer_join::{ProviderProducer, ProviderProducerJoin};

mod service_retirement;
pub(in crate::host::async_runtime) use service_retirement::AgentProviderServiceRetirement;
use service_retirement::{AgentProviderWorkRetirement, ProviderServiceState};

mod executor_progress;
use executor_progress::{
    ExecutorProgressFamily, ExecutorProgressFeedback, submit_executor_progress,
};

/// Maximum ordered streaming events buffered between a provider and the actor.
const STREAMING_SAY_PROGRESS_CHANNEL_CAPACITY: usize = 32;
/// Maximum progress events submitted in one actor request after provider completion.
const STREAMING_SAY_COMPLETION_BATCH_LIMIT: usize = 16;
/// Short frame-oriented delay used to collapse bursty source deltas.
const STREAMING_SAY_PROJECTION_DEBOUNCE: Duration = Duration::from_millis(25);
/// Maximum fresh generations rendered while settling a completed provider.
const STREAMING_SAY_PROJECTION_SETTLE_LIMIT: usize = 3;
/// Maximum time one accepted deferred command may remain worker-owned.
const DEFERRED_AGENT_COMMAND_DEADLINE: Duration = Duration::from_secs(120);

/// Keeps a nested async task owned on cancellation, channel errors and panic.
/// Dropping a JoinHandle detaches its task; this guard instead requests abort.
struct AbortProviderWorkerOnDrop(tokio::task::AbortHandle);

/// Starts request-local auxiliary work behind an unwind boundary while retaining
/// cancellation ownership in its monitor. Construction runs inside the child as
/// well as polling, so either failure becomes an observed `JoinError`. Actor I/O
/// and shared monitor state remain outside this boundary and retain fatal errors.
fn spawn_auxiliary_provider_worker<Factory, WorkerFuture, Output>(
    factory: Factory,
) -> (tokio::task::JoinHandle<Output>, AbortProviderWorkerOnDrop)
where
    Factory: FnOnce() -> WorkerFuture + Send + 'static,
    WorkerFuture: Future<Output = Output> + Send + 'static,
    Output: Send + 'static,
{
    let worker = tokio::spawn(async move { factory().await });
    let owner = AbortProviderWorkerOnDrop(worker.abort_handle());
    (worker, owner)
}

/// Classifies a failed join without copying its arbitrary panic payload or task
/// debug representation into actor events. The ordinary panic hook is unchanged.
fn provider_worker_join_failure(error: &tokio::task::JoinError) -> &'static str {
    if error.is_panic() {
        "provider worker join failed: panic"
    } else if error.is_cancelled() {
        "provider worker join failed: cancelled"
    } else {
        "provider worker join failed: unknown"
    }
}

/// Bounds native join failures without copying arbitrary panic payloads.
/// A cancellation category alone is not a native child retirement receipt.
fn native_worker_join_failure(error: &tokio::task::JoinError) -> &'static str {
    if error.is_panic() {
        "native shell worker join failed: panic"
    } else if error.is_cancelled() {
        "native shell worker join failed: cancelled"
    } else {
        "native shell worker join failed: unknown"
    }
}

/// Service-owned expense evidence surviving monitor abort or early failure.
/// Producer destruction is acknowledged before the ordinary wire journal is
/// drained; this owner never sends provider requests or authorizes output.
#[derive(Clone)]
struct ProviderObservationDrain {
    abort: tokio::task::AbortHandle,
    completed: ProviderProducerCompletion,
    pending: PendingProviderWireObservations,
    /// Auxiliary reported expense independent of wire-channel acknowledgment.
    reported: Option<SharedProviderReportedUsage>,
}

/// Shared destruction notice, actual task join and first flush failure. Real
/// monitors attach the original producer join; a notice alone is not proof of
/// retirement. Even that task join does not attest a physical exchange's remote
/// completion. Borrow original handles across awaits so cancellation cannot
/// detach the producer or remove the supervisor's journal/error custody.
#[derive(Clone)]
struct ProviderProducerCompletion(
    std::sync::Arc<tokio::sync::Mutex<Option<tokio::sync::oneshot::Receiver<()>>>>,
    std::sync::Arc<std::sync::Mutex<Option<MezError>>>,
    Option<std::sync::Arc<dyn ProviderProducerJoin>>,
);

impl From<tokio::sync::oneshot::Receiver<()>> for ProviderProducerCompletion {
    fn from(receiver: tokio::sync::oneshot::Receiver<()>) -> Self {
        Self(
            std::sync::Arc::new(tokio::sync::Mutex::new(Some(receiver))),
            Default::default(),
            None,
        )
    }
}

impl ProviderProducerCompletion {
    fn with_join(mut self, producer: std::sync::Arc<dyn ProviderProducerJoin>) -> Self {
        self.2 = Some(producer);
        self
    }

    /// A known flush refusal must survive cancellation of later actor settlement.
    fn retain_failure(&self, result: &Result<()>) {
        if let Err(error) = result {
            self.1
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .get_or_insert_with(|| error.clone());
        }
    }

    fn failure(&self) -> Option<MezError> {
        self.1
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }

    async fn observe(&self) {
        if let Some(producer) = &self.2 {
            producer.observe().await;
        }
        let mut original = self.0.lock().await;
        if let Some(receiver) = original.as_mut() {
            let _ = receiver.await;
            *original = None;
        }
    }

    fn same_source(&self, other: &Self) -> bool {
        std::sync::Arc::ptr_eq(&self.0, &other.0)
    }
}

/// Retained cleanup owners for the currently active inference monitors.
type ProviderObservationDrains = std::sync::Arc<
    std::sync::Mutex<
        std::collections::BTreeMap<ProviderObservationOwner, ProviderObservationDrain>,
    >,
>;

/// Acknowledges producer destruction, including cancellation before completion.
struct ProviderCompletionOnDrop(Option<tokio::sync::oneshot::Sender<()>>);
impl Drop for ProviderCompletionOnDrop {
    fn drop(&mut self) {
        if let Some(sender) = self.0.take() {
            let _ = sender.send(());
        }
    }
}

impl Drop for AbortProviderWorkerOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Reports whether one provider event changes visible projection inputs.
fn streaming_presentation_event_changes_projection(event: &mez_agent::StreamingSayEvent) -> bool {
    match event {
        mez_agent::StreamingSayEvent::RationaleTextDelta { text }
        | mez_agent::StreamingSayEvent::TextDelta { text, .. }
        | mez_agent::StreamingSayEvent::MessagePayloadDelta { text, .. }
        | mez_agent::StreamingSayEvent::ShellCommandTextDelta { text, .. }
        | mez_agent::StreamingSayEvent::ShellCommandSummaryTextDelta { text, .. } => {
            !text.is_empty()
        }
        // A closed field may release a later buffered action without adding
        // source characters to the component that just closed.
        mez_agent::StreamingSayEvent::TextComplete { .. }
        | mez_agent::StreamingSayEvent::MessagePayloadComplete { .. }
        | mez_agent::StreamingSayEvent::ShellCommandTextComplete { .. }
        | mez_agent::StreamingSayEvent::ShellCommandSummaryTextComplete { .. }
        | mez_agent::StreamingSayEvent::RationaleTextComplete => true,
        mez_agent::StreamingSayEvent::ResponseStarted { .. }
        | mez_agent::StreamingSayEvent::ResponseRejected { .. }
        | mez_agent::StreamingSayEvent::Started { .. }
        | mez_agent::StreamingSayEvent::RationaleStarted
        | mez_agent::StreamingSayEvent::ShellCommandStarted { .. }
        | mez_agent::StreamingSayEvent::ShellCommandSummaryStarted { .. }
        | mez_agent::StreamingSayEvent::MessageStarted { .. }
        | mez_agent::StreamingSayEvent::ActionHeader { .. } => false,
        mez_agent::StreamingSayEvent::ActionComplete { .. } => true,
    }
}

/// Appends one progress event while preserving lifecycle barriers.
fn push_coalesced_streaming_say_event(
    events: &mut Vec<mez_agent::StreamingSayEvent>,
    event: mez_agent::StreamingSayEvent,
) {
    match event {
        mez_agent::StreamingSayEvent::ResponseStarted { response_index } => {
            events.push(mez_agent::StreamingSayEvent::ResponseStarted { response_index });
        }
        mez_agent::StreamingSayEvent::ResponseRejected { response_index } => {
            events.push(mez_agent::StreamingSayEvent::ResponseRejected { response_index });
        }
        mez_agent::StreamingSayEvent::RationaleTextDelta { text } => {
            if let Some(mez_agent::StreamingSayEvent::RationaleTextDelta {
                text: previous_text,
            }) = events.last_mut()
                && previous_text.len().saturating_add(text.len())
                    <= STREAMING_SAY_TEXT_CHUNK_LIMIT_BYTES
            {
                previous_text.push_str(&text);
                return;
            }
            events.push(mez_agent::StreamingSayEvent::RationaleTextDelta { text });
        }
        mez_agent::StreamingSayEvent::TextDelta { action_index, text } => {
            if let Some(mez_agent::StreamingSayEvent::TextDelta {
                action_index: previous_action_index,
                text: previous_text,
            }) = events.last_mut()
                && *previous_action_index == action_index
                && previous_text.len().saturating_add(text.len())
                    <= STREAMING_SAY_TEXT_CHUNK_LIMIT_BYTES
            {
                previous_text.push_str(&text);
                return;
            }
            events.push(mez_agent::StreamingSayEvent::TextDelta { action_index, text });
        }
        mez_agent::StreamingSayEvent::MessagePayloadDelta { action_index, text } => {
            if let Some(mez_agent::StreamingSayEvent::MessagePayloadDelta {
                action_index: previous_action_index,
                text: previous_text,
            }) = events.last_mut()
                && *previous_action_index == action_index
                && previous_text.len().saturating_add(text.len())
                    <= STREAMING_SAY_TEXT_CHUNK_LIMIT_BYTES
            {
                previous_text.push_str(&text);
                return;
            }
            events.push(mez_agent::StreamingSayEvent::MessagePayloadDelta { action_index, text });
        }
        mez_agent::StreamingSayEvent::ShellCommandTextDelta { action_index, text } => {
            if let Some(mez_agent::StreamingSayEvent::ShellCommandTextDelta {
                action_index: previous_action_index,
                text: previous_text,
            }) = events.last_mut()
                && *previous_action_index == action_index
                && previous_text.len().saturating_add(text.len())
                    <= STREAMING_SAY_TEXT_CHUNK_LIMIT_BYTES
            {
                previous_text.push_str(&text);
                return;
            }
            events.push(mez_agent::StreamingSayEvent::ShellCommandTextDelta { action_index, text });
        }
        mez_agent::StreamingSayEvent::ShellCommandSummaryTextDelta { action_index, text } => {
            if let Some(mez_agent::StreamingSayEvent::ShellCommandSummaryTextDelta {
                action_index: previous_action_index,
                text: previous_text,
            }) = events.last_mut()
                && *previous_action_index == action_index
                && previous_text.len().saturating_add(text.len())
                    <= STREAMING_SAY_TEXT_CHUNK_LIMIT_BYTES
            {
                previous_text.push_str(&text);
                return;
            }
            events.push(mez_agent::StreamingSayEvent::ShellCommandSummaryTextDelta {
                action_index,
                text,
            });
        }
        event => events.push(event),
    }
}

/// Converts coalesced provider progress into one bounded actor event batch.
fn streaming_say_runtime_event_batch(
    agent_id: &AgentId,
    turn_id: &str,
    pane_id: &str,
    claim_generation: u64,
    events: Vec<mez_agent::StreamingSayEvent>,
) -> RuntimeEventBatch {
    let mut batch = RuntimeEventBatch::new();
    for event in events {
        batch.push(RuntimeEvent::AgentProvider(
            AgentProviderEvent::StreamingSay {
                agent_id: agent_id.clone(),
                turn_id: turn_id.to_string(),
                pane_id: pane_id.to_string(),
                claim_generation,
                event,
            },
        ));
    }
    batch
}

/// Submits one coalesced progress segment through the production actor ingress.
/// Keeping this seam explicit permits offline pressure qualification without
/// substituting a private presenter, provider outcome, or queue implementation.
async fn relay_agent_streaming_progress(
    handle: &AsyncRuntimeSessionHandle,
    agent_id: &AgentId,
    turn_id: &str,
    pane_id: &str,
    claim_generation: u64,
    events: Vec<mez_agent::StreamingSayEvent>,
) -> Result<Option<crate::runtime::RuntimeEventIngressReport>> {
    let batch =
        streaming_say_runtime_event_batch(agent_id, turn_id, pane_id, claim_generation, events);
    handle.submit_optional_provider_progress(batch).await
}

/// Outcome of one latest-generation projection attempt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StreamingSayProjectionAttempt {
    /// Actor state was already current or no longer owned by this turn.
    NoWork,
    /// One generation was captured, whether it published or became stale.
    Rendered,
}

/// Renders and conditionally publishes the newest cumulative source generation.
///
/// Rendering and terminal parsing run on the blocking pool. Actor calls only
/// capture immutable source and atomically install a fully built generation.
async fn project_latest_streaming_say_generation(
    handle: AsyncRuntimeSessionHandle,
    pane_id: String,
    turn_id: String,
    debounce: bool,
) -> StreamingSayProjectionAttempt {
    if debounce {
        sleep(STREAMING_SAY_PROJECTION_DEBOUNCE).await;
    }
    let work = match handle
        .take_streaming_say_projection_work(pane_id, turn_id)
        .await
    {
        Ok(Some(work)) => work,
        Ok(None) | Err(_) => return StreamingSayProjectionAttempt::NoWork,
    };
    let projection = tokio::task::spawn_blocking(move || {
        crate::runtime::RuntimeSessionService::build_agent_streaming_say_projection(work)
    })
    .await;
    if let Ok(Ok(projection)) = projection {
        let _ = handle.apply_streaming_say_projection(projection).await;
    }
    StreamingSayProjectionAttempt::Rendered
}

/// Starts one pane-local projection worker when no generation is in flight.
fn spawn_streaming_say_projection_worker(
    workers: &mut JoinSet<StreamingSayProjectionAttempt>,
    handle: &AsyncRuntimeSessionHandle,
    pane_id: &str,
    turn_id: &str,
) {
    workers.spawn(project_latest_streaming_say_generation(
        handle.clone(),
        pane_id.to_string(),
        turn_id.to_string(),
        true,
    ));
}

/// Runs a standalone provider driver through request retirement. Invalid
/// configuration, shared worker/actor failures and cleanup errors propagate;
/// the stop predicate receives poll count and current lifecycle state. Product
/// supervision uses the builder's independently retained driver handle so an
/// abortable wrapper cannot interrupt this function's cleanup.
#[cfg(test)]
pub async fn run_async_agent_provider_service<F>(
    handle: &AsyncRuntimeSessionHandle,
    config: AsyncAgentProviderServiceConfig,
    should_stop: F,
) -> Result<AsyncAgentProviderPollReport>
where
    F: FnMut(u64, RuntimeLifecycleState) -> bool,
{
    let retirement = AgentProviderWorkRetirement::new(handle.clone());
    run_async_agent_provider_service_owned(handle, config, should_stop, retirement).await
}

/// Drives work under one per-service custody borrow, without locking the actor
/// or serializing request workers. Supervised adapters retain and join this
/// actual driver outside their wrapper, preserving cleanup across wrapper abort;
/// retained state permits remaining-worker retirement if the driver panics.
pub(in crate::host::async_runtime) async fn run_async_agent_provider_service_owned<F>(
    handle: &AsyncRuntimeSessionHandle,
    config: AsyncAgentProviderServiceConfig,
    mut should_stop: F,
    retirement: AgentProviderWorkRetirement,
) -> Result<AsyncAgentProviderPollReport>
where
    F: FnMut(u64, RuntimeLifecycleState) -> bool,
{
    config.validate()?;
    let mut lifecycle = handle.lifecycle_state_watcher();
    let mut side_effect_watcher = handle.side_effect_delivery_watcher();
    let mut state = retirement.state.lock().await;
    let ProviderServiceState {
        workers,
        owners,
        drains,
        budget_activity,
        service_failure,
        cleanup_failures,
        #[cfg(test)]
        seeded_workers_reaped,
        #[cfg(test)]
        seeded_native,
    } = &mut *state;
    // Recovery does not depend on the publisher's notice or provider queue space.
    let activity_interval = Duration::from_millis(250);
    let activity_enabled = handle.budget_activity_maintenance_enabled;
    let idle_interval = if activity_enabled {
        config.idle_interval.min(activity_interval)
    } else {
        config.idle_interval
    };
    let mut next_activity = Instant::now() + activity_interval;
    let mut report = AsyncAgentProviderPollReport {
        polls: 0,
        executions: 0,
        idle_polls: 0,
        terminal_state: *lifecycle.borrow(),
    };

    let mut result = async {
        filesystem_ownership::recover_filesystem_workers(handle, workers, owners, drains).await?;
        loop {
            let state = *lifecycle.borrow();
            report.terminal_state = state;
            drain_completed_agent_provider_workers(workers, handle, &mut report, owners, drains)
                .await?;
            #[cfg(test)]
            if seeded_native.as_ref().map_or_else(
                || workers.is_empty() && owners.is_empty(),
                |id| !owners.contains_key(id),
            ) && let Some(reaped) = seeded_workers_reaped.take()
            {
                let _ = reaped.send(());
            }
            if retirement.stopping() || should_stop(report.polls, state) {
                return Ok(report);
            }

            if budget_activity
                .as_ref()
                .is_some_and(|task| task.is_finished())
            {
                service_retirement::join_budget_activity(budget_activity).await?;
                next_activity = Instant::now() + activity_interval;
            }
            if activity_enabled && budget_activity.is_none() && Instant::now() >= next_activity {
                let handle = handle.clone();
                *budget_activity = Some(tokio::spawn(async move {
                    handle.refresh_held_provider_budget_activity().await
                }));
            }

            let dispatches = handle
                .drain_provider_driver_dispatches(config.max_tasks_per_poll)
                .await
                .map_err(|error| error.with_context("provider dispatch drain"))?;
            if dispatches.is_empty() {
                match handle
                    .queue_provider_poll_timer_if_needed(
                        report.polls.saturating_add(1),
                        config.provider_poll_fallback_delay_ms(),
                    )
                    .await
                {
                    Ok(_queued) => {}
                    // The optional fallback poll is schedule-only work. When
                    // unrelated effects transiently fill the bounded queue, a
                    // pre-application rejection must not fail the provider
                    // service: the idle wakeup below retries scheduling without
                    // starting a duplicate provider request.
                    Err(error)
                        if crate::host::async_runtime::error_is_retryable_side_effect_capacity(
                            &error,
                        ) => {}
                    Err(error) => return Err(error),
                }
            }
            if dispatches.is_empty() {
                report.idle_polls = report.idle_polls.saturating_add(1);
                report.polls = report.polls.saturating_add(1);
                if should_stop(report.polls, state) {
                    return Ok(report);
                }
                if let Some(joined) = wait_for_agent_provider_worker_wakeup(
                    handle,
                    workers,
                    &mut lifecycle,
                    &mut side_effect_watcher,
                    idle_interval,
                )
                .await
                {
                    worker_ownership::record_agent_provider_driver_join(
                        joined,
                        handle,
                        &mut report,
                        owners,
                        drains,
                        workers,
                    )
                    .await?;
                }
            } else {
                dispatch_agent_provider_side_effects(handle, dispatches, workers, drains, owners)
                    .await?;
                drain_completed_agent_provider_workers(
                    workers,
                    handle,
                    &mut report,
                    owners,
                    drains,
                )
                .await?;
                report.polls = report.polls.saturating_add(1);
            }
        }
    }
    .await;
    if let Err(error) = &result {
        *service_failure = Some(error.clone());
    }
    let (workers, budget) = tokio::join!(
        retire_agent_provider_workers(workers, handle, drains, owners, cleanup_failures),
        service_retirement::join_budget_activity(budget_activity),
    );
    let cleanup = finish_provider_service_result(workers, budget).map(|executions| {
        if let Ok(report) = &mut result {
            report.executions = report.executions.saturating_add(executions);
        }
    });
    let result = finish_provider_service_result(result, cleanup);
    // The returned result now owns the error; no await can lose it between
    // this transfer and the wrapper's observed completion.
    if drains
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .is_empty()
    {
        *service_failure = None;
        *cleanup_failures = ProviderCleanupFailures::default();
    }
    result
}

/// Runs deferred interactive commands on a dedicated, bounded worker lane.
///
/// Commands are intentionally claimed separately from provider work. One command
/// remains in flight at a time, preserving the pane-owned command lifecycle while
/// ensuring a stalled provider request cannot delay a queued command claim.
#[cfg(test)]
pub async fn run_async_agent_command_service<F>(
    handle: &AsyncRuntimeSessionHandle,
    config: AsyncAgentProviderServiceConfig,
    should_stop: F,
) -> Result<u64>
where
    F: FnMut(u64, RuntimeLifecycleState) -> bool,
{
    run_async_agent_command_service_owned(handle, config, should_stop, Default::default()).await
}

/// Runs command work with a fork owner retained separately by the supervisor.
/// Every normal/error exit cancels and drains fork jobs before returning.
pub(in crate::host::async_runtime) async fn run_async_agent_command_service_owned<F>(
    handle: &AsyncRuntimeSessionHandle,
    config: AsyncAgentProviderServiceConfig,
    mut should_stop: F,
    retirement: super::SavedForkServiceRetirement,
) -> Result<u64>
where
    F: FnMut(u64, RuntimeLifecycleState) -> bool,
{
    config.validate()?;
    let mut lifecycle = handle.lifecycle_state_watcher();
    let mut side_effect_watcher = handle.side_effect_delivery_watcher();
    let mut workers = JoinSet::new();
    // Unlike read-only commands, forks can own durable state before adoption.
    // Keep their wrappers observed on stop until the blocking owner retires.
    let mut polls = 0u64;
    let mut executions = 0u64;

    let result = async {
    loop {
        let state = *lifecycle.borrow();
        while let Some(joined) = workers.try_join_next() {
            joined.map_err(|error| {
                MezError::invalid_state(format!("async agent command worker task failed: {error}"))
            })??;
            executions = executions.saturating_add(1);
        }
        executions = executions.saturating_add(retirement.drain_completed()?);
        if retirement.shutdown.load(std::sync::atomic::Ordering::Acquire)
            || should_stop(polls, state) {
            return Ok(executions);
        }

        while workers.len() + retirement.len()? < config.max_tasks_per_poll {
            let dispatches = handle.drain_agent_command_dispatch_side_effects(1).await?;
            if let Some(dispatch) = dispatches.into_iter().next() {
                if matches!(&dispatch, RuntimeSideEffect::DispatchAgentCommand { command, .. } if command == "fork")
                {
                    retirement.spawn(execute_deferred_agent_command(
                        handle.clone(),
                        dispatch,
                            Some(retirement.clone()),
                    ))?;
                } else {
                    workers.spawn(execute_deferred_agent_command(
                        handle.clone(),
                        dispatch,
                        None,
                    ));
                }
                polls = polls.saturating_add(1);
            } else {
                break;
            }
        }

        polls = polls.saturating_add(1);
        tokio::select! {
            joined = workers.join_next(), if !workers.is_empty() => {
                if let Some(joined) = joined {
                    joined.map_err(|error| {
                        MezError::invalid_state(format!("async agent command worker task failed: {error}"))
                    })??;
                    executions = executions.saturating_add(1);
                }
            }
            changed = side_effect_watcher.changed() => {
                let _ = changed;
            }
            changed = lifecycle.changed() => {
                let _ = changed;
            }
            _ = sleep(config.idle_interval) => {}
        }
    }
    }.await;
    if let Err(error) = &result {
        retirement.remember_service_failure(error)?;
    }
    retirement.request_stop();
    workers.abort_all();
    while workers.join_next().await.is_some() {}
    let retired = retirement.retire_in_service().await;
    match (result, retired) {
        (Ok(completed), Ok(retired)) => Ok(completed.saturating_add(retired)),
        (Err(primary), Err(retirement)) => Err(MezError::new(
            primary.kind(),
            format!("{primary}; saved fork retirement also failed: {retirement}"),
        )),
        (Err(error), _) | (_, Err(error)) => Err(error),
    }
}

/// Claims and executes one deferred interactive command outside actor ownership.
async fn execute_deferred_agent_command(
    handle: AsyncRuntimeSessionHandle,
    dispatch: RuntimeSideEffect,
    fork_owner: Option<super::SavedForkServiceRetirement>,
) -> Result<()> {
    let RuntimeSideEffect::DispatchAgentCommand {
        primary_client_id,
        pane_id,
        conversation_id,
        command,
        input,
        claim_generation,
    } = dispatch
    else {
        return Err(MezError::invalid_state(
            "command worker received a non-command side effect",
        ));
    };
    let is_fork = command == "fork";
    let claim = handle.claim_agent_command_work(
        primary_client_id,
        pane_id,
        command,
        input,
        claim_generation,
        conversation_id,
    );
    let claimed = if is_fork {
        tokio::time::timeout(DEFERRED_AGENT_COMMAND_DEADLINE, claim)
            .await
            .map_err(|_| MezError::invalid_state("saved fork command claim deadline exceeded"))??
    } else {
        claim.await?
    };
    let Some(mut work) = claimed else {
        return Ok(());
    };
    #[cfg(test)]
    let publication_gate = fork_owner
        .as_ref()
        .and_then(|owner| owner.take_publication_gate_for_tests());
    #[cfg(test)]
    let deadline_probe = fork_owner
        .as_ref()
        .and_then(|owner| owner.take_deadline_probe_for_tests());
    if let (Some(owner), crate::runtime::RuntimeAgentCommandPrepared::SavedFork(fork)) =
        (fork_owner, &mut work.prepared)
    {
        fork.supervisor_cancelled = Some(owner.shutdown.clone());
    }
    #[cfg(test)]
    if let (Some(started), Some(release)) = (
        work.deferred_agent_command_started.as_ref(),
        work.deferred_agent_command_release.as_ref(),
    ) {
        started.notify_one();
        release.notified().await;
    }
    let execution_work = work.clone();
    let command = work.command.clone();
    /// Cancels only fork storage acquisition if its async supervisor is dropped.
    /// This performs no I/O and never launches an unobserved cleanup task.
    struct ForkCancellation(Option<std::sync::Arc<std::sync::atomic::AtomicBool>>);
    impl Drop for ForkCancellation {
        /// Requests retirement; the blocking owner keeps any publication receipt.
        fn drop(&mut self) {
            if let Some(flag) = &self.0 {
                flag.store(true, std::sync::atomic::Ordering::Release);
            }
        }
    }
    let mut cancellation = ForkCancellation(match &work.prepared {
        crate::runtime::RuntimeAgentCommandPrepared::SavedFork(fork) => {
            Some(fork.cancelled.clone())
        }
        _ => None,
    });
    // A fork has a durable result before actor adoption. Keep its sole cleanup
    // owner inside this blocking task across the actor round trip, including
    // deadline/cancellation paths. No Drop
    // task or actor filesystem deletion may guess whether adoption succeeded.
    let adoption_handle = handle.clone();
    let adoption_runtime = tokio::runtime::Handle::current();
    #[cfg(test)]
    let blocking_probe = deadline_probe.clone();
    let mut execution = tokio::task::spawn_blocking(move || {
        // The second source/fork probe proves the blocking owner actually started,
        // not merely that its async wrapper passed command claim.
        #[cfg(test)]
        if matches!(execution_work.command.as_str(), "fork" | "loop")
            && let Some(started) = &execution_work.deferred_agent_command_started
        {
            started.notify_one();
        }
        let outcome =
            crate::runtime::RuntimeSessionService::execute_deferred_agent_command(&execution_work);
        #[cfg(test)]
        if let Some(probe) = &blocking_probe {
            probe.acquisition_cancelled.store(
                matches!(&outcome, RuntimeAgentCommandAsyncOutcome::Failed { message, kind: MezErrorKind::InvalidState }
                    if message == "saved fork worker cancelled before publication"),
                std::sync::atomic::Ordering::Release,
            );
        }
        let outcome = if let crate::runtime::RuntimeAgentCommandAsyncOutcome::SavedFork(read) =
            outcome
        {
            #[cfg(test)]
            if let Some((published, release)) = publication_gate {
                published.notify_one();
                adoption_runtime.block_on(release.notified());
            }
            let reply = adoption_runtime.block_on(async {
                tokio::time::timeout(
                    DEFERRED_AGENT_COMMAND_DEADLINE,
                    adoption_handle.complete_agent_command_work(
                        execution_work.clone(),
                        crate::runtime::RuntimeAgentCommandAsyncOutcome::SavedFork(read.clone()),
                    ),
                )
                .await
                .unwrap_or_else(|_| {
                    Err(MezError::invalid_state(
                        "saved fork actor adoption reply deadline exceeded",
                    ))
                })
            });
            crate::runtime::RuntimeSessionService::finish_saved_fork_worker(&read, reply)
        } else {
            outcome
        };
        if execution_work.command == "fork"
            && let crate::runtime::RuntimeAgentCommandAsyncOutcome::Failed { message, .. } =
                &outcome
        {
            // A stale display claim may discard the final response. Keep
            // setup/secondary-cleanup evidence observable independently.
            eprintln!("mezzanine saved fork worker: {message}");
        }
        let outcome = crate::runtime::RuntimeSessionService::project_deferred_agent_command_outcome(
            &execution_work,
            outcome,
        );
        #[cfg(test)]
        if let Some((blocking_done, _)) = &execution_work.deferred_agent_command_completion {
            blocking_done.notify_one();
        }
        #[cfg(test)]
        if let Some(probe) = blocking_probe {
            probe.blocking_done.notify_one();
            adoption_runtime.block_on(probe.release_blocking.notified());
        }
        outcome.unwrap_or_else(
            |error| crate::runtime::RuntimeAgentCommandAsyncOutcome::Failed {
                message: error.message().to_string(),
                kind: error.kind(),
            },
        )
    });
    let outcome = if let Some(cancelled) = &cancellation.0 {
        let duration = DEFERRED_AGENT_COMMAND_DEADLINE;
        // The fixture freezes this clock before dispatch; Timeout samples the
        // same instant synchronously in its constructor below.
        #[cfg(test)]
        let armed_at = tokio::time::Instant::now();
        let timeout = tokio::time::timeout(duration, &mut execution);
        #[cfg(test)]
        let timeout = async {
            let mut timeout = std::pin::pin!(timeout);
            let mut observer = deadline_probe.as_ref();
            std::future::poll_fn(|cx| {
                use std::sync::atomic::Ordering;

                if let Some(probe) = &deadline_probe {
                    probe.repoll.register(cx.waker());
                }
                let result = std::future::Future::poll(timeout.as_mut(), cx);
                if result.is_pending()
                    && let Some(probe) = &deadline_probe
                    && probe.repoll_requested.swap(false, Ordering::AcqRel)
                {
                    probe.still_pending.notify_one();
                }
                if result.is_pending()
                    && let Some(probe) = observer.take()
                {
                    *probe.registration.lock().unwrap() =
                        Some(super::saved_fork_retirement::ForkDeadlineRegistration {
                            armed_at,
                            deadline: armed_at + duration,
                            cancelled: cancelled.clone(),
                        });
                    probe.registered.notify_one();
                }
                result
            })
            .await
        };
        match timeout.await {
            Ok(Ok(outcome)) => outcome,
            Ok(Err(error)) => RuntimeAgentCommandAsyncOutcome::Failed {
                message: format!(
                    "saved fork worker join failed; any uncertain target retained: {error}"
                ),
                kind: MezErrorKind::InvalidState,
            },
            Err(_) => {
                cancelled.store(true, std::sync::atomic::Ordering::Release);
                let settlement = tokio::time::timeout(
                    DEFERRED_AGENT_COMMAND_DEADLINE,
                    handle.complete_agent_command_work(
                        work.clone(),
                        RuntimeAgentCommandAsyncOutcome::Failed {
                            message: format!(
                                "deferred command `{command}` exceeded its {} ms deadline",
                                DEFERRED_AGENT_COMMAND_DEADLINE.as_millis()
                            ),
                            kind: MezErrorKind::InvalidState,
                        },
                    ),
                )
                .await
                .map_err(|_| {
                    MezError::invalid_state("saved fork timeout settlement reply unavailable")
                });
                #[cfg(test)]
                if matches!(&settlement, Ok(Ok(true)))
                    && let Some(probe) = &deadline_probe
                {
                    probe.settled.notify_one();
                }
                // Keep the command concurrency slot until its real owner has
                // retired. Cancellation interrupts flock acquisition; an actor
                // reply has the same finite bound, never an indefinite block_on.
                execution.await.map_err(|error| {
                    MezError::invalid_state(format!("saved fork retirement join failed: {error}",))
                })?;
                #[cfg(test)]
                if let Some(probe) = &deadline_probe {
                    probe
                        .joined
                        .store(true, std::sync::atomic::Ordering::Release);
                }
                settlement??;
                cancellation.0.take();
                return Ok(());
            }
        }
    } else {
        bounded_deferred_agent_command_outcome(DEFERRED_AGENT_COMMAND_DEADLINE, &command, execution)
            .await
    };
    #[cfg(test)]
    let completion = work.deferred_agent_command_completion.clone();
    // Reuse the explicit command probe for a second, post-preparation resume
    // gate. Resize/cancel tests must invalidate an actual completed projection,
    // not race a blocking read or infer readiness from elapsed time.
    #[cfg(test)]
    if work.command == "resume"
        && completion.is_some()
        && let (Some(started), Some(release)) = (
            work.deferred_agent_command_started.as_ref(),
            work.deferred_agent_command_release.as_ref(),
        )
    {
        started.notify_one();
        release.notified().await;
    }
    let settlement = handle.complete_agent_command_work(work, outcome);
    if is_fork {
        tokio::time::timeout(DEFERRED_AGENT_COMMAND_DEADLINE, settlement)
            .await
            .map_err(|_| {
                MezError::invalid_state(
                    "saved fork final settlement reply unavailable; target retained",
                )
            })??;
    } else {
        settlement.await?;
    }
    cancellation.0.take();
    #[cfg(test)]
    if let Some((_, settled)) = completion {
        settled.notify_one();
    }
    Ok(())
}

type AsyncAgentProviderWorkerResult = Option<(RuntimeEvent, bool)>;

/// Monotonic timing state for one provider worker execution.
struct ProviderLatencyTracker {
    /// Time at which provider-owned execution began.
    started_at: Instant,
    /// Time at which the most recent streaming progress chunk arrived.
    last_progress_at: Option<Instant>,
}

impl ProviderLatencyTracker {
    /// Starts one provider latency timeline at the supplied monotonic instant.
    fn new(started_at: Instant) -> Self {
        Self {
            started_at,
            last_progress_at: None,
        }
    }

    /// Returns the phase and elapsed milliseconds for one progress chunk.
    fn observe_progress(
        &mut self,
        observed_at: Instant,
    ) -> (crate::host::async_runtime::AsyncRuntimeLatencyPhase, u64) {
        let (phase, previous) = if let Some(last_progress_at) = self.last_progress_at {
            (
                crate::host::async_runtime::AsyncRuntimeLatencyPhase::ProviderChunkInterval,
                last_progress_at,
            )
        } else {
            (
                crate::host::async_runtime::AsyncRuntimeLatencyPhase::ProviderTtfb,
                self.started_at,
            )
        };
        self.last_progress_at = Some(observed_at);
        (
            phase,
            u64::try_from(observed_at.duration_since(previous).as_millis()).unwrap_or(u64::MAX),
        )
    }

    /// Returns total provider execution milliseconds at completion or cancellation.
    fn total_elapsed_ms(&self, finished_at: Instant) -> u64 {
        u64::try_from(finished_at.duration_since(self.started_at).as_millis()).unwrap_or(u64::MAX)
    }
}

/// Drains provider workers that completed without blocking new dispatch claims.
async fn drain_completed_agent_provider_workers(
    workers: &mut JoinSet<Result<AsyncAgentProviderWorkerResult>>,
    handle: &AsyncRuntimeSessionHandle,
    report: &mut AsyncAgentProviderPollReport,
    owners: &mut AgentProviderWorkerOwners,
    drains: &ProviderObservationDrains,
) -> Result<()> {
    while let Some(joined) = workers.try_join_next_with_id() {
        worker_ownership::record_agent_provider_driver_join(
            joined, handle, report, owners, drains, workers,
        )
        .await?;
    }
    worker_ownership::drain_filesystem_recoveries(handle, owners).await?;
    Ok(())
}

/// Bounded attempts for one authoritative actor event rejected before
/// application because unrelated effects transiently filled the queue.
const AUTHORITATIVE_EVENT_CAPACITY_RETRY_ATTEMPTS: usize = 32;

/// Delay between bounded authoritative-event capacity retries.
const AUTHORITATIVE_EVENT_CAPACITY_RETRY_DELAY: std::time::Duration =
    std::time::Duration::from_millis(20);

/// Submits one authoritative runtime event, retrying only the exact same event
/// while the actor reports pre-application capacity pressure.
///
/// A rejection carrying `applied=0` proves the actor consumed nothing, so
/// re-submitting this same event cannot duplicate an effect. Anything that
/// already applied or drained work is never retried. Exhausting the bounded
/// attempts still propagates the error rather than dropping the completion.
async fn submit_authoritative_runtime_event(
    handle: &AsyncRuntimeSessionHandle,
    event: RuntimeEvent,
) -> Result<()> {
    let mut attempts = 0usize;
    loop {
        let mut batch = RuntimeEventBatch::new();
        batch.push(event.clone());
        match handle.submit_runtime_events(batch).await {
            Ok(_ingress) => return Ok(()),
            Err(error)
                if attempts < AUTHORITATIVE_EVENT_CAPACITY_RETRY_ATTEMPTS
                    && crate::host::async_runtime::error_is_retryable_side_effect_capacity(
                        &error,
                    ) =>
            {
                attempts = attempts.saturating_add(1);
                tokio::time::sleep(AUTHORITATIVE_EVENT_CAPACITY_RETRY_DELAY).await;
            }
            Err(error) => return Err(error),
        }
    }
}

/// Submits original executor progress with bounded payload-free feedback.
/// Confirmed sections may carry publication obligations, so terminal consumed
/// or unknown errors must remain distinguishable from unapplied preview refusal.
/// Neither kind may replace authoritative completion or replay an applied batch.
async fn submit_executor_progress_batch(
    handle: &AsyncRuntimeSessionHandle,
    batch: RuntimeEventBatch,
    feedback: &ExecutorProgressFeedback,
) {
    submit_executor_progress(feedback, || handle.submit_runtime_events(batch.clone())).await;
}

/// Records one completed provider worker and applies its runtime event.
async fn record_joined_agent_provider_worker(
    joined: std::result::Result<Result<AsyncAgentProviderWorkerResult>, tokio::task::JoinError>,
    handle: &AsyncRuntimeSessionHandle,
    report: &mut AsyncAgentProviderPollReport,
) -> Result<()> {
    match joined {
        Ok(Ok(Some((event, completed)))) => {
            if completed {
                report.executions = report.executions.saturating_add(1);
            }
            submit_authoritative_runtime_event(handle, event).await?;
            Ok(())
        }
        Ok(Ok(None)) => Ok(()),
        Ok(Err(error)) => Err(error),
        Err(error) if error.is_cancelled() => Ok(()),
        Err(error) => Err(MezError::invalid_state(format!(
            "async agent provider worker task failed: {}",
            if error.is_panic() { "panic" } else { "unknown" }
        ))),
    }
}

/// Waits until provider work, actor events, lifecycle changes, or idle probing
/// should return control to the provider service loop.
async fn wait_for_agent_provider_worker_wakeup(
    handle: &AsyncRuntimeSessionHandle,
    workers: &mut JoinSet<Result<AsyncAgentProviderWorkerResult>>,
    lifecycle_watcher: &mut watch::Receiver<RuntimeLifecycleState>,
    side_effect_watcher: &mut watch::Receiver<u64>,
    idle_interval: Duration,
) -> Option<AgentProviderJoined> {
    if workers.is_empty() {
        tokio::select! {
            _ = handle.wait_for_event_delivery() => None,
            changed = side_effect_watcher.changed() => {
                let _ = changed;
                None
            }
            changed = lifecycle_watcher.changed() => {
                let _ = changed;
                None
            }
            _ = sleep(idle_interval) => None,
        }
    } else {
        tokio::select! {
            biased;
            joined = workers.join_next_with_id() => joined,
            _ = handle.wait_for_event_delivery() => None,
            changed = side_effect_watcher.changed() => {
                let _ = changed;
                None
            }
            changed = lifecycle_watcher.changed() => {
                let _ = changed;
                None
            }
            _ = sleep(idle_interval) => None,
        }
    }
}

/// Aborts provider workers before the provider service exits.
#[cfg(test)]
async fn abort_agent_provider_workers(
    workers: &mut JoinSet<Result<AsyncAgentProviderWorkerResult>>,
    handle: &AsyncRuntimeSessionHandle,
    drains: &ProviderObservationDrains,
    owners: &mut AgentProviderWorkerOwners,
) -> Result<u64> {
    retire_agent_provider_workers(
        workers,
        handle,
        drains,
        owners,
        &mut ProviderCleanupFailures::default(),
    )
    .await
}

/// Runs the dispatch agent provider side effects operation for this subsystem.
///
/// The function keeps parsing, state changes, and error propagation in
/// the owning module so callers receive typed results instead of relying
/// on duplicated control-flow logic.
async fn dispatch_agent_provider_side_effects(
    handle: &AsyncRuntimeSessionHandle,
    dispatches: Vec<RuntimeSideEffect>,
    workers: &mut JoinSet<Result<AsyncAgentProviderWorkerResult>>,
    drains: &ProviderObservationDrains,
    owners: &mut AgentProviderWorkerOwners,
) -> Result<()> {
    for dispatch in dispatches {
        match dispatch {
            RuntimeSideEffect::DispatchAgentProvider { agent_id, turn_id } => {
                let dispatch = match handle
                    .claim_configured_agent_provider_task(agent_id.clone(), turn_id.clone())
                    .await
                {
                    Ok(Some(dispatch)) => dispatch,
                    Ok(None) => continue,
                    // The actor has settled the original failed turn. The
                    // drain stops at this offer, leaving later work in its FIFO.
                    Err(error) if error.is_settled_provider_refusal_overflow() => return Ok(()),
                    Err(error) => return Err(error),
                };
                let owner = ProviderWorkerOwner::inference(agent_id.clone(), &dispatch);
                spawn_owned_agent_provider_worker(
                    workers,
                    owners,
                    Some(owner),
                    monitor_runtime_agent_provider_dispatch(
                        handle.clone(),
                        agent_id,
                        turn_id,
                        dispatch,
                        drains.clone(),
                    ),
                );
            }
            RuntimeSideEffect::DispatchApprovedExternalAction { turn_id, action_id } => {
                let Some(dispatch) = handle
                    .claim_approved_external_action(turn_id, action_id)
                    .await?
                else {
                    continue;
                };
                worker_ownership::spawn_owned_external_agent_worker(
                    workers,
                    owners,
                    handle.clone(),
                    dispatch,
                );
            }
            RuntimeSideEffect::DispatchNativeFilesystemAction { offer } => {
                filesystem_ownership::spawn_filesystem_action_worker(
                    workers,
                    owners,
                    handle.clone(),
                    offer,
                )?;
            }
            RuntimeSideEffect::DispatchNativeShellAction { turn_id, action_id } => {
                let Some(dispatch) = handle.claim_native_shell_action(turn_id, action_id).await?
                else {
                    continue;
                };
                let _ = spawn_native_shell_action_worker(
                    workers,
                    owners,
                    handle.clone(),
                    dispatch,
                    crate::runtime::execute_native_shell_dispatch_with_progress,
                );
            }
            RuntimeSideEffect::DispatchRecordBrowserRefresh {
                refresh_key,
                generation,
            } => {
                let work = match handle
                    .claim_record_browser_refresh(refresh_key, generation)
                    .await
                {
                    Ok(Some(work)) => work,
                    Ok(None) => continue,
                    Err(error) => return Err(error),
                };
                let handle = handle.clone();
                spawn_owned_agent_provider_worker(workers, owners, None, async move {
                    let execution_work = work.clone();
                    let outcome = match tokio::task::spawn_blocking(move || {
                        crate::runtime::RuntimeSessionService::execute_record_browser_refresh(
                            &execution_work,
                        )
                    })
                    .await
                    {
                        Ok(outcome) => outcome,
                        Err(error) => crate::runtime::RuntimeRecordBrowserRefreshOutcome::Failed {
                            message: format!("record browser refresh worker join failed: {error}"),
                            kind: MezErrorKind::InvalidState,
                        },
                    };
                    handle
                        .complete_record_browser_refresh(work, outcome)
                        .await?;
                    Ok(None)
                });
            }
            RuntimeSideEffect::DispatchAgentCompaction {
                pane_id,
                task_generation,
            } => {
                let dispatch = match handle
                    .claim_agent_compaction_task(pane_id.clone(), task_generation)
                    .await
                {
                    Ok(Some(dispatch)) => dispatch,
                    Ok(None) => continue,
                    Err(error) => {
                        submit_authoritative_runtime_event(
                            handle,
                            RuntimeEvent::AgentCompaction(AgentCompactionEvent::Failed {
                                pane_id,
                                task_generation,
                                usage: Default::default(),
                                kind: provider_worker_error_kind(&error).to_string(),
                                message: error.message().to_string(),
                                provider_failure_json: error
                                    .provider_failure_json()
                                    .map(str::to_string),
                                provider_raw_text: error.provider_raw_text().map(str::to_string),
                            }),
                        )
                        .await?;
                        continue;
                    }
                };
                let owner = ProviderWorkerOwner::compaction(&dispatch);
                let budget_waiter = handle.clone();
                spawn_owned_agent_provider_worker(
                    workers,
                    owners,
                    Some(owner),
                    monitor_runtime_agent_compaction_dispatch(
                        handle.clone(),
                        pane_id,
                        dispatch,
                        drains.clone(),
                        move |dispatch, observer| {
                            execute_runtime_agent_compaction_dispatch_with_waiter(
                                dispatch,
                                observer,
                                Some(budget_waiter),
                            )
                        },
                    ),
                );
            }
            RuntimeSideEffect::DispatchAgentRemember {
                pane_id,
                observation_id,
            } => {
                let dispatch = match handle
                    .claim_agent_remember_task(pane_id.clone(), observation_id)
                    .await
                {
                    Ok(Some(dispatch)) => dispatch,
                    Ok(None) => continue,
                    // Claim failure is retired by its actor-owned admission.
                    Err(_) => continue,
                };
                let owner = ProviderWorkerOwner::remember(&dispatch);
                let budget_waiter = handle.clone();
                spawn_owned_agent_provider_worker(
                    workers,
                    owners,
                    Some(owner),
                    monitor_runtime_agent_remember_dispatch(
                        handle.clone(),
                        pane_id,
                        dispatch,
                        drains.clone(),
                        move |dispatch, observer| {
                            execute_runtime_agent_remember_dispatch_with_waiter(
                                dispatch,
                                observer,
                                Some(budget_waiter),
                            )
                        },
                    ),
                );
            }
            RuntimeSideEffect::DispatchAgentSessionTitle {
                conversation_id,
                dispatch_id,
            } => {
                // The service already retires the task with a bounded reason when
                // the provider cannot be constructed, so a failed claim is not
                // re-reported as a second failure event here.
                let dispatch = match handle
                    .claim_agent_session_title_task(conversation_id.clone(), dispatch_id)
                    .await
                {
                    Ok(Some(dispatch)) => dispatch,
                    Ok(None) => continue,
                    Err(_) => continue,
                };
                let owner = ProviderWorkerOwner::title(&dispatch);
                let budget_waiter = handle.clone();
                spawn_owned_agent_provider_worker(
                    workers,
                    owners,
                    Some(owner),
                    monitor_runtime_agent_session_title_dispatch(
                        handle.clone(),
                        dispatch,
                        drains.clone(),
                        move |dispatch, observer| {
                            execute_runtime_agent_session_title_dispatch_with_waiter(
                                dispatch,
                                observer,
                                Some(budget_waiter),
                            )
                        },
                    ),
                );
            }
            RuntimeSideEffect::DispatchAgentPresentationResize {
                pane_id,
                debounce_ms,
            } => {
                let handle = handle.clone();
                spawn_owned_agent_provider_worker(workers, owners, None, async move {
                    sleep(Duration::from_millis(debounce_ms.max(1))).await;
                    run_agent_presentation_resize_worker(
                        &handle,
                        pane_id,
                        #[cfg(test)]
                        None,
                    )
                    .await;
                    Ok(None)
                });
            }
            _ => {}
        }
    }
    Ok(())
}

/// Settles any qualified original batch before asking the actor for a fresh
/// projection. The actor still checks every fence before capture and adoption.
pub(in crate::host::async_runtime) async fn run_agent_presentation_resize_worker(
    handle: &AsyncRuntimeSessionHandle,
    pane_id: String,
    #[cfg(test)] mut waiting: Option<tokio::sync::oneshot::Sender<()>>,
) {
    use crate::runtime::PresentationIndexRecoveryClaim;

    while let Ok(Some(claim)) = handle
        .claim_resize_presentation_index_recovery(pane_id.clone())
        .await
    {
        match claim {
            PresentationIndexRecoveryClaim::Busy(waiter) => {
                #[cfg(test)]
                if let Some(waiting) = waiting.take() {
                    let _ = waiting.send(());
                }
                waiter.wait_for_release().await;
            }
            PresentationIndexRecoveryClaim::Ready(recovery) => {
                if let Ok(Some(completion)) =
                    tokio::task::spawn_blocking(move || recovery.execute()).await
                {
                    let _ = handle
                        .adopt_resize_presentation_index_recovery(completion)
                        .await;
                }
                break;
            }
        }
    }
    let Ok(Some(work)) = handle.take_agent_presentation_resize_work(pane_id).await else {
        return;
    };
    let Ok(Ok(Some(result))) = tokio::task::spawn_blocking(move || {
        crate::runtime::RuntimeSessionService::build_agent_presentation_resize(work)
    })
    .await
    else {
        return;
    };
    let _ = handle.apply_agent_presentation_resize(result).await;
}

/// Maps timeout and join failures into the command's ordinary terminal result.
async fn bounded_deferred_agent_command_outcome<F>(
    deadline: Duration,
    command: &str,
    execution: F,
) -> RuntimeAgentCommandAsyncOutcome
where
    F: Future<
        Output = std::result::Result<RuntimeAgentCommandAsyncOutcome, tokio::task::JoinError>,
    >,
{
    match tokio::time::timeout(deadline, execution).await {
        Ok(Ok(outcome)) => outcome,
        Ok(Err(error)) => RuntimeAgentCommandAsyncOutcome::Failed {
            message: format!("deferred command worker join failed: {error}"),
            kind: MezErrorKind::InvalidState,
        },
        Err(_) => RuntimeAgentCommandAsyncOutcome::Failed {
            message: format!(
                "deferred command `{command}` exceeded its {} ms deadline",
                deadline.as_millis()
            ),
            kind: MezErrorKind::InvalidState,
        },
    }
}

/// Registers one native monitor before its first poll. The executor parameter
/// keeps request-local work inside the blocking child and permits bounded
/// ownership regressions without changing actor admission or result handling.
fn spawn_native_shell_action_worker<Executor>(
    workers: &mut JoinSet<Result<AsyncAgentProviderWorkerResult>>,
    owners: &mut AgentProviderWorkerOwners,
    handle: AsyncRuntimeSessionHandle,
    dispatch: RuntimeNativeShellDispatch,
    execute: Executor,
) -> Option<tokio::task::AbortHandle>
where
    Executor: FnOnce(
            RuntimeNativeShellDispatch,
            watch::Sender<Option<crate::runtime::RuntimeNativeShellWorkerProgress>>,
        ) -> RuntimeNativeShellOutcome
        + Send
        + 'static,
{
    let owner = NativeWorkerOwner::register(&dispatch)?;
    Some(spawn_owned_native_agent_worker(
        workers,
        owners,
        owner.clone(),
        execute_native_shell_action(handle, dispatch, owner, execute),
    ))
}

/// Executes one native shell action on Tokio's blocking pool. Actual production
/// dispatch passes its ordinary executor; observation/actor ingress remain in
/// this monitor, outside the blocking request-local execution boundary.
async fn execute_native_shell_action<Executor>(
    handle: AsyncRuntimeSessionHandle,
    dispatch: RuntimeNativeShellDispatch,
    owner: NativeWorkerOwner,
    execute: Executor,
) -> Result<AsyncAgentProviderWorkerResult>
where
    Executor: FnOnce(
            RuntimeNativeShellDispatch,
            watch::Sender<Option<crate::runtime::RuntimeNativeShellWorkerProgress>>,
        ) -> RuntimeNativeShellOutcome
        + Send
        + 'static,
{
    let progress_feedback = ExecutorProgressFeedback::new(ExecutorProgressFamily::NativeShell);
    let progress_turn_id = dispatch.turn_id.clone();
    let progress_action_id = dispatch.action_id.clone();
    let progress_marker = dispatch.marker.clone();
    let cancellation = dispatch.cancellation.clone();
    let (progress_sender, mut progress_receiver) = tokio::sync::watch::channel(None);
    let mut last_progress_revision = 0_u64;
    owner.start(dispatch, progress_sender, execute).await?;
    let _cancellation_guard = cancellation.cancel_on_drop();
    let worker = owner.join();
    tokio::pin!(worker);
    let joined = loop {
        tokio::select! {
            joined = &mut worker => break joined,
            changed = progress_receiver.changed() => {
                if changed.is_err() {
                    break worker.await;
                }
                let Some(progress) = progress_receiver.borrow_and_update().clone()
                else {
                    continue;
                };
                let mut batch = RuntimeEventBatch::new();
                if let Some((revision, output_preview)) = progress.output
                    && revision > last_progress_revision
                {
                    last_progress_revision = revision;
                    batch.push(RuntimeEvent::NativeShellProgress(
                        crate::runtime::RuntimeNativeShellProgress {
                            presentation: mez_agent::ActionPresentationProgress::new(
                                progress_turn_id.clone(),
                                progress_action_id.clone(),
                                mez_agent::ActionPresentationExecutionIdentity::Attempt(
                                    progress_marker.clone(),
                                ),
                                revision,
                                mez_agent::ActionPresentationComponentIdentity::ShellOutput,
                                output_preview,
                            ),
                        },
                    ));
                }
                if !batch.events.is_empty() {
                    submit_executor_progress_batch(&handle, batch, &progress_feedback).await;
                }
            }
        }
    };
    let final_progress = { progress_receiver.borrow_and_update().clone() };
    if let Some(progress) = final_progress {
        let mut batch = RuntimeEventBatch::new();
        if let Some((revision, output_preview)) = progress.output
            && revision > last_progress_revision
        {
            batch.push(RuntimeEvent::NativeShellProgress(
                crate::runtime::RuntimeNativeShellProgress {
                    presentation: mez_agent::ActionPresentationProgress::new(
                        progress_turn_id.clone(),
                        progress_action_id.clone(),
                        mez_agent::ActionPresentationExecutionIdentity::Attempt(
                            progress_marker.clone(),
                        ),
                        revision,
                        mez_agent::ActionPresentationComponentIdentity::ShellOutput,
                        output_preview,
                    ),
                },
            ));
        }
        if !batch.events.is_empty() {
            submit_executor_progress_batch(&handle, batch, &progress_feedback).await;
        }
    }
    joined?;
    let outcome = owner.take_completed().await?;
    Ok(Some((RuntimeEvent::NativeShell(outcome), false)))
}

/// Executes one approved network or MCP action without holding the runtime actor.
pub(crate) async fn execute_approved_external_action(
    handle: AsyncRuntimeSessionHandle,
    dispatch: RuntimeApprovedExternalActionDispatch,
) -> Result<AsyncAgentProviderWorkerResult> {
    let cancellation = dispatch.cancellation.clone();
    let custody = dispatch.budget_custody.clone();
    let _owner = cancellation.cancel_on_drop();
    #[cfg(test)]
    let result_handoff_gate_for_tests = dispatch.result_handoff_gate_for_tests.clone();
    #[cfg(test)]
    let accepted_result_for_tests = dispatch.accepted_result_for_tests.clone();
    let outcome = tokio::select! {
        biased;
        _ = cancellation.cancelled() => return Ok(None),
        result = produce_approved_external_outcome(&handle, dispatch) => result?,
    };
    #[cfg(test)]
    let observation = outcome.result.as_ref().ok().map(|result| {
        (
            result.turn_id.clone(),
            result.action_id.clone(),
            result.status,
        )
    });
    if let Some(custody) = custody {
        custody.retain(outcome)?;
        #[cfg(test)]
        if let Some(gate) = result_handoff_gate_for_tests {
            assert_eq!(
                observation.as_ref().map(|(_, _, status)| *status),
                Some(mez_agent::ActionStatus::Succeeded),
                "the handoff gate must hold a genuine successful result"
            );
            gate.0.notify_one();
            gate.1.notified().await;
        }
        return Ok(None);
    }
    let disposition = tokio::select! {
        biased;
        _ = cancellation.cancelled() => return Ok(None),
        result = handle.complete_approved_external_action(outcome) => result?,
    };
    use crate::host::async_runtime::actor_types::ExternalActionCompletion;
    let _accepted = match disposition {
        ExternalActionCompletion::Applied(accepted) => accepted,
        ExternalActionCompletion::RetainedAuditRefusal(_cause) => return Ok(None),
    };
    #[cfg(test)]
    if _accepted && let Some(observer) = accepted_result_for_tests {
        *observer.lock().unwrap() = observation;
    }
    Ok(None)
}

/// Runs only the physical exchange and optional progress forwarding. Dropping
/// this future retires its local transport owner, not the remote effect.
async fn produce_approved_external_outcome(
    handle: &AsyncRuntimeSessionHandle,
    dispatch: RuntimeApprovedExternalActionDispatch,
) -> Result<RuntimeApprovedExternalActionOutcome> {
    let progress_feedback = ExecutorProgressFeedback::new(ExecutorProgressFamily::ExternalAction);
    let RuntimeApprovedExternalActionDispatch {
        turn,
        action,
        attempt,
        mcp,
        search_plan,
        search_exchange,
        budget_custody,
        #[cfg(test)]
        http_transport_for_tests,
        ..
    } = dispatch;
    let turn_id = turn.turn_id.clone();
    let action_id = action.id.clone();
    let (result, mcp_transport) = if let Some(mcp) = mcp {
        let server_id = mcp.plan.server_id.clone();
        let execution_request = mez_agent::McpExecutionRequest::from(&mcp.plan);
        let convert = |response: Result<mez_agent::mcp::McpToolCallResponse>| {
            response.and_then(|response| {
                Ok(mez_agent::mcp_response_to_action_result(
                    &turn,
                    &action,
                    &execution_request,
                    response.into(),
                )?)
            })
        };
        let (result, transport) = if let Some(transport) = mcp.transport {
            let mut transports = crate::runtime::RuntimeMcpTransportSet::default();
            transports.insert(server_id.clone(), transport);
            let response = transports
                .call_tool_async(&mcp.plan, &mcp.environment, mcp.auth_store.as_ref())
                .await;
            let transport = transports.take(&server_id).ok_or_else(|| {
                MezError::invalid_state("approved MCP worker lost its owned transport")
            })?;
            (convert(response), transport)
        } else {
            let custody = budget_custody.ok_or_else(|| {
                MezError::invalid_state("approved MCP worker has no budget stdio custody")
            })?;
            custody.call_stdio(&mcp.plan, convert).await?
        };
        (result, Some((server_id, transport)))
    } else {
        let transport = ReqwestProviderHttpTransport;
        #[cfg(test)]
        let transport: &dyn crate::integrations::http::AsyncProviderHttpTransport =
            http_transport_for_tests.as_deref().unwrap_or(&transport);
        #[cfg(not(test))]
        let transport = &transport;
        let (progress_sender, progress_receiver) = tokio::sync::watch::channel(None);
        let mut on_progress = move |source| {
            let _ = progress_sender.send(Some(source));
        };
        let network_execution = execute_planned_network_action(
            &turn,
            &action,
            search_plan.as_ref(),
            transport,
            &mut on_progress,
            search_exchange.as_deref(),
        );
        // The concrete branch owns/pins transport work exactly once. The
        // scheduler borrows it; both retire at branch exit before completion.
        tokio::pin!(network_execution);
        let result = drive_external_network_with_progress(
            network_execution.as_mut(),
            progress_receiver,
            |source, revision| {
                let mut batch = RuntimeEventBatch::new();
                batch.push(RuntimeEvent::ApprovedExternalActionProgress(
                    RuntimeApprovedExternalActionProgress {
                        presentation: mez_agent::ActionPresentationProgress::new(
                            turn_id.clone(),
                            action_id.clone(),
                            mez_agent::ActionPresentationExecutionIdentity::Attempt(
                                attempt.clone(),
                            ),
                            revision,
                            mez_agent::ActionPresentationComponentIdentity::ProvisionalReadBody,
                            source,
                        ),
                    },
                ));
                submit_executor_progress_batch(handle, batch, &progress_feedback)
            },
        )
        .await;
        (result, None)
    };
    Ok(RuntimeApprovedExternalActionOutcome {
        turn_id,
        action_id,
        attempt,
        result,
        mcp_transport,
    })
}

/// Drives only approved-network execution and its provisional watch snapshots.
/// The submission closure owns actor ingress; the network result retains sole
/// outcome authority. One scoped forwarder awaits at most one acknowledgment;
/// the watch retains only the latest cumulative source while that ingress is
/// pending. No watch borrow survives an await and no detached task is spawned.
/// Terminal network readiness wins over optional progress and drops a pending
/// submission without flushing obsolete snapshots. The submission owner records
/// an unacknowledged drop without claiming non-application. Already queued actor
/// work still relies on the actor's exact-attempt/revision/Running guards.
/// The concrete caller must own/pin network work in the same cancellation
/// scope: dropping this borrowing helper alone does not drop that work. Branch
/// exit drops the owner before authoritative actor completion is awaited.
async fn drive_external_network_with_progress<T, Network, Submit, Submission>(
    mut network: Pin<&mut Network>,
    mut progress: watch::Receiver<Option<String>>,
    mut submit: Submit,
) -> T
where
    Network: Future<Output = T> + ?Sized,
    Submit: FnMut(String, u64) -> Submission,
    Submission: Future<Output = ()>,
{
    let forward = async {
        let mut revision = 0_u64;
        while progress.changed().await.is_ok() {
            let source = { progress.borrow_and_update().clone() };
            let Some(source) = source else {
                continue;
            };
            revision = revision.saturating_add(1);
            submit(source, revision).await;
        }
    };
    tokio::pin!(forward);
    tokio::select! {
        biased;
        result = &mut network => result,
        // A closed watch parks forwarding permanently; it cannot manufacture
        // completion or repeatedly wake an otherwise pending network future.
        () = &mut forward => network.await,
    }
}

/// Runs one provider request while honoring turn cancellation.
///
/// A provider task is claimed before it begins request serialization and
/// network work. Once claimed, `/stop` removes the turn from runtime state,
/// so the async side must drop the provider future instead of waiting for it
/// to finish and continue allocating memory for a cancelled turn.
async fn monitor_runtime_agent_provider_dispatch(
    handle: AsyncRuntimeSessionHandle,
    agent_id: AgentId,
    turn_id: String,
    dispatch: RuntimeAgentProviderDispatch,
    drains: ProviderObservationDrains,
) -> Result<AsyncAgentProviderWorkerResult> {
    let pane_id = dispatch.turn.pane_id.clone();
    let claim_generation = dispatch.claim_generation;
    let budget_waiter = handle.clone();
    monitor_agent_provider_future(
        handle,
        agent_id,
        turn_id,
        pane_id,
        claim_generation,
        drains,
        move |progress, observations, pending| {
            execute_runtime_agent_provider_dispatch_with_waiter(
                dispatch,
                Some(progress),
                observations,
                pending,
                Some(budget_waiter),
            )
        },
    )
    .await
}

/// Owns claim monitoring, ordered presentation and cancellation-safe expense
/// for one inference future. Concrete dispatch construction stays above this
/// boundary; offline fixtures inject only the future, not another lifecycle.
#[allow(clippy::too_many_arguments)]
async fn monitor_agent_provider_future<Factory, ProviderFuture>(
    handle: AsyncRuntimeSessionHandle,
    agent_id: AgentId,
    turn_id: String,
    pane_id: String,
    claim_generation: u64,
    drains: ProviderObservationDrains,
    factory: Factory,
) -> Result<AsyncAgentProviderWorkerResult>
where
    Factory: FnOnce(
            tokio::sync::mpsc::Sender<mez_agent::StreamingSayEvent>,
            tokio::sync::mpsc::Sender<ProviderWireRequestObservation>,
            PendingProviderWireObservations,
        ) -> ProviderFuture
        + Send
        + 'static,
    ProviderFuture: Future<Output = Result<RuntimeAgentProviderWorkerOutcome>> + Send + 'static,
{
    let mut lifecycle = handle.lifecycle_state_watcher();
    let mut side_effect_watcher = handle.side_effect_delivery_watcher();
    if !classify_provider_monitor_liveness(
        handle.agent_turn_is_running(&turn_id).await,
        &lifecycle,
    )? {
        return Ok(None);
    }
    let (progress_sender, mut progress_receiver) =
        tokio::sync::mpsc::channel(STREAMING_SAY_PROGRESS_CHANNEL_CAPACITY);
    let (observation_sender, mut observation_receiver) =
        tokio::sync::mpsc::channel(STREAMING_SAY_PROGRESS_CHANNEL_CAPACITY);
    let mut latency = ProviderLatencyTracker::new(Instant::now());
    let pending_observations: PendingProviderWireObservations = Default::default();
    let (completed_sender, completed) = tokio::sync::oneshot::channel();
    let worker_pending = pending_observations.clone();
    let worker = ProviderProducer::new(tokio::spawn(async move {
        let _completed = ProviderCompletionOnDrop(Some(completed_sender));
        factory(progress_sender, observation_sender, worker_pending).await
    }));
    let drain_key = ProviderObservationOwner::Inference(turn_id.clone(), claim_generation);
    drains
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .insert(
            drain_key.clone(),
            ProviderObservationDrain {
                abort: worker.abort_handle(),
                completed: ProviderProducerCompletion::from(completed)
                    .with_join(worker.retirement()),
                pending: pending_observations.clone(),
                reported: None,
            },
        );
    let _worker_owner = AbortProviderWorkerOnDrop(worker.abort_handle());
    let mut projection_workers = JoinSet::new();
    let mut projection_dirty = false;
    loop {
        tokio::select! {
            result = worker.result() => {
                let result = result?;
                handle.record_latency_phase(
                    crate::host::async_runtime::AsyncRuntimeLatencyPhase::ProviderTotal,
                    latency.total_elapsed_ms(Instant::now()),
                );
                while let Ok(observation) = observation_receiver.try_recv() {
                    submit_pending_provider_observation(&handle, &pending_observations, observation).await?;
                }
                flush_pending_provider_observations(&handle, &pending_observations).await?;
                loop {
                    let mut events = Vec::new();
                    let mut drained = 0usize;
                    while drained < STREAMING_SAY_COMPLETION_BATCH_LIMIT {
                        let Ok(event) = progress_receiver.try_recv() else {
                            break;
                        };
                        push_coalesced_streaming_say_event(&mut events, event);
                        drained = drained.saturating_add(1);
                    }
                    if events.is_empty() {
                        break;
                    }
                    let _ = relay_agent_streaming_progress(
                        &handle,
                        &agent_id,
                        &turn_id,
                        &pane_id,
                        claim_generation,
                        events,
                    ).await?;
                    tokio::task::yield_now().await;
                }
                while projection_workers.join_next().await.is_some() {}
                for _ in 0..STREAMING_SAY_PROJECTION_SETTLE_LIMIT {
                    if project_latest_streaming_say_generation(
                        handle.clone(),
                        pane_id.clone(),
                        turn_id.clone(),
                        false,
                    )
                    .await
                        == StreamingSayProjectionAttempt::NoWork
                    {
                        break;
                    }
                }
                drains.lock().unwrap_or_else(|error| error.into_inner()).remove(&drain_key);
                return Ok(Some(provider_worker_event(
                    agent_id,
                    turn_id,
                    claim_generation,
                    result,
                )));
            }
            Some(observation) = observation_receiver.recv() => {
                submit_pending_provider_observation(&handle, &pending_observations, observation).await?;
            }
            Some(event) = progress_receiver.recv() => {
                let (phase, elapsed_ms) = latency.observe_progress(Instant::now());
                handle.record_latency_phase(phase, elapsed_ms);
                let mut events = Vec::new();
                push_coalesced_streaming_say_event(&mut events, event);
                let mut drained = 1usize;
                while drained < STREAMING_SAY_COMPLETION_BATCH_LIMIT {
                    let Ok(event) = progress_receiver.try_recv() else {
                        break;
                    };
                    push_coalesced_streaming_say_event(&mut events, event);
                    drained = drained.saturating_add(1);
                }
                let projection_changed = events
                    .iter()
                    .any(streaming_presentation_event_changes_projection);
                let report = relay_agent_streaming_progress(
                    &handle,
                    &agent_id,
                    &turn_id,
                    &pane_id,
                    claim_generation,
                    events,
                ).await?;
                if projection_changed && report.is_some_and(|report| report.applied > 0) {
                    if projection_workers.is_empty() {
                        spawn_streaming_say_projection_worker(
                            &mut projection_workers,
                            &handle,
                            &pane_id,
                            &turn_id,
                        );
                        projection_dirty = false;
                    } else {
                        projection_dirty = true;
                    }
                }
            }
            Some(_projection_result) = projection_workers.join_next(), if !projection_workers.is_empty() => {
                if projection_dirty {
                    spawn_streaming_say_projection_worker(
                        &mut projection_workers,
                        &handle,
                        &pane_id,
                        &turn_id,
                    );
                    projection_dirty = false;
                }
            }
            _ = handle.wait_for_event_delivery() => {}
            changed = side_effect_watcher.changed() => {
                let _ = changed;
            }
            changed = lifecycle.changed() => {
                if changed.is_err() {
                    handle.record_latency_phase(
                        crate::host::async_runtime::AsyncRuntimeLatencyPhase::ProviderTotal,
                        latency.total_elapsed_ms(Instant::now()),
                    );
                    worker.abort();
                    let _ = worker.result().await?;
                    flush_pending_provider_observations(&handle, &pending_observations).await?;
                    drains.lock().unwrap_or_else(|error| error.into_inner()).remove(&drain_key);
                    return Ok(None);
                }
            }
        }
        let lifecycle_state = *lifecycle.borrow();
        if is_terminal_runtime_lifecycle_state(lifecycle_state) {
            worker.abort();
            let _ = worker.result().await?;
            flush_pending_provider_observations(&handle, &pending_observations).await?;
            drains
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .remove(&drain_key);
            handle.record_latency_phase(
                crate::host::async_runtime::AsyncRuntimeLatencyPhase::ProviderTotal,
                latency.total_elapsed_ms(Instant::now()),
            );
            return Ok(None);
        }
        if !classify_provider_monitor_liveness(
            handle.agent_turn_is_running(&turn_id).await,
            &lifecycle,
        )? {
            worker.abort();
            let _ = worker.result().await?;
            flush_pending_provider_observations(&handle, &pending_observations).await?;
            drains
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .remove(&drain_key);
            handle.record_latency_phase(
                crate::host::async_runtime::AsyncRuntimeLatencyPhase::ProviderTotal,
                latency.total_elapsed_ms(Instant::now()),
            );
            return Ok(None);
        }
    }
}

/// Applies retained evidence and acknowledges only successful actor ingress.
async fn submit_pending_provider_observation(
    handle: &AsyncRuntimeSessionHandle,
    pending: &PendingProviderWireObservations,
    observation: ProviderWireRequestObservation,
) -> Result<()> {
    let id = observation.request_id.clone();
    pending.checkpoint(&observation).await?;
    submit_provider_wire_request_observation(handle, observation).await?;
    pending.acknowledge(&id);
    Ok(())
}

/// Flushes immutable evidence after producer completion or abort acknowledgement.
/// No later enqueue can race this drain; wire IDs keep repeated delivery inert.
async fn flush_pending_provider_observations(
    handle: &AsyncRuntimeSessionHandle,
    pending: &PendingProviderWireObservations,
) -> Result<()> {
    let observations = pending.snapshot();
    for observation in observations {
        submit_pending_provider_observation(handle, pending, observation).await?;
    }
    Ok(())
}

/// Classifies provider-monitor liveness failures against actor lifecycle.
///
/// Actor request or reply channels can close after a monitor wakeup during
/// normal shutdown. A closed lifecycle watch or terminal lifecycle value
/// makes that failure ordinary cancellation; failures from a live nonterminal
/// actor remain actionable errors.
pub(in crate::host::async_runtime) fn classify_provider_monitor_liveness(
    result: Result<bool>,
    lifecycle: &watch::Receiver<RuntimeLifecycleState>,
) -> Result<bool> {
    match result {
        Ok(running) => Ok(running),
        Err(_)
            if lifecycle.has_changed().is_err()
                || is_terminal_runtime_lifecycle_state(*lifecycle.borrow()) =>
        {
            Ok(false)
        }
        Err(error) => Err(error),
    }
}

/// Runs one model-backed compaction worker while honoring exact claim retirement
/// and shutdown. Stop or conversation replacement drops its request future;
/// retained worker ownership still joins destruction and conserves known usage.
/// The executor factory constructs only request-local work inside the owned
/// child; captured identity, observations and actor ingress stay monitor-owned.
async fn monitor_runtime_agent_compaction_dispatch<Factory, WorkerFuture>(
    handle: AsyncRuntimeSessionHandle,
    pane_id: String,
    dispatch: RuntimeAgentCompactionDispatch,
    drains: ProviderObservationDrains,
    execute: Factory,
) -> Result<AsyncAgentProviderWorkerResult>
where
    Factory: FnOnce(RuntimeAgentCompactionDispatch, ProviderWireRequestObserver) -> WorkerFuture
        + Send
        + 'static,
    WorkerFuture: Future<Output = Result<mez_agent::ModelResponse>> + Send + 'static,
{
    let mut lifecycle = handle.lifecycle_state_watcher();
    let mut side_effect_watcher = handle.side_effect_delivery_watcher();
    let task_generation = dispatch.task.task_generation;
    let conversation_id = dispatch.task.conversation_id.clone();
    if is_terminal_runtime_lifecycle_state(*lifecycle.borrow()) {
        return Ok(None);
    }
    if !classify_provider_monitor_liveness(
        handle
            .agent_compaction_claim_is_current(&pane_id, task_generation)
            .await,
        &lifecycle,
    )? {
        return Ok(None);
    }
    let drain_key = ProviderObservationOwner::Compaction(pane_id.clone(), task_generation);
    let pending: PendingProviderWireObservations = Default::default();
    let reported: SharedProviderReportedUsage = Default::default();
    let (observation_sender, mut observation_receiver) =
        tokio::sync::mpsc::channel(STREAMING_SAY_PROGRESS_CHANNEL_CAPACITY);
    let observer =
        ProviderWireRequestObserver::new(conversation_id, pane_id.clone(), observation_sender)
            .with_claim_generation(task_generation)
            .with_pending_observations(pending.clone())
            .with_reported_usage(reported.clone());
    let (completed_sender, completed) = tokio::sync::oneshot::channel();
    let completion = ProviderCompletionOnDrop(Some(completed_sender));
    let (worker, _worker_owner) = spawn_auxiliary_provider_worker(move || async move {
        let _completion = completion;
        execute(dispatch, observer).await
    });
    let worker = ProviderProducer::new(worker);
    drains
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .insert(
            drain_key.clone(),
            ProviderObservationDrain {
                abort: worker.abort_handle(),
                completed: ProviderProducerCompletion::from(completed)
                    .with_join(worker.retirement()),
                pending: pending.clone(),
                reported: Some(reported),
            },
        );
    loop {
        tokio::select! {
            result = worker.result() => {
                let result = result?;
                while let Ok(observation) = observation_receiver.try_recv() {
                    submit_pending_provider_observation(&handle, &pending, observation).await?;
                }
                flush_pending_provider_observations(&handle, &pending).await?;
                let reported = take_completed_auxiliary_usage(&drains, &drain_key)?;
                let join_failed = result.is_err();
                let completion = compaction_worker_event(pane_id, task_generation, result);
                return Ok(Some(if join_failed {
                    with_reported_auxiliary_failure_usage(completion, reported)?
                } else { completion }));
            }
            Some(observation) = observation_receiver.recv() => {
                submit_pending_provider_observation(&handle, &pending, observation).await?;
            }
            _ = handle.wait_for_event_delivery() => {}
            changed = side_effect_watcher.changed() => {
                let _ = changed;
            }
            changed = lifecycle.changed() => {
                if changed.is_err() {
                    return Ok(None);
                }
            }
        }
        if is_terminal_runtime_lifecycle_state(*lifecycle.borrow()) {
            return Ok(None);
        }
        if !classify_provider_monitor_liveness(
            handle
                .agent_compaction_claim_is_current(&pane_id, task_generation)
                .await,
            &lifecycle,
        )? {
            return Ok(None);
        }
    }
}

/// Runs one model-backed durable memory worker while honoring shutdown.
/// The injected executor replaces request work, preserving the monitor's exact
/// observation identity and ordinary failure/actor-delivery boundaries.
async fn monitor_runtime_agent_remember_dispatch<Factory, WorkerFuture>(
    handle: AsyncRuntimeSessionHandle,
    pane_id: String,
    dispatch: RuntimeAgentRememberDispatch,
    drains: ProviderObservationDrains,
    execute: Factory,
) -> Result<AsyncAgentProviderWorkerResult>
where
    Factory: FnOnce(RuntimeAgentRememberDispatch, ProviderWireRequestObserver) -> WorkerFuture
        + Send
        + 'static,
    WorkerFuture: Future<Output = Result<mez_agent::ModelResponse>> + Send + 'static,
{
    let mut lifecycle = handle.lifecycle_state_watcher();
    let mut side_effect_watcher = handle.side_effect_delivery_watcher();
    let observation_id = dispatch.task.observation_id.clone();
    // Cache affinity is runtime-scoped for remember requests, not immutable
    // conversation ownership. Freeze the task's actual expense subject.
    let conversation_id = dispatch.task.conversation_id.clone();
    let drain_key = ProviderObservationOwner::Remember(observation_id.clone());
    let pending: PendingProviderWireObservations = Default::default();
    let reported: SharedProviderReportedUsage = Default::default();
    let (observation_sender, mut observation_receiver) =
        tokio::sync::mpsc::channel(STREAMING_SAY_PROGRESS_CHANNEL_CAPACITY);
    let observer =
        ProviderWireRequestObserver::new(conversation_id, pane_id.clone(), observation_sender)
            .with_pending_observations(pending.clone())
            .with_reported_usage(reported.clone());
    let (completed_sender, completed) = tokio::sync::oneshot::channel();
    let completion = ProviderCompletionOnDrop(Some(completed_sender));
    let (worker, _worker_owner) = spawn_auxiliary_provider_worker(move || async move {
        let _completion = completion;
        execute(dispatch, observer).await
    });
    let worker = ProviderProducer::new(worker);
    drains
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .insert(
            drain_key.clone(),
            ProviderObservationDrain {
                abort: worker.abort_handle(),
                completed: ProviderProducerCompletion::from(completed)
                    .with_join(worker.retirement()),
                pending: pending.clone(),
                reported: Some(reported),
            },
        );
    loop {
        tokio::select! {
            result = worker.result() => {
                let result = result?;
                while let Ok(observation) = observation_receiver.try_recv() {
                    submit_pending_provider_observation(&handle, &pending, observation).await?;
                }
                flush_pending_provider_observations(&handle, &pending).await?;
                let reported = take_completed_auxiliary_usage(&drains, &drain_key)?;
                let completion = remember_worker_event(pane_id, observation_id, result);
                // Local active-time expiry cancels the request future without
                // a terminal provider error carrying its partial SSE expense.
                // Both views describe the same original request, not new cost.
                return Ok(Some(if !completion.1 {
                    with_reported_auxiliary_failure_usage(completion, reported)?
                } else { completion }));
            }
            Some(observation) = observation_receiver.recv() => {
                submit_pending_provider_observation(&handle, &pending, observation).await?;
            }
            _ = handle.wait_for_event_delivery() => {}
            changed = side_effect_watcher.changed() => {
                let _ = changed;
            }
            changed = lifecycle.changed() => {
                if changed.is_err() {
                    return Ok(None);
                }
            }
        }
        if is_terminal_runtime_lifecycle_state(*lifecycle.borrow()) {
            return Ok(None);
        }
    }
}

/// Runs one turn-less generated session-title request while honoring shutdown.
///
/// Request construction stays inside the spawned child even when the executor
/// factory unwinds. Completion retains the original conversation and attempt.
/// Title work is optional and never owns a turn, so the worker can be dropped at
/// any point without leaving turn machinery behind.
async fn monitor_runtime_agent_session_title_dispatch<Factory, WorkerFuture>(
    handle: AsyncRuntimeSessionHandle,
    dispatch: RuntimeAgentSessionTitleDispatch,
    drains: ProviderObservationDrains,
    execute: Factory,
) -> Result<AsyncAgentProviderWorkerResult>
where
    Factory: FnOnce(RuntimeAgentSessionTitleDispatch, ProviderWireRequestObserver) -> WorkerFuture
        + Send
        + 'static,
    WorkerFuture:
        Future<Output = (AgentSessionTitleOutcome, mez_agent::ModelTokenUsage)> + Send + 'static,
{
    let mut lifecycle = handle.lifecycle_state_watcher();
    let mut side_effect_watcher = handle.side_effect_delivery_watcher();
    let conversation_id = dispatch.task.conversation_id.clone();
    let pane_id = dispatch.task.pane_id.clone();
    let attempt_id = dispatch.task.attempt_id.clone();
    let drain_key = ProviderObservationOwner::Title(attempt_id.clone());
    let pending: PendingProviderWireObservations = Default::default();
    let reported: SharedProviderReportedUsage = Default::default();
    let (observation_sender, mut observation_receiver) =
        tokio::sync::mpsc::channel(STREAMING_SAY_PROGRESS_CHANNEL_CAPACITY);
    let observer =
        ProviderWireRequestObserver::new(conversation_id.clone(), pane_id, observation_sender)
            .with_pending_observations(pending.clone())
            .with_reported_usage(reported.clone());
    let (completed_sender, completed) = tokio::sync::oneshot::channel();
    let completion = ProviderCompletionOnDrop(Some(completed_sender));
    let (worker, _worker_owner) = spawn_auxiliary_provider_worker(move || async move {
        let _completion = completion;
        execute(dispatch, observer).await
    });
    let worker = ProviderProducer::new(worker);
    drains
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .insert(
            drain_key.clone(),
            ProviderObservationDrain {
                abort: worker.abort_handle(),
                completed: ProviderProducerCompletion::from(completed)
                    .with_join(worker.retirement()),
                pending: pending.clone(),
                reported: Some(reported),
            },
        );
    loop {
        tokio::select! {
            outcome = worker.result() => {
                let outcome = outcome?;
                while let Ok(observation) = observation_receiver.try_recv() {
                    submit_pending_provider_observation(&handle, &pending, observation).await?;
                }
                flush_pending_provider_observations(&handle, &pending).await?;
                let reported = take_completed_auxiliary_usage(&drains, &drain_key)?;
                let join_failed = outcome.is_err();
                let completion = session_title_worker_event(conversation_id, attempt_id, outcome);
                return Ok(Some(if join_failed {
                    with_reported_auxiliary_failure_usage(completion, reported)?
                } else { completion }));
            }
            Some(observation) = observation_receiver.recv() => {
                submit_pending_provider_observation(&handle, &pending, observation).await?;
            }
            _ = handle.wait_for_event_delivery() => {}
            changed = side_effect_watcher.changed() => {
                let _ = changed;
            }
            changed = lifecycle.changed() => {
                if changed.is_err() {
                    return Ok(None);
                }
            }
        }
        if is_terminal_runtime_lifecycle_state(*lifecycle.borrow()) {
            return Ok(None);
        }
    }
}

/// Delivers one content-free provider observation to actor-owned metrics.
async fn submit_provider_wire_request_observation(
    handle: &AsyncRuntimeSessionHandle,
    observation: ProviderWireRequestObservation,
) -> Result<()> {
    let mut batch = RuntimeEventBatch::new();
    batch.push(RuntimeEvent::AgentProvider(
        AgentProviderEvent::WireRequestObserved {
            observation: Box::new(observation),
        },
    ));
    handle.submit_runtime_events(batch).await?;
    Ok(())
}

/// Runs the provider worker event operation for this subsystem.
///
/// The function keeps parsing, state changes, and error propagation in
/// the owning module so callers receive typed results instead of relying
/// on duplicated control-flow logic.
fn provider_worker_event(
    agent_id: AgentId,
    turn_id: String,
    claim_generation: u64,
    result: std::result::Result<Result<RuntimeAgentProviderWorkerOutcome>, tokio::task::JoinError>,
) -> (RuntimeEvent, bool) {
    match result {
        Ok(Ok(RuntimeAgentProviderWorkerOutcome::SettledExecution(execution, settlement))) => (
            RuntimeEvent::AgentProvider(AgentProviderEvent::BudgetSettled {
                completion: Box::new(AgentProviderEvent::Completed {
                    agent_id,
                    turn_id,
                    claim_generation,
                    execution,
                }),
                settlement,
            }),
            true,
        ),
        Ok(Ok(RuntimeAgentProviderWorkerOutcome::SettledRoutingSelected(
            selection,
            settlement,
        ))) => (
            RuntimeEvent::AgentProvider(AgentProviderEvent::BudgetSettled {
                completion: Box::new(AgentProviderEvent::RoutingSelected {
                    agent_id,
                    turn_id,
                    claim_generation,
                    selection,
                }),
                settlement,
            }),
            false,
        ),
        Ok(Ok(RuntimeAgentProviderWorkerOutcome::Execution(execution))) => (
            RuntimeEvent::AgentProvider(AgentProviderEvent::Completed {
                agent_id,
                turn_id,
                claim_generation,
                execution,
            }),
            true,
        ),
        Ok(Ok(RuntimeAgentProviderWorkerOutcome::RoutingSelected(selection))) => (
            RuntimeEvent::AgentProvider(AgentProviderEvent::RoutingSelected {
                agent_id,
                turn_id,
                claim_generation,
                selection,
            }),
            false,
        ),
        Ok(Err(error)) => {
            let failure = AgentProviderEvent::Failed {
                agent_id,
                turn_id,
                claim_generation,
                kind: provider_worker_error_kind(&error).to_string(),
                message: error.message().to_string(),
                provider_failure_json: error.provider_failure_json().map(str::to_string),
                provider_raw_text: error.provider_raw_text().map(str::to_string),
                provider_output_limit_state: error
                    .provider_output_limit_state()
                    .cloned()
                    .map(Box::new),
            };
            let event = match error.recovery_facts() {
                Some(facts) => AgentProviderEvent::CanonicalFailure {
                    failure: Box::new(failure),
                    recovery: Box::new(facts.clone()),
                    usage: error.provider_incurred_usage(),
                },
                None => failure,
            };
            let event = if error.is_agent_request_assembly_failure() {
                AgentProviderEvent::LocalRequestFailure {
                    failure: Box::new(event),
                }
            } else if error.provider_summary_stopped() {
                AgentProviderEvent::SummaryStopped {
                    failure: Box::new(event),
                }
            } else {
                event
            };
            (RuntimeEvent::AgentProvider(event), false)
        }
        Err(error) => (
            RuntimeEvent::AgentProvider(AgentProviderEvent::Failed {
                agent_id,
                turn_id,
                claim_generation,
                kind: "invalid_state".to_string(),
                message: provider_worker_join_failure(&error).to_string(),
                provider_failure_json: None,
                provider_raw_text: None,
                provider_output_limit_state: None,
            }),
            false,
        ),
    }
}

/// Converts a compaction worker result into a runtime event.
fn compaction_worker_event(
    pane_id: String,
    task_generation: u64,
    result: std::result::Result<Result<mez_agent::ModelResponse>, tokio::task::JoinError>,
) -> (RuntimeEvent, bool) {
    match result {
        Ok(Ok(response)) => (
            RuntimeEvent::AgentCompaction(AgentCompactionEvent::Completed {
                pane_id,
                task_generation,
                response: Box::new(response),
            }),
            true,
        ),
        Ok(Err(error)) => (
            RuntimeEvent::AgentCompaction(AgentCompactionEvent::Failed {
                pane_id,
                task_generation,
                usage: error.provider_incurred_usage(),
                kind: provider_worker_error_kind(&error).to_string(),
                message: error.message().to_string(),
                provider_failure_json: error.provider_failure_json().map(str::to_string),
                provider_raw_text: error.provider_raw_text().map(str::to_string),
            }),
            false,
        ),
        Err(error) => (
            RuntimeEvent::AgentCompaction(AgentCompactionEvent::Failed {
                pane_id,
                task_generation,
                usage: Default::default(),
                kind: "invalid_state".to_string(),
                message: provider_worker_join_failure(&error).to_string(),
                provider_failure_json: None,
                provider_raw_text: None,
            }),
            false,
        ),
    }
}

/// Converts a durable memory worker result into a runtime event.
fn remember_worker_event(
    pane_id: String,
    observation_id: String,
    result: std::result::Result<Result<mez_agent::ModelResponse>, tokio::task::JoinError>,
) -> (RuntimeEvent, bool) {
    match result {
        Ok(Ok(response)) => (
            RuntimeEvent::AgentRemember(AgentRememberEvent::Completed {
                pane_id,
                observation_id,
                response: Box::new(response),
            }),
            true,
        ),
        Ok(Err(error)) => (
            RuntimeEvent::AgentRemember(AgentRememberEvent::Failed {
                pane_id,
                observation_id,
                usage: error.provider_incurred_usage(),
                kind: provider_worker_error_kind(&error).to_string(),
                message: error.message().to_string(),
                provider_failure_json: error.provider_failure_json().map(str::to_string),
                provider_raw_text: error.provider_raw_text().map(str::to_string),
            }),
            false,
        ),
        Err(error) => (
            RuntimeEvent::AgentRemember(AgentRememberEvent::Failed {
                pane_id,
                observation_id,
                usage: Default::default(),
                kind: "invalid_state".to_string(),
                message: provider_worker_join_failure(&error).to_string(),
                provider_failure_json: None,
                provider_raw_text: None,
            }),
            false,
        ),
    }
}

/// Converts a generated session-title worker result into a runtime event.
fn session_title_worker_event(
    conversation_id: String,
    attempt_id: String,
    result: std::result::Result<
        (AgentSessionTitleOutcome, mez_agent::ModelTokenUsage),
        tokio::task::JoinError,
    >,
) -> (RuntimeEvent, bool) {
    let (outcome, usage) = result.unwrap_or_else(|error| {
        use crate::session_title::SessionTitleFailureReason;
        let reason = if error.is_panic() {
            SessionTitleFailureReason::WorkerPanic
        } else if error.is_cancelled() {
            SessionTitleFailureReason::WorkerCancelled
        } else {
            SessionTitleFailureReason::WorkerJoinFailed
        };
        (
            AgentSessionTitleOutcome::Rejected(reason.as_str().to_string()),
            Default::default(),
        )
    });
    (
        RuntimeEvent::AgentSessionTitle(AgentSessionTitleEvent::WorkerSettled {
            conversation_id,
            attempt_id,
            usage,
            outcome,
        }),
        false,
    )
}

/// Inputs shared by the four concrete observed provider turn adapters. Provider
/// selection and the OpenAI-only previous-request choice remain at the caller.
struct ObservedTurnInputs<'a> {
    /// Dispatch-captured finite error policy; retained within this invocation.
    turn_limits: mez_agent::AgentTurnLimits,
    turn: &'a AgentTurnRecord,
    context: &'a mez_agent::AgentContext,
    allowed_actions: &'a Option<mez_agent::AllowedActionSet>,
    interaction_kind: Option<mez_agent::ModelInteractionKind>,
    model_profile: &'a ModelProfile,
    permissions: &'a dyn mez_agent::PermissionPlanning,
    subagent_scope: Option<&'a mez_agent::SubagentScopeDeclaration>,
    /// Whether the dispatch selected OS sandbox scope filtering.
    filter_delegated_paths: bool,
    available_mcp_servers: &'a [String],
    available_mcp_tools: &'a [mez_agent::McpPromptTool],
    memory_actions_enabled: bool,
    issue_actions_enabled: bool,
    progress: &'a Option<tokio::sync::mpsc::Sender<mez_agent::StreamingSayEvent>>,
}

/// Runs one concrete provider through the product observation and permission
/// adapters. The canonical turn runner still owns execution and failure policy.
async fn execute_observed_provider_turn<P: AsyncModelProvider>(
    provider: &P,
    observer: &ProviderWireRequestObserver,
    inputs: &ObservedTurnInputs<'_>,
    previous_request: Option<&ModelRequest>,
) -> Result<super::AgentTurnExecution> {
    let mut ledger = AgentTurnLedger::new(false);
    let provider =
        ObservedAsyncModelProvider::new(provider, observer, ProviderRequestPurpose::Execution);
    let runner = AgentTurnRunner {
        provider: &provider,
        model_profile: inputs.model_profile.clone(),
        permissions: inputs.permissions,
        subagent_scope: inputs.subagent_scope,
        subagent_scope_enforcement: mez_agent::subagent_scope_enforcement(
            inputs.filter_delegated_paths,
        ),
        available_mcp_servers: inputs.available_mcp_servers.to_vec(),
        available_mcp_tools: inputs.available_mcp_tools,
        memory_actions_enabled: inputs.memory_actions_enabled,
        issue_actions_enabled: inputs.issue_actions_enabled,
    };
    runner
        .run_turn_with_budget_deadline(
            &mut ledger,
            inputs.turn.clone(),
            inputs.context,
            inputs.allowed_actions.clone(),
            inputs.interaction_kind,
            previous_request,
            inputs.progress.clone(),
            inputs.turn_limits,
            observer.budget_deadline(),
        )
        .await
}

/// Runs the execute runtime agent provider dispatch operation for this subsystem.
///
/// The function keeps parsing, state changes, and error propagation in
/// the owning module so callers receive typed results instead of relying
/// on duplicated control-flow logic.
#[cfg(test)]
async fn execute_runtime_agent_provider_dispatch(
    dispatch: RuntimeAgentProviderDispatch,
    output_progress_sender: Option<tokio::sync::mpsc::Sender<mez_agent::StreamingSayEvent>>,
    observation_sender: tokio::sync::mpsc::Sender<ProviderWireRequestObservation>,
    pending_observations: PendingProviderWireObservations,
) -> Result<RuntimeAgentProviderWorkerOutcome> {
    execute_runtime_agent_provider_dispatch_with_waiter(
        dispatch,
        output_progress_sender,
        observation_sender,
        pending_observations,
        None,
    )
    .await
}

async fn execute_runtime_agent_provider_dispatch_with_waiter(
    dispatch: RuntimeAgentProviderDispatch,
    output_progress_sender: Option<tokio::sync::mpsc::Sender<mez_agent::StreamingSayEvent>>,
    observation_sender: tokio::sync::mpsc::Sender<ProviderWireRequestObservation>,
    pending_observations: PendingProviderWireObservations,
    budget_waiter: Option<AsyncRuntimeSessionHandle>,
) -> Result<RuntimeAgentProviderWorkerOutcome> {
    let RuntimeAgentProviderDispatch {
        claim_generation,
        turn_limits,
        accounting_origin: _,
        budget_owner: _budget_owner,
        delivery: _,
        turn,
        context,
        allowed_actions,
        interaction_kind,
        model_profile,
        macro_judge_request,
        sandbox_failure_assessment_request,
        auto_sizing,
        auto_sizing_provider,
        provider,
        permission_policy,
        builtin_search_revision,
        sandbox_first_local_prompts,
        shell_classification,
        session_approvals,
        path_scopes,
        subagent_scope,
        available_mcp_servers,
        available_mcp_tools,
        memory_actions_enabled,
        issue_actions_enabled,
        macro_bridge_recipients,
        loop_turn: _,
    } = dispatch;
    if let Some(owner) = &_budget_owner {
        owner.validate_request(&turn.conversation_id)?;
    }
    let previous_request = context.previous_request().cloned();
    let context = context.into_agent_context();
    let routing_token_usage_by_model = std::collections::BTreeMap::new();
    let execution_observer = ProviderWireRequestObserver::new(
        turn.conversation_id.clone(),
        turn.pane_id.clone(),
        observation_sender,
    )
    .with_claim_generation(claim_generation)
    .with_pending_observations(pending_observations);
    let (execution_observer, completion_source) = match (_budget_owner.as_ref(), budget_waiter) {
        (Some(owner), Some(handle)) => {
            let clock = crate::integrations::agent::provider::budget_deadline::ProviderBudgetDeadline::default();
            let source = std::sync::Arc::new(
                budget_admission::BudgetRequestAdmission::new(owner.clone())
                    .with_waiter(handle, clock.clone()),
            );
            (
                execution_observer
                    .with_budget_deadline(clock)
                    .with_budget_receipt_source(source.clone())?,
                Some(source),
            )
        }
        (owner, _) => (
            budget_admission::install_request_source(execution_observer, owner)?,
            None,
        ),
    };
    let auxiliary_purpose = if sandbox_failure_assessment_request.is_some() {
        ProviderRequestPurpose::SandboxAssessment
    } else {
        ProviderRequestPurpose::MacroJudge
    };
    if let Some(mut request) = sandbox_failure_assessment_request.or(macro_judge_request) {
        request.allowed_actions = allowed_actions.clone().ok_or_else(|| {
            MezError::invalid_state("auxiliary request is missing its session action catalog")
        })?;
        let response = observed_dispatch_provider_request(
            &provider,
            &execution_observer,
            auxiliary_purpose,
            &request,
        )
        .await?;
        let settlement = if let Some(source) = &completion_source {
            Some(
                source
                    .wait_for_completion(&turn.agent_id, &turn.turn_id, claim_generation)
                    .await?,
            )
        } else {
            None
        };
        let execution = Box::new(super::AgentTurnExecution {
            request,
            response,
            latest_response_usage: Default::default(),
            routing_token_usage_by_model,
            action_results: Vec::new(),
            final_turn: false,
            terminal_state: AgentTurnState::Running,
        });
        return Ok(match settlement {
            Some(settlement) => {
                let settlement = settlement.bind_execution(&execution)?;
                RuntimeAgentProviderWorkerOutcome::SettledExecution(execution, settlement)
            }
            None => RuntimeAgentProviderWorkerOutcome::Execution(execution),
        });
    }
    if let Some(auto_sizing) = auto_sizing.as_ref() {
        let router_provider = if let Some(router_provider) = auto_sizing_provider.as_ref() {
            router_provider
        } else if auto_sizing.router_profile.provider == provider.provider_id() {
            &provider
        } else {
            return Err(MezError::invalid_state(format!(
                "auto-sizing router provider `{}` is unavailable",
                auto_sizing.router_profile.provider
            )));
        };
        let auto_sizing_execution = runtime_execute_observed_auto_sizing(
            router_provider,
            &execution_observer,
            auto_sizing,
            &turn,
            &context,
            allowed_actions.clone().ok_or_else(|| {
                MezError::invalid_state("auto-sizing request is missing its session action catalog")
            })?,
        )
        .await?;
        let selection = Box::new(auto_sizing_execution.into_routing_selection());
        return Ok(if let Some(source) = &completion_source {
            let settlement = source
                .wait_for_completion(&turn.agent_id, &turn.turn_id, claim_generation)
                .await?
                .bind_routing(&selection)?;
            RuntimeAgentProviderWorkerOutcome::SettledRoutingSelected(selection, settlement)
        } else {
            RuntimeAgentProviderWorkerOutcome::RoutingSelected(selection)
        });
    }
    let permissions = crate::security::permissions::ProductPermissionPlanning::new(
        &permission_policy,
        &session_approvals,
        path_scopes.as_ref(),
    )
    .with_shell_classification(&shell_classification)
    .with_sandbox_first_local_prompts(sandbox_first_local_prompts)
    .with_builtin_search_revision(builtin_search_revision)
    .with_macro_bridge_recipients(macro_bridge_recipients);
    let inputs = ObservedTurnInputs {
        turn_limits,
        turn: &turn,
        context: &context,
        allowed_actions: &allowed_actions,
        interaction_kind,
        model_profile: &model_profile,
        permissions: &permissions,
        subagent_scope: subagent_scope.as_ref(),
        filter_delegated_paths: sandbox_first_local_prompts,
        available_mcp_servers: &available_mcp_servers,
        available_mcp_tools: &available_mcp_tools,
        memory_actions_enabled,
        issue_actions_enabled,
        progress: &output_progress_sender,
    };
    let mut execution = match provider {
        RuntimeAgentProviderDispatchProvider::OpenAi(provider) => {
            execute_observed_provider_turn(
                &provider,
                &execution_observer,
                &inputs,
                previous_request.as_ref(),
            )
            .await?
        }
        RuntimeAgentProviderDispatchProvider::Anthropic(provider) => {
            execute_observed_provider_turn(&provider, &execution_observer, &inputs, None).await?
        }
        RuntimeAgentProviderDispatchProvider::DeepSeek(provider) => {
            execute_observed_provider_turn(&provider, &execution_observer, &inputs, None).await?
        }
        RuntimeAgentProviderDispatchProvider::OpenAiCompatible(provider) => {
            execute_observed_provider_turn(&provider, &execution_observer, &inputs, None).await?
        }
    };
    execution.routing_token_usage_by_model = routing_token_usage_by_model;
    let execution = Box::new(execution);
    Ok(if let Some(source) = &completion_source {
        let settlement = source
            .wait_for_completion(&turn.agent_id, &turn.turn_id, claim_generation)
            .await?
            .bind_execution(&execution)?;
        RuntimeAgentProviderWorkerOutcome::SettledExecution(execution, settlement)
    } else {
        RuntimeAgentProviderWorkerOutcome::Execution(execution)
    })
}

/// Executes one model-backed conversation compaction request.
#[cfg(test)]
async fn execute_runtime_agent_compaction_dispatch(
    dispatch: RuntimeAgentCompactionDispatch,
    observer: ProviderWireRequestObserver,
) -> Result<mez_agent::ModelResponse> {
    execute_runtime_agent_compaction_dispatch_with_waiter(dispatch, observer, None).await
}

/// Hold inside the original model wave; the actor conserves its admitted lease
/// and adopts a resumed watchdog before native authorization is reconsidered.
async fn execute_runtime_agent_compaction_dispatch_with_waiter(
    dispatch: RuntimeAgentCompactionDispatch,
    observer: ProviderWireRequestObserver,
    budget_waiter: Option<AsyncRuntimeSessionHandle>,
) -> Result<mez_agent::ModelResponse> {
    if !dispatch.delivery.producer_registered() {
        return Err(MezError::invalid_state(
            "compaction dispatch has no retained producer registration",
        ));
    }
    let RuntimeAgentCompactionDispatch {
        budget_owner: _budget_owner,
        delivery: _delivery,
        task,
        provider,
        provider_options,
        stream,
    } = dispatch;
    if let Some(owner) = &_budget_owner {
        owner.validate_request(&task.conversation_id)?;
    }
    let observer = match (_budget_owner.as_ref(), budget_waiter) {
        (Some(owner), Some(handle)) => {
            let clock = crate::integrations::agent::provider::budget_deadline::ProviderBudgetDeadline::default();
            observer
                .with_budget_deadline(clock.clone())
                .with_budget_receipt_source(std::sync::Arc::new(
                    budget_admission::BudgetRequestAdmission::new(owner.clone())
                        .with_waiter(handle, clock),
                ))?
        }
        (owner, _) => budget_admission::install_request_source(observer, owner)?,
    };
    let source = task.replay_source.as_ref().ok_or_else(|| {
        MezError::invalid_state("compaction dispatch lacks its frozen epoch source")
    })?;
    let api = task
        .compaction_request_shape
        .as_ref()
        .map(|shape| shape.0)
        .ok_or_else(|| {
            MezError::invalid_state("compaction dispatch lacks its frozen provider shape")
        })?;
    let shape = (api, provider_options, stream);
    match provider {
        RuntimeAgentProviderDispatchProvider::OpenAi(provider) => {
            let provider = ObservedAsyncModelProvider::new(
                &provider,
                &observer,
                ProviderRequestPurpose::Compaction,
            );
            source.execute_model_wave(&provider, &task, shape).await
        }
        RuntimeAgentProviderDispatchProvider::DeepSeek(provider) => {
            let provider = ObservedAsyncModelProvider::new(
                &provider,
                &observer,
                ProviderRequestPurpose::Compaction,
            );
            source.execute_model_wave(&provider, &task, shape).await
        }
        RuntimeAgentProviderDispatchProvider::Anthropic(provider) => {
            let provider = ObservedAsyncModelProvider::new(
                &provider,
                &observer,
                ProviderRequestPurpose::Compaction,
            );
            source.execute_model_wave(&provider, &task, shape).await
        }
        RuntimeAgentProviderDispatchProvider::OpenAiCompatible(provider) => {
            let provider = ObservedAsyncModelProvider::new(
                &provider,
                &observer,
                ProviderRequestPurpose::Compaction,
            );
            source.execute_model_wave(&provider, &task, shape).await
        }
    }
}

/// Executes one model-backed durable memory generation request.
#[cfg(test)]
async fn execute_runtime_agent_remember_dispatch(
    dispatch: RuntimeAgentRememberDispatch,
    observer: ProviderWireRequestObserver,
) -> Result<mez_agent::ModelResponse> {
    execute_runtime_agent_remember_dispatch_with_waiter(dispatch, observer, None).await
}

/// Monitored memory keeps this original future and finite provider allowance
/// through positive holds. Per-exchange HTTP deadlines remain independent;
/// direct fixtures without a monitored clock keep the no-wait refusal path.
async fn execute_runtime_agent_remember_dispatch_with_waiter(
    dispatch: RuntimeAgentRememberDispatch,
    observer: ProviderWireRequestObserver,
    budget_waiter: Option<AsyncRuntimeSessionHandle>,
) -> Result<mez_agent::ModelResponse> {
    execute_runtime_agent_remember_dispatch_with_allowance(
        dispatch,
        observer,
        budget_waiter,
        Duration::from_millis(mez_agent::DEFAULT_PROVIDER_TIMEOUT_MS),
    )
    .await
}

/// One original request-wide clock, including any adapter-internal exchanges.
/// Only actor-acknowledged nonwriting parks are excluded; neither a policy lift
/// nor a retry creates a fresh allowance. Tests shorten this existing allowance
/// without changing production HTTP deadlines or process-wide settings.
async fn execute_runtime_agent_remember_dispatch_with_allowance(
    dispatch: RuntimeAgentRememberDispatch,
    observer: ProviderWireRequestObserver,
    budget_waiter: Option<AsyncRuntimeSessionHandle>,
    allowance: Duration,
) -> Result<mez_agent::ModelResponse> {
    let RuntimeAgentRememberDispatch {
        budget_owner: _budget_owner,
        task,
        provider,
        ..
    } = dispatch;
    if let Some(owner) = &_budget_owner {
        owner.validate_request(&task.conversation_id)?;
    }
    let observer = match (_budget_owner.as_ref(), budget_waiter) {
        (Some(owner), Some(handle)) => {
            #[cfg(not(test))]
            let clock = crate::integrations::agent::provider::budget_deadline::ProviderBudgetDeadline::default();
            #[cfg(test)]
            let clock = observer.budget_deadline().cloned().unwrap_or_default();
            observer
                .with_budget_deadline(clock.clone())
                .with_budget_receipt_source(std::sync::Arc::new(
                    budget_admission::BudgetRequestAdmission::new(owner.clone())
                        .with_waiter(handle, clock),
                ))?
        }
        (owner, _) => budget_admission::install_request_source(observer, owner)?,
    };
    let request = observed_dispatch_provider_request(
        &provider,
        &observer,
        ProviderRequestPurpose::Memory,
        &task.request,
    );
    match observer.budget_deadline() {
        Some(clock) => clock.timeout(allowance, request).await.map_err(|()| {
            MezError::invalid_state(format!(
                "memory request exceeded original active allowance of {} ms",
                allowance.as_millis(),
            ))
        })?,
        None => request.await,
    }
}

/// Executes one turn-less generated session-title request.
///
/// The reply is sanitized here so only a bounded title or a stable bounded
/// reason crosses the worker boundary; raw provider text never crosses it.
#[cfg(test)]
async fn execute_runtime_agent_session_title_dispatch(
    dispatch: RuntimeAgentSessionTitleDispatch,
    observer: ProviderWireRequestObserver,
) -> (AgentSessionTitleOutcome, mez_agent::ModelTokenUsage) {
    execute_runtime_agent_session_title_dispatch_with_waiter(dispatch, observer, None).await
}

/// Retain this original title future through a positively nonwriting hold.
/// Direct fixtures without a monitored actor keep the existing refusal path.
async fn execute_runtime_agent_session_title_dispatch_with_waiter(
    dispatch: RuntimeAgentSessionTitleDispatch,
    observer: ProviderWireRequestObserver,
    budget_waiter: Option<AsyncRuntimeSessionHandle>,
) -> (AgentSessionTitleOutcome, mez_agent::ModelTokenUsage) {
    let RuntimeAgentSessionTitleDispatch {
        budget_owner: _budget_owner,
        task,
        provider,
    } = dispatch;
    if _budget_owner
        .as_ref()
        .is_some_and(|owner| owner.validate_request(&task.conversation_id).is_err())
    {
        return (
            AgentSessionTitleOutcome::Rejected("provider_error".into()),
            Default::default(),
        );
    }
    let installed = match (_budget_owner.as_ref(), budget_waiter) {
        (Some(owner), Some(handle)) => {
            let clock = crate::integrations::agent::provider::budget_deadline::ProviderBudgetDeadline::default();
            observer
                .with_budget_deadline(clock.clone())
                .with_budget_receipt_source(std::sync::Arc::new(
                    budget_admission::BudgetRequestAdmission::new(owner.clone())
                        .with_waiter(handle, clock),
                ))
        }
        (owner, _) => budget_admission::install_request_source(observer, owner),
    };
    session_title_response_outcome(
        observed_dispatch_provider_request(
            &provider,
            &match installed {
                Ok(observer) => observer,
                Err(_) => {
                    return (
                        AgentSessionTitleOutcome::Rejected("provider_error".into()),
                        Default::default(),
                    );
                }
            },
            ProviderRequestPurpose::Title,
            &task.request,
        )
        .await,
    )
}

/// Preserves incurred usage independently of bounded title sanitization.
fn session_title_response_outcome(
    result: Result<ModelResponse>,
) -> (AgentSessionTitleOutcome, mez_agent::ModelTokenUsage) {
    match result {
        Ok(response) => {
            let outcome =
                match crate::session_title::sanitize_generated_session_title(&response.raw_text) {
                    Ok(title) => AgentSessionTitleOutcome::Generated(title),
                    Err(rejection) => AgentSessionTitleOutcome::Rejected(
                        crate::session_title::SessionTitleFailureReason::from_rejection(rejection)
                            .as_str()
                            .to_string(),
                    ),
                };
            (outcome, response.usage)
        }
        Err(error) => {
            let usage = error.provider_incurred_usage();
            (
                AgentSessionTitleOutcome::Rejected(
                    session_title_failure_reason(&error).to_string(),
                ),
                usage,
            )
        }
    }
}

/// Returns the bounded failure reason for one provider title request error.
///
/// The reason is classified from the typed error: a typed HTTP phase timeout is
/// read from the structured failure payload, and the retry class separates an
/// exhausted output budget from a generic provider failure. Provider text is
/// never inspected, and no transport failure is reported as a sanitizer result.
fn session_title_failure_reason(error: &MezError) -> &'static str {
    use crate::session_title::SessionTitleFailureReason;

    if mez_agent::provider_failure_json_is_timeout(error.provider_failure_json()) {
        return SessionTitleFailureReason::Timeout.as_str();
    }
    match provider_error_retry_class(error) {
        ProviderErrorRetryClass::OutputLimit => SessionTitleFailureReason::OutputLimit.as_str(),
        _ => SessionTitleFailureReason::ProviderError.as_str(),
    }
}

/// Sends one provider request through the content-free observation wrapper.
async fn observed_provider_request<P: AsyncModelProvider>(
    provider: &P,
    observer: &ProviderWireRequestObserver,
    purpose: ProviderRequestPurpose,
    request: &ModelRequest,
) -> Result<ModelResponse> {
    ObservedAsyncModelProvider::new(provider, observer, purpose)
        .send_request_async(request)
        .await
}

/// Sends one request through any configured provider with observation enabled.
async fn observed_dispatch_provider_request(
    provider: &RuntimeAgentProviderDispatchProvider,
    observer: &ProviderWireRequestObserver,
    purpose: ProviderRequestPurpose,
    request: &ModelRequest,
) -> Result<ModelResponse> {
    match provider {
        RuntimeAgentProviderDispatchProvider::OpenAi(provider) => {
            observed_provider_request(provider, observer, purpose, request).await
        }
        RuntimeAgentProviderDispatchProvider::Anthropic(provider) => {
            observed_provider_request(provider, observer, purpose, request).await
        }
        RuntimeAgentProviderDispatchProvider::DeepSeek(provider) => {
            observed_provider_request(provider, observer, purpose, request).await
        }
        RuntimeAgentProviderDispatchProvider::OpenAiCompatible(provider) => {
            observed_provider_request(provider, observer, purpose, request).await
        }
    }
}

/// Executes one observed automatic-sizing request through any provider.
async fn runtime_execute_observed_auto_sizing(
    provider: &RuntimeAgentProviderDispatchProvider,
    observer: &ProviderWireRequestObserver,
    auto_sizing: &mez_agent::AutoSizingDispatch,
    turn: &AgentTurnRecord,
    context: &mez_agent::AgentContext,
    allowed_actions: mez_agent::AllowedActionSet,
) -> Result<mez_agent::AutoSizingExecution> {
    match provider {
        RuntimeAgentProviderDispatchProvider::OpenAi(provider) => {
            let provider = ObservedAsyncModelProvider::new(
                provider,
                observer,
                ProviderRequestPurpose::Routing,
            );
            runtime_execute_auto_sizing_with_async_provider(
                &provider,
                auto_sizing,
                turn,
                context,
                allowed_actions.clone(),
            )
            .await
        }
        RuntimeAgentProviderDispatchProvider::Anthropic(provider) => {
            let provider = ObservedAsyncModelProvider::new(
                provider,
                observer,
                ProviderRequestPurpose::Routing,
            );
            runtime_execute_auto_sizing_with_async_provider(
                &provider,
                auto_sizing,
                turn,
                context,
                allowed_actions.clone(),
            )
            .await
        }
        RuntimeAgentProviderDispatchProvider::DeepSeek(provider) => {
            let provider = ObservedAsyncModelProvider::new(
                provider,
                observer,
                ProviderRequestPurpose::Routing,
            );
            runtime_execute_auto_sizing_with_async_provider(
                &provider,
                auto_sizing,
                turn,
                context,
                allowed_actions.clone(),
            )
            .await
        }
        RuntimeAgentProviderDispatchProvider::OpenAiCompatible(provider) => {
            let provider = ObservedAsyncModelProvider::new(
                provider,
                observer,
                ProviderRequestPurpose::Routing,
            );
            runtime_execute_auto_sizing_with_async_provider(
                &provider,
                auto_sizing,
                turn,
                context,
                allowed_actions.clone(),
            )
            .await
        }
    }
}

/// Runs the provider worker error kind operation for this subsystem.
///
/// The function keeps parsing, state changes, and error propagation in
/// the owning module so callers receive typed results instead of relying
/// on duplicated control-flow logic.
fn provider_worker_error_kind(error: &MezError) -> &'static str {
    match error.kind() {
        MezErrorKind::InvalidArgs => "invalid_args",
        MezErrorKind::InvalidState => "invalid_state",
        MezErrorKind::Config => "config",
        MezErrorKind::Io => "io",
        MezErrorKind::Conflict => "conflict",
        MezErrorKind::NotFound => "not_found",
        MezErrorKind::Forbidden => "forbidden",
        MezErrorKind::RateLimited => "rate_limited",
        MezErrorKind::BudgetSuspended => "budget_suspended",
        MezErrorKind::NotImplemented => "not_implemented",
    }
}

#[cfg(test)]
pub(in crate::host::async_runtime) use tests::budget_receipts::{
    queue_independent_title, settle_independent_title_in_fixture,
};

/// Drives the original concrete provider monitor while the fixture services
/// actor ingress. Successful return includes the worker's unmodified event.
#[cfg(test)]
pub(in crate::host::async_runtime) async fn monitor_budget_dispatch_for_fixture(
    handle: AsyncRuntimeSessionHandle,
    dispatch: RuntimeAgentProviderDispatch,
    mut cancel: tokio::sync::watch::Receiver<bool>,
) -> Result<Option<RuntimeEvent>> {
    let agent = AgentId::opaque(dispatch.turn.agent_id.clone()).unwrap();
    let turn = dispatch.turn.turn_id.clone();
    let drains = ProviderObservationDrains::default();
    let result = tokio::select! {
        biased;
        _ = cancel.wait_for(|cancelled| *cancelled) => Ok(None),
        result = monitor_runtime_agent_provider_dispatch(
            handle.clone(),
            agent,
            turn,
            dispatch,
            drains.clone(),
        ) => result,
    };
    let pending: Vec<_> = drains.lock().unwrap().values().cloned().collect();
    for drain in pending {
        drain.abort.abort();
        drain.completed.observe().await;
        flush_pending_provider_observations(&handle, &drain.pending).await?;
    }
    result.map(|result| result.map(|(event, _)| event))
}

/// Runs and joins the exact issued native shell. The fixture controls when
/// its original result reaches the serialized actor. Progress presentation
/// stays local so actor request pumping cannot interrupt the owned join.
#[cfg(test)]
pub(in crate::host::async_runtime) async fn join_budget_shell_for_fixture(
    dispatch: RuntimeNativeShellDispatch,
) -> Result<RuntimeNativeShellOutcome> {
    let owner = NativeWorkerOwner::register(&dispatch)
        .ok_or_else(|| MezError::invalid_state("original native shell already owned"))?;
    let (progress, _receiver) = watch::channel(None);
    let result = async {
        owner
            .start(
                dispatch,
                progress,
                crate::runtime::execute_native_shell_dispatch_with_progress,
            )
            .await?;
        owner.join().await
    }
    .await;
    if let Err(error) = result {
        owner.retire("fixture native worker failed").await?;
        return Err(error);
    }
    owner.take_completed().await
}

#[cfg(all(test, target_os = "linux"))]
pub(crate) use tests::incomplete::prepare_audited_sibling;

/// Joins a real ordinary external worker through the production reaper while
/// the calling fixture controls delivery of the original actor callback.
#[cfg(test)]
pub(crate) async fn join_ordinary_external_worker_for_tests(
    handle: &AsyncRuntimeSessionHandle,
    dispatch: RuntimeApprovedExternalActionDispatch,
) -> Result<()> {
    assert!(dispatch.budget_custody.is_none());
    let mut workers = JoinSet::new();
    let mut owners = AgentProviderWorkerOwners::default();
    let mut report = AsyncAgentProviderPollReport {
        polls: 0,
        executions: 0,
        idle_polls: 0,
        terminal_state: crate::runtime::RuntimeLifecycleState::Running,
    };
    worker_ownership::spawn_owned_external_agent_worker(
        &mut workers,
        &mut owners,
        handle.clone(),
        dispatch,
    );
    let joined = workers
        .join_next_with_id()
        .await
        .expect("issued external worker");
    worker_ownership::record_agent_provider_driver_join(
        joined,
        handle,
        &mut report,
        &mut owners,
        &ProviderObservationDrains::default(),
        &mut workers,
    )
    .await?;
    assert!(workers.is_empty());
    assert!(owners.is_empty());
    Ok(())
}

/// Runs the provider driver with one already-claimed ordinary external action.
/// The same control socket must answer while the driver is live after the join.
#[cfg(test)]
pub(crate) async fn reap_ordinary_external_worker_for_tests(
    handle: &AsyncRuntimeSessionHandle,
    dispatch: RuntimeApprovedExternalActionDispatch,
    sibling: Option<(
        RuntimeSideEffect,
        crate::storage::transcript::AgentTranscriptStore,
    )>,
) -> Result<()> {
    assert!(dispatch.budget_custody.is_none());
    reap_seeded_external_worker_for_tests(
        handle,
        seed_external_worker_for_tests(handle, dispatch),
        sibling,
    )
    .await
}

/// Spawn once into the real driver's work state. A fixture may hold delivery
/// before starting supervision, but must never join or move the worker out.
#[cfg(test)]
async fn seed_external_worker_for_tests(
    handle: &AsyncRuntimeSessionHandle,
    dispatch: RuntimeApprovedExternalActionDispatch,
) -> (
    AgentProviderServiceRetirement,
    tokio::sync::oneshot::Receiver<()>,
) {
    let retirement = AgentProviderServiceRetirement::new(handle.clone());
    let work = retirement.work();
    let (reaped, observed) = tokio::sync::oneshot::channel();
    {
        let mut state = work.state.lock().await;
        let ProviderServiceState {
            workers,
            owners,
            seeded_workers_reaped,
            ..
        } = &mut *state;
        worker_ownership::spawn_owned_external_agent_worker(
            workers,
            owners,
            handle.clone(),
            dispatch,
        );
        assert_eq!(workers.len(), 1);
        *seeded_workers_reaped = Some(reaped);
    }
    (retirement, observed)
}

#[cfg(test)]
async fn reap_seeded_external_worker_for_tests(
    handle: &AsyncRuntimeSessionHandle,
    seed: impl Future<
        Output = (
            AgentProviderServiceRetirement,
            tokio::sync::oneshot::Receiver<()>,
        ),
    >,
    sibling: Option<(
        RuntimeSideEffect,
        crate::storage::transcript::AgentTranscriptStore,
    )>,
) -> Result<()> {
    use crate::control::ControlConnectionState;
    use crate::host::async_runtime::{
        AsyncRuntimeControlConnectionConfig, AsyncRuntimeService, AsyncRuntimeServiceExit,
        AsyncRuntimeSideEffectServiceConfig, build_async_persistence_side_effect_service,
        serve_async_runtime_control_connection_loop, supervise_async_runtime_services,
    };
    use tests::request_validation::try_round_trip;

    let (mut client, mut server) = tokio::net::UnixStream::pair()?;
    let config =
        AsyncRuntimeControlConnectionConfig::new(65536, crate::runtime::current_effective_uid())?;
    let mut connection = ControlConnectionState::new(true, true);
    let serve = serve_async_runtime_control_connection_loop(
        &mut server,
        handle,
        &mut connection,
        config,
        |served, _| served >= 2,
    );
    let exercise = async move {
        let before = try_round_trip(&mut client, r#"{"jsonrpc":"2.0","id":"init","method":"control/initialize","params":{"client_name":"mcp-refusal","requested_version":2,"requested_role":"primary","client":{"name":"mcp-refusal","interactive":true,"terminal":{"columns":80,"rows":24,"term":"xterm"}},"authentication":{"mechanism":"peer_credentials"}}}"#).await?;
        if before["id"] != "init" || before.get("error").is_some() {
            return Err(MezError::invalid_state(
                "MCP refusal control initialization failed",
            ));
        }
        // Ordinary delivery can reach the actor without the driver's join.
        // Poll its seed only after the control connection is established.
        let (retirement, observed) = seed.await;
        let work = retirement.work();
        let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
        let (exited, mut driver_exited) = tokio::sync::oneshot::channel();
        let driver_handle = handle.clone();
        let driver_retirement = retirement.clone();
        let mut provider =
            AsyncRuntimeService::new_auxiliary("external-refusal-provider", async move {
                driver_retirement
                    .start_driver(async move {
                        let result = run_async_agent_provider_service_owned(
                            &driver_handle,
                            AsyncAgentProviderServiceConfig::new(1)?,
                            |_, state| is_terminal_runtime_lifecycle_state(state),
                            work,
                        )
                        .await;
                        let _ = exited.send(());
                        let report = result?;
                        if report.executions != 0 {
                            return Err(MezError::invalid_state(
                                "unexpected provider execution after external refusal",
                            ));
                        }
                        Ok(report)
                    })
                    .await?;
                let report = driver_retirement.join_driver().await?;
                Ok(AsyncRuntimeServiceExit::completed(report.executions))
            });
        provider.agent_provider_retirement = Some(retirement);
        let writer = build_async_persistence_side_effect_service(
            "external-refusal-writer",
            handle.clone(),
            AsyncRuntimeSideEffectServiceConfig::default(),
        )?;
        let primary = AsyncRuntimeService::new("external-refusal-primary", std::future::pending());
        let timer = crate::host::async_runtime::build_async_runtime_timer_side_effect_service(
            "refusal-timer",
            handle.clone(),
            AsyncRuntimeSideEffectServiceConfig::default(),
            0,
        )?;
        let supervision =
            supervise_async_runtime_services(vec![provider, writer, timer, primary], async {
                let _ = stopped.await;
            });
        let probe = async {
            let result = tokio::time::timeout(Duration::from_secs(8), async {
                observed.await.map_err(|_| {
                    MezError::invalid_state("driver exited before successful external worker reap")
                })?;
                let archive = if let Some((effect, store)) = sibling {
                    Some(settle_external_refusal_sibling_for_tests(handle, effect, store).await?)
                } else {
                    None
                };
                let after = try_round_trip(
                    &mut client,
                    r#"{"jsonrpc":"2.0","id":"after","method":"session/get","params":{}}"#,
                )
                .await?;
                if after["id"] != "after" || after.get("error").is_some() {
                    return Err(MezError::invalid_state(
                        "MCP refusal control request failed after reap",
                    ));
                }
                Ok(archive)
            })
            .await;
            result.map_err(|_| MezError::invalid_state("post-reap control probe timed out"))?
        };
        tokio::pin!(supervision, probe);
        let result = tokio::select! {
            biased;
            report = &mut supervision => return report.and_then(|_| Err(MezError::invalid_state("supervision stopped before the post-reap probe"))),
            _ = &mut driver_exited => Err(MezError::invalid_state("provider driver exited before the post-reap probe")),
            result = &mut probe => result,
        };
        drop(stop);
        let report = supervision.await?;
        if let Some(archive) = result?
            && !archive.has_original_response()?
        {
            return Err(MezError::invalid_state(
                "original sibling response missing after writer retirement",
            ));
        }
        if !report.shutdown_requested
            || handle.lifecycle_state().await? != RuntimeLifecycleState::Running
        {
            return Err(MezError::invalid_state(
                "unexpected provider work or lifecycle after external reap",
            ));
        }
        Ok(())
    };
    // Bound even failure paths where supervised retirement cannot finish.
    let (result, served) = tokio::time::timeout(Duration::from_secs(12), async {
        tokio::join!(Box::pin(exercise), Box::pin(serve))
    })
    .await
    .map_err(|_| MezError::invalid_state("external worker and control exchange timed out"))?;
    result?;
    if served? != 2 {
        return Err(MezError::invalid_state(
            "MCP refusal control requests were not both served",
        ));
    }
    Ok(())
}

/// Original destination and turn for the live and post-retirement checks.
#[cfg(test)]
struct ExternalRefusalSiblingArchive {
    store: crate::storage::transcript::AgentTranscriptStore,
    conversation: String,
    turn: String,
}

#[cfg(test)]
impl ExternalRefusalSiblingArchive {
    fn has_original_response(&self) -> Result<bool> {
        use mez_agent::transcript::TranscriptRole;
        let rows = match self.store.inspect(&self.conversation) {
            Ok(rows) => rows,
            Err(error)
                if error.kind() == mez_transcript_store::TranscriptStoreErrorKind::NotFound =>
            {
                return Ok(false);
            }
            Err(error) => return Err(error.into()),
        };
        let mut responses = rows
            .iter()
            .filter(|row| row.turn_id == self.turn && row.role == TranscriptRole::Assistant);
        let Some(response) = responses.next() else {
            return Ok(false);
        };
        if responses.next().is_some() || !response.content.contains("healthy sibling completed") {
            return Err(MezError::invalid_state(
                "unexpected durable sibling response rows",
            ));
        }
        Ok(true)
    }
}

/// Release the exact already-audited response and require its live durable append.
#[cfg(test)]
async fn settle_external_refusal_sibling_for_tests(
    handle: &AsyncRuntimeSessionHandle,
    effect: RuntimeSideEffect,
    store: crate::storage::transcript::AgentTranscriptStore,
) -> Result<ExternalRefusalSiblingArchive> {
    let RuntimeSideEffect::SettleAgentProviderPersistence { work } = &effect else {
        return Err(MezError::invalid_state(
            "expected original sibling bookkeeping work",
        ));
    };
    let archive = ExternalRefusalSiblingArchive {
        store,
        turn: work.turn.turn_id.clone(),
        conversation: work.turn.conversation_id.clone(),
    };
    if !handle.agent_turn_is_running(&archive.turn).await?
        || handle.queue_runtime_side_effects(vec![effect]).await? != 1
    {
        return Err(MezError::invalid_state(
            "original sibling was not held for settlement",
        ));
    }
    loop {
        if archive.has_original_response()?
            && !handle.agent_turn_is_running(&archive.turn).await?
            && archive
                .store
                .pending_append_receipts()?
                .iter()
                .flatten()
                .all(|row| row.conversation_id != archive.conversation)
        {
            return Ok(archive);
        }
        sleep(Duration::from_millis(5)).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    mod auxiliary_actor_faults;
    mod auxiliary_containment;
    pub(super) mod budget_custody;
    pub(super) mod budget_receipts;
    mod compaction_waves;
    pub(super) mod incomplete;
    mod network_progress;
    pub(super) mod request_validation;

    /// The observed title worker preserves normalized incurred usage even when
    /// sanitization rejects the response. Neither branch exposes rejected text,
    /// and provider errors without reported usage cannot invent token expense.
    #[tokio::test]
    async fn title_worker_preserves_usage_independently_of_sanitization() {
        struct TitleProvider(&'static str);
        impl AsyncModelProvider for TitleProvider {
            fn provider_id(&self) -> &str {
                "test"
            }
            fn api_compatibility(&self) -> mez_agent::ProviderApiCompatibility {
                mez_agent::ProviderApiCompatibility::OpenAiResponses
            }
            fn send_request_async<'a>(
                &'a self,
                _request: &'a ModelRequest,
            ) -> std::pin::Pin<Box<dyn Future<Output = Result<ModelResponse>> + Send + 'a>>
            {
                Box::pin(async move {
                    Ok(ModelResponse {
                        provider: "test".into(),
                        model: "test".into(),
                        raw_text: self.0.into(),
                        usage: mez_agent::ModelTokenUsage {
                            input_tokens: 17,
                            output_tokens: 3,
                            ..Default::default()
                        },
                        latest_request_usage: None,
                        quota_usage: Vec::new(),
                        action_batch: None,
                        provider_transcript_events: Vec::new(),
                    })
                })
            }
        }
        let profile = ModelProfile {
            provider: "test".into(),
            model: "test".into(),
            ..Default::default()
        };
        let request = mez_agent::session_title::session_title_request(
            &profile,
            "agent-test",
            &mez_agent::session_title::SessionTitleGenerationInputs {
                objective: Some("inspect accounting"),
                ..Default::default()
            },
            mez_agent::AllowedActionSet::say_only(),
        );
        for (text, accepted) in [("Inspect the accounting ledger", true), ("", false)] {
            let (sender, mut receiver) = tokio::sync::mpsc::channel(8);
            let observer = ProviderWireRequestObserver::new("conversation-test", "%1", sender);
            let response = observed_provider_request(
                &TitleProvider(text),
                &observer,
                ProviderRequestPurpose::Title,
                &request,
            )
            .await;
            let (outcome, usage) = session_title_response_outcome(response);
            assert_eq!(usage.input_tokens, 17);
            assert_eq!(usage.output_tokens, 3);
            assert_eq!(
                matches!(outcome, AgentSessionTitleOutcome::Generated(_)),
                accepted
            );
            assert!(receiver.recv().await.unwrap().succeeded);
        }
        let (outcome, usage) =
            session_title_response_outcome(Err(MezError::invalid_state("fixture failure")));
        assert!(matches!(outcome, AgentSessionTitleOutcome::Rejected(_)));
        assert!(usage.is_zero());
        let reported = mez_agent::ModelTokenUsage {
            input_tokens: 13,
            output_tokens: 24,
            ..Default::default()
        };
        let error = MezError::invalid_state("output limit").with_provider_output_limit_state(
            mez_agent::ProviderOutputLimitState::new(
                "test",
                "openai-responses",
                "max_output_tokens",
                None,
                "",
                0,
                0,
                reported,
                mez_agent::ProviderOutputLimitContinuationDisposition::ContinueVisibleText,
            ),
        );
        assert_eq!(session_title_response_outcome(Err(error)).1, reported);
    }

    /// The shared observed runner forwards a prior request only when selected
    /// by the concrete dispatch branch, and preserves request observation.
    #[tokio::test]
    async fn observed_turn_executor_preserves_previous_request_selection() {
        use std::sync::Mutex;

        struct RecordingProvider(Mutex<Vec<bool>>);
        impl AsyncModelProvider for RecordingProvider {
            fn provider_id(&self) -> &str {
                "test"
            }
            fn api_compatibility(&self) -> mez_agent::ProviderApiCompatibility {
                mez_agent::ProviderApiCompatibility::OpenAiResponses
            }
            fn prepare_request_prefix_extension(
                &self,
                _request: &mut ModelRequest,
                previous: Option<&ModelRequest>,
            ) -> Result<()> {
                self.0.lock().unwrap().push(previous.is_some());
                Ok(())
            }
            fn send_request_async<'a>(
                &'a self,
                _request: &'a ModelRequest,
            ) -> std::pin::Pin<Box<dyn Future<Output = Result<ModelResponse>> + Send + 'a>>
            {
                Box::pin(async {
                    Ok(ModelResponse {
                        provider: "test".into(),
                        model: "test".into(),
                        raw_text: "finished".into(),
                        usage: Default::default(),
                        latest_request_usage: None,
                        quota_usage: Vec::new(),
                        action_batch: Some(mez_agent::MaapBatch {
                            rationale: "completed".into(),
                            actions: vec![mez_agent::AgentAction {
                                id: "say-1".into(),
                                payload: mez_agent::AgentActionPayload::Say {
                                    text: "finished".into(),
                                    status: mez_agent::SayStatus::Final,
                                    content_type: "text/plain; charset=utf-8".into(),
                                },
                            }],
                        }),
                        provider_transcript_events: Vec::new(),
                    })
                })
            }
        }
        let provider = RecordingProvider(Mutex::new(Vec::new()));
        let turn = AgentTurnRecord {
            turn_id: "turn-test".into(),
            conversation_id: "conversation-test".into(),
            agent_id: "agent-test".into(),
            pane_id: "%1".into(),
            trigger: mez_agent::AgentTurnTrigger::UserPrompt,
            started_at_unix_seconds: 2,
            deadline_at_unix_millis: 0,
            policy_profile: "default".into(),
            model_profile: "default".into(),
            parent_turn_id: None,
            state: AgentTurnState::Queued,
            cooperation_mode: None,
            initial_capability: None,
        };
        let context = mez_agent::AgentContext::new(vec![mez_agent::ContextBlock {
            source: ContextSourceKind::UserInstruction,
            placement: mez_agent::ContextPlacement::ConversationAppend,
            label: "user".into(),
            content: "reply".into(),
        }])
        .unwrap();
        let profile = ModelProfile {
            provider: "test".into(),
            model: "test".into(),
            ..Default::default()
        };
        let policy = mez_agent::permissions::PermissionPolicy::default();
        let approvals = mez_agent::permissions::SessionApprovalStore::default();
        let permissions =
            crate::security::permissions::ProductPermissionPlanning::new(&policy, &approvals, None);
        let allowed_actions = None;
        let progress = None;
        let inputs = ObservedTurnInputs {
            turn: &turn,
            context: &context,
            allowed_actions: &allowed_actions,
            interaction_kind: None,
            model_profile: &profile,
            permissions: &permissions,
            subagent_scope: None,
            filter_delegated_paths: false,
            available_mcp_servers: &[],
            available_mcp_tools: &[],
            memory_actions_enabled: false,
            issue_actions_enabled: false,
            progress: &progress,
            turn_limits: mez_agent::AgentTurnLimits::default(),
        };
        let (sender, mut receiver) = tokio::sync::mpsc::channel(8);
        let observer = ProviderWireRequestObserver::new("conversation-test", "%1", sender);
        let previous = crate::integrations::agent::context::assemble_model_request(
            &profile,
            provider.api_compatibility(),
            &turn,
            &context,
        )
        .unwrap();
        for baseline in [None, Some(&previous)] {
            let execution = execute_observed_provider_turn(&provider, &observer, &inputs, baseline)
                .await
                .unwrap();
            assert_eq!(execution.response.raw_text, "finished");
            let observation = receiver.recv().await.unwrap();
            assert_eq!(observation.purpose, ProviderRequestPurpose::Execution);
            assert!(observation.succeeded);
        }
        assert_eq!(*provider.0.lock().unwrap(), [false, true]);
    }

    /// A failing concrete provider retains the same typed error and produces
    /// an execution observation through the shared worker boundary.
    #[tokio::test]
    async fn observed_turn_executor_preserves_provider_failure() {
        struct FailingProvider;
        impl AsyncModelProvider for FailingProvider {
            fn provider_id(&self) -> &str {
                "test"
            }
            fn api_compatibility(&self) -> mez_agent::ProviderApiCompatibility {
                mez_agent::ProviderApiCompatibility::OpenAiResponses
            }
            fn send_request_async<'a>(
                &'a self,
                _request: &'a ModelRequest,
            ) -> std::pin::Pin<Box<dyn Future<Output = Result<ModelResponse>> + Send + 'a>>
            {
                Box::pin(async { Err(MezError::invalid_state("synthetic provider failure")) })
            }
        }
        let turn = AgentTurnRecord {
            turn_id: "turn-failure".into(),
            conversation_id: "conversation-failure".into(),
            agent_id: "agent-failure".into(),
            pane_id: "%1".into(),
            trigger: mez_agent::AgentTurnTrigger::UserPrompt,
            started_at_unix_seconds: 2,
            deadline_at_unix_millis: 0,
            policy_profile: "default".into(),
            model_profile: "default".into(),
            parent_turn_id: None,
            state: AgentTurnState::Queued,
            cooperation_mode: None,
            initial_capability: None,
        };
        let context = mez_agent::AgentContext::new(vec![mez_agent::ContextBlock {
            source: ContextSourceKind::UserInstruction,
            placement: mez_agent::ContextPlacement::ConversationAppend,
            label: "user".into(),
            content: "reply".into(),
        }])
        .unwrap();
        let profile = ModelProfile {
            provider: "test".into(),
            model: "test".into(),
            ..Default::default()
        };
        let policy = mez_agent::permissions::PermissionPolicy::default();
        let approvals = mez_agent::permissions::SessionApprovalStore::default();
        let permissions =
            crate::security::permissions::ProductPermissionPlanning::new(&policy, &approvals, None);
        let allowed_actions = None;
        let progress = None;
        let inputs = ObservedTurnInputs {
            turn: &turn,
            context: &context,
            allowed_actions: &allowed_actions,
            interaction_kind: None,
            model_profile: &profile,
            permissions: &permissions,
            subagent_scope: None,
            filter_delegated_paths: false,
            available_mcp_servers: &[],
            available_mcp_tools: &[],
            memory_actions_enabled: false,
            issue_actions_enabled: false,
            progress: &progress,
            turn_limits: mez_agent::AgentTurnLimits::default(),
        };
        let (sender, mut receiver) = tokio::sync::mpsc::channel(8);
        let observer = ProviderWireRequestObserver::new("conversation-failure", "%1", sender);
        let error = execute_observed_provider_turn(&FailingProvider, &observer, &inputs, None)
            .await
            .unwrap_err();
        assert!(
            error.message().contains("synthetic provider failure"),
            "{error:?}"
        );
        let observation = receiver.recv().await.unwrap();
        assert_eq!(observation.purpose, ProviderRequestPurpose::Execution);
        assert!(!observation.succeeded);
    }

    /// Verifies title failure reasons come from the typed error, not its text.
    #[test]
    fn session_title_failure_reason_classifies_typed_provider_errors() {
        let timeout = MezError::from(mez_agent::ProviderHttpError::timeout(
            mez_agent::ProviderHttpTimeoutPhase::FirstByte,
            100,
            "waiting for provider response body progress",
        ));
        assert_eq!(session_title_failure_reason(&timeout), "timeout");

        let output_limit = MezError::invalid_state("provider response stopped early")
            .with_provider_failure_json(r#"{"error": {"code": "max_tokens"}}"#);
        assert_eq!(session_title_failure_reason(&output_limit), "output_limit");

        // A message that merely mentions a timeout is not a typed timeout, and no
        // transport failure is reported with the sanitizer vocabulary.
        let unrelated = MezError::invalid_state(
            "provider HTTP request failed: connection reset while timeout=false",
        );
        assert_eq!(session_title_failure_reason(&unrelated), "provider_error");
    }

    /// Verifies adjacent deltas for one action share a bounded actor sequence
    /// point without crossing action or completion lifecycle barriers.
    #[test]
    fn streaming_say_progress_coalescing_preserves_barriers() {
        let mut events = Vec::new();
        push_coalesced_streaming_say_event(
            &mut events,
            mez_agent::StreamingSayEvent::ResponseStarted { response_index: 1 },
        );
        push_coalesced_streaming_say_event(
            &mut events,
            mez_agent::StreamingSayEvent::TextDelta {
                action_index: 0,
                text: "alpha ".to_string(),
            },
        );
        push_coalesced_streaming_say_event(
            &mut events,
            mez_agent::StreamingSayEvent::TextDelta {
                action_index: 0,
                text: "beta".to_string(),
            },
        );
        push_coalesced_streaming_say_event(
            &mut events,
            mez_agent::StreamingSayEvent::TextComplete { action_index: 0 },
        );
        push_coalesced_streaming_say_event(
            &mut events,
            mez_agent::StreamingSayEvent::ActionComplete { action_index: 0 },
        );
        push_coalesced_streaming_say_event(
            &mut events,
            mez_agent::StreamingSayEvent::TextDelta {
                action_index: 1,
                text: "gamma".to_string(),
            },
        );

        assert_eq!(
            events,
            vec![
                mez_agent::StreamingSayEvent::ResponseStarted { response_index: 1 },
                mez_agent::StreamingSayEvent::TextDelta {
                    action_index: 0,
                    text: "alpha beta".to_string(),
                },
                mez_agent::StreamingSayEvent::TextComplete { action_index: 0 },
                mez_agent::StreamingSayEvent::ActionComplete { action_index: 0 },
                mez_agent::StreamingSayEvent::TextDelta {
                    action_index: 1,
                    text: "gamma".to_string(),
                },
            ]
        );
    }

    /// Verifies outbound message payloads schedule projection when they
    /// contribute text or close an ordinal that can release buffered source.
    #[test]
    fn streaming_message_payload_deltas_change_projection() {
        assert!(streaming_presentation_event_changes_projection(
            &mez_agent::StreamingSayEvent::MessagePayloadDelta {
                action_index: 0,
                text: "partial payload".to_string(),
            }
        ));
        assert!(!streaming_presentation_event_changes_projection(
            &mez_agent::StreamingSayEvent::MessagePayloadDelta {
                action_index: 0,
                text: String::new(),
            }
        ));
        assert!(!streaming_presentation_event_changes_projection(
            &mez_agent::StreamingSayEvent::MessageStarted {
                action_index: 0,
                recipient: "agent-%2".to_string(),
                content_type: "text/plain; charset=utf-8".to_string(),
            }
        ));
        assert!(streaming_presentation_event_changes_projection(
            &mez_agent::StreamingSayEvent::MessagePayloadComplete { action_index: 0 }
        ));

        let mut events = Vec::new();
        for event in [
            mez_agent::StreamingSayEvent::MessagePayloadDelta {
                action_index: 0,
                text: "alpha ".to_string(),
            },
            mez_agent::StreamingSayEvent::MessagePayloadDelta {
                action_index: 0,
                text: "beta".to_string(),
            },
            mez_agent::StreamingSayEvent::MessagePayloadComplete { action_index: 0 },
            mez_agent::StreamingSayEvent::MessagePayloadDelta {
                action_index: 1,
                text: "gamma".to_string(),
            },
        ] {
            push_coalesced_streaming_say_event(&mut events, event);
        }
        assert_eq!(
            events,
            vec![
                mez_agent::StreamingSayEvent::MessagePayloadDelta {
                    action_index: 0,
                    text: "alpha beta".to_string(),
                },
                mez_agent::StreamingSayEvent::MessagePayloadComplete { action_index: 0 },
                mez_agent::StreamingSayEvent::MessagePayloadDelta {
                    action_index: 1,
                    text: "gamma".to_string(),
                },
            ]
        );
    }

    /// Verifies provider progress latency is attributed first to TTFB and then
    /// to bounded inter-chunk intervals using deterministic monotonic instants.
    #[test]
    fn provider_latency_tracker_attributes_progress_phases() {
        let started_at = Instant::now();
        let mut tracker = ProviderLatencyTracker::new(started_at);

        assert_eq!(
            tracker.observe_progress(started_at + Duration::from_millis(7)),
            (
                crate::host::async_runtime::AsyncRuntimeLatencyPhase::ProviderTtfb,
                7,
            )
        );
        assert_eq!(
            tracker.observe_progress(started_at + Duration::from_millis(11)),
            (
                crate::host::async_runtime::AsyncRuntimeLatencyPhase::ProviderChunkInterval,
                4,
            )
        );
        assert_eq!(
            tracker.total_elapsed_ms(started_at + Duration::from_millis(20)),
            20
        );
    }

    /// Real blocking-pool panic and pre-start cancellation must expose only a
    /// fixed native join category. This classifier control owns no native child
    /// and makes no claim that an already-started blocking task can be aborted.
    #[test]
    fn native_worker_join_messages_exclude_payloads_and_distinguish_cancellation() {
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        };
        let runtime = tokio::runtime::Builder::new_current_thread()
            .max_blocking_threads(1)
            .enable_all()
            .build()
            .unwrap();
        let panic = runtime.block_on(async {
            tokio::task::spawn_blocking(|| panic!("private native worker payload"))
                .await
                .unwrap_err()
        });
        assert_eq!(
            native_worker_join_failure(&panic),
            "native shell worker join failed: panic"
        );
        let (ready, started) = std::sync::mpsc::channel();
        let (release, released) = std::sync::mpsc::channel();
        let blocker = runtime.spawn_blocking(move || {
            ready.send(()).unwrap();
            released.recv_timeout(Duration::from_secs(5)).unwrap();
        });
        started.recv_timeout(Duration::from_secs(5)).unwrap();
        let evaluated = Arc::new(AtomicUsize::new(0));
        let queued_evaluated = evaluated.clone();
        let queued = runtime.spawn_blocking(move || {
            queued_evaluated.fetch_add(1, Ordering::SeqCst);
        });
        queued.abort();
        release.send(()).unwrap();
        let cancelled = runtime.block_on(async {
            blocker.await.unwrap();
            queued.await.unwrap_err()
        });
        assert!(cancelled.is_cancelled());
        assert_eq!(evaluated.load(Ordering::SeqCst), 0);
        assert_eq!(
            native_worker_join_failure(&cancelled),
            "native shell worker join failed: cancelled"
        );
    }

    /// Verifies a provider execution panic becomes a failed-turn event rather
    /// than escaping the monitor task that owns daemon service supervision.
    /// Every monitor exit path must abort its nested request, including errors
    /// and outer-task cancellation, rather than detaching a live network task.
    #[tokio::test]
    async fn provider_worker_owner_drop_aborts_nested_request() {
        let (ready_sender, ready_receiver) = tokio::sync::oneshot::channel();
        let (dropped_sender, dropped_receiver) = tokio::sync::oneshot::channel();
        struct DropSignal(Option<tokio::sync::oneshot::Sender<()>>);
        impl Drop for DropSignal {
            fn drop(&mut self) {
                if let Some(sender) = self.0.take() {
                    let _ = sender.send(());
                }
            }
        }
        let worker = tokio::spawn(async move {
            let _signal = DropSignal(Some(dropped_sender));
            let _ = ready_sender.send(());
            std::future::pending::<()>().await;
        });
        let owner = AbortProviderWorkerOnDrop(worker.abort_handle());
        ready_receiver.await.unwrap();
        drop(owner);
        tokio::time::timeout(Duration::from_secs(1), dropped_receiver)
            .await
            .unwrap()
            .unwrap();
        assert!(worker.await.unwrap_err().is_cancelled());
    }

    /// Verifies a provider execution panic becomes a failed-turn event rather
    /// than escaping the monitor task that owns daemon service supervision.
    #[tokio::test]
    async fn provider_worker_panic_becomes_failed_turn_event() {
        let worker: tokio::task::JoinHandle<Result<RuntimeAgentProviderWorkerOutcome>> =
            tokio::spawn(async {
                panic!("injected provider execution panic");
            });

        let (event, completed) = provider_worker_event(
            AgentId::opaque("agent-panic").unwrap(),
            "turn-panic".to_string(),
            7,
            worker.await,
        );

        assert!(!completed);
        let RuntimeEvent::AgentProvider(AgentProviderEvent::Failed {
            agent_id,
            turn_id,
            claim_generation,
            kind,
            message,
            provider_failure_json,
            provider_raw_text,
            provider_output_limit_state,
        }) = event
        else {
            panic!("provider panic should produce a failed event");
        };
        assert_eq!(agent_id.as_str(), "agent-panic");
        assert_eq!(turn_id, "turn-panic");
        assert_eq!(claim_generation, 7);
        assert_eq!(kind, "invalid_state");
        assert_eq!(message, "provider worker join failed: panic");
        assert!(provider_failure_json.is_none());
        assert!(provider_raw_text.is_none());
        assert!(provider_output_limit_state.is_none());
    }

    /// Verifies a deferred command worker panic becomes a command-local failure
    /// instead of disappearing or terminating provider-service supervision.
    #[tokio::test]
    async fn deferred_command_worker_panic_becomes_failed_outcome() {
        let worker = tokio::spawn(async {
            panic!("injected deferred command panic");
        });
        let outcome =
            bounded_deferred_agent_command_outcome(Duration::from_secs(1), "list-skills", worker)
                .await;

        let RuntimeAgentCommandAsyncOutcome::Failed { message, kind } = outcome else {
            panic!("a panicked deferred command must fail");
        };
        assert_eq!(kind, MezErrorKind::InvalidState);
        assert!(message.contains("worker join failed"), "{message}");
    }

    /// Verifies a stalled deferred command reaches a bounded terminal failure
    /// without depending on scheduler timing or a real blocking store read.
    #[tokio::test]
    async fn deferred_command_worker_deadline_becomes_failed_outcome() {
        let outcome = bounded_deferred_agent_command_outcome(
            Duration::ZERO,
            "list-skills",
            std::future::pending(),
        )
        .await;

        let RuntimeAgentCommandAsyncOutcome::Failed { message, kind } = outcome else {
            panic!("a timed-out deferred command must fail");
        };
        assert_eq!(kind, MezErrorKind::InvalidState);
        assert!(message.contains("exceeded its 0 ms deadline"), "{message}");
    }
}
