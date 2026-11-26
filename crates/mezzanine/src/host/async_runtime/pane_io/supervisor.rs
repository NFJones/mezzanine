//! Pane worker construction, cooperative stop and observed native completion.
//!
//! The actor remains the generation/state authority. Workers exclusively own
//! PTY I/O, and every consuming return settles its native backend. Supervisor
//! stop wakes the existing loop rather than cancelling an in-progress native
//! wait. If the bounded join cannot settle, it returns an unproven error and
//! child guards return to the independently retained session owner; abort/join
//! is never presented as native reap evidence.

use super::helpers::{
    deliver_joined_pane_retirement, drain_completed_pane_process_workers,
    drain_pane_process_workers, is_terminal_pane_supervisor_error,
    record_joined_pane_process_worker, spawn_owned_pane_process_worker,
    wait_for_pane_process_supervisor_wakeup,
};
#[cfg(test)]
use super::{
    AsyncPaneProcessDriver, AsyncPaneProcessIo, AsyncPaneProcessServiceConfig,
    run_async_pane_process_service,
};
use super::{
    AsyncPaneProcessSupervisorServiceConfig, AsyncPaneProcessSupervisorServiceReport,
    AsyncPaneProcessWorkerOutcome, AsyncRuntimeService, AsyncRuntimeServiceExit,
    AsyncRuntimeSessionHandle, HashSet, JoinSet, PaneProcessInstance, Result,
    RuntimeLifecycleState, is_terminal_runtime_lifecycle_state,
};

/// Builds an auxiliary service for the combined async pane process path.
#[cfg(test)]
#[allow(
    dead_code,
    reason = "test-only adapter retained for focused boundary coverage"
)]
pub fn build_async_pane_process_service<B>(
    name: impl Into<String>,
    handle: AsyncRuntimeSessionHandle,
    mut driver: AsyncPaneProcessDriver<B>,
    config: AsyncPaneProcessServiceConfig,
) -> Result<AsyncRuntimeService>
where
    B: AsyncPaneProcessIo + Send + 'static,
{
    config.validate()?;
    Ok(AsyncRuntimeService::new_auxiliary(name, async move {
        let report = run_async_pane_process_service(&handle, &mut driver, config, |_, state| {
            is_terminal_runtime_lifecycle_state(state)
        })
        .await?;
        let work_units = report.drained.saturating_add(report.exit_events);
        if is_terminal_runtime_lifecycle_state(report.terminal_state) {
            Ok(AsyncRuntimeServiceExit::shutdown(work_units))
        } else {
            Ok(AsyncRuntimeServiceExit::completed(work_units))
        }
    }))
}

/// Runs the daemon pane-process supervisor until stopped.
///
/// The supervisor claims any manager-owned running pane processes through the
/// actor and immediately moves each claimed process into a combined async pane
/// worker. Each worker owns its pane backend until the pane exits or the daemon
/// enters a terminal lifecycle state.
pub async fn run_async_pane_process_supervisor_service<F>(
    handle: AsyncRuntimeSessionHandle,
    config: AsyncPaneProcessSupervisorServiceConfig,
    should_stop: F,
) -> Result<AsyncPaneProcessSupervisorServiceReport>
where
    F: FnMut(u64, RuntimeLifecycleState) -> bool,
{
    run_pane_process_supervisor(
        handle,
        config,
        should_stop,
        #[cfg(test)]
        None,
    )
    .await
}

/// Gives only the original supervisor a fixture-owned cooperative-stop wake.
/// This test-only adapter leaves the public production API and default path
/// unchanged; workers never receive or consume this notification port.
#[cfg(test)]
pub(crate) async fn run_fixture_pane_process_supervisor<F>(
    handle: AsyncRuntimeSessionHandle,
    config: AsyncPaneProcessSupervisorServiceConfig,
    should_stop: F,
    stop_wake: std::sync::Arc<tokio::sync::Notify>,
) -> Result<AsyncPaneProcessSupervisorServiceReport>
where
    F: FnMut(u64, RuntimeLifecycleState) -> bool,
{
    run_pane_process_supervisor(handle, config, should_stop, Some(&stop_wake)).await
}

/// Retains the original supervisor loop and consuming worker-drain semantics.
/// Optional fixture wake observation exists only in test builds and only around
/// the idle supervisor wait, never around an in-progress worker/native operation.
async fn run_pane_process_supervisor<F>(
    handle: AsyncRuntimeSessionHandle,
    config: AsyncPaneProcessSupervisorServiceConfig,
    mut should_stop: F,
    #[cfg(test)] stop_wake: Option<&tokio::sync::Notify>,
) -> Result<AsyncPaneProcessSupervisorServiceReport>
where
    F: FnMut(u64, RuntimeLifecycleState) -> bool,
{
    config.validate()?;
    let mut lifecycle_watcher = handle.lifecycle_state_watcher();
    let mut side_effect_watcher = handle.side_effect_delivery_watcher();
    let mut report = AsyncPaneProcessSupervisorServiceReport::new(*lifecycle_watcher.borrow());
    let mut active_panes = HashSet::<PaneProcessInstance>::new();
    let mut workers =
        JoinSet::<Result<(PaneProcessInstance, AsyncPaneProcessWorkerOutcome)>>::new();
    let (stop, stop_rx) = super::watch::channel(false);
    let result: Result<()> = async {
        while report.polls < config.max_polls {
            let state = *lifecycle_watcher.borrow_and_update();
            report.terminal_state = state;
            drain_completed_pane_process_workers(
                &mut workers,
                &mut active_panes,
                &mut report,
                &handle,
            )
            .await?;
            if is_terminal_runtime_lifecycle_state(state) || should_stop(report.polls, state) {
                break;
            }
            report.polls = report.polls.saturating_add(1);
            let mut made_progress = false;
            let processes = match handle
                .take_running_pane_process_instances_for_adapter(config.take_limit)
                .await
            {
                Ok(processes) => processes,
                Err(error) if is_terminal_pane_supervisor_error(&error) => break,
                Err(error) => return Err(error),
            };
            for (instance, process) in processes {
                active_panes.insert(instance.clone());
                spawn_owned_pane_process_worker(
                    &mut workers,
                    handle.clone(),
                    instance,
                    process,
                    config.pane_service,
                    stop_rx.clone(),
                )?;
                report.spawned_workers = report.spawned_workers.saturating_add(1);
                made_progress = true;
            }
            drain_completed_pane_process_workers(
                &mut workers,
                &mut active_panes,
                &mut report,
                &handle,
            )
            .await?;
            if is_terminal_runtime_lifecycle_state(report.terminal_state) {
                break;
            }
            if !made_progress && report.polls < config.max_polls {
                let bounded_idle = (config.max_polls != u64::MAX).then_some(config.idle_interval);
                let event = wait_for_pane_process_supervisor_wakeup(
                    &handle,
                    &mut workers,
                    &mut lifecycle_watcher,
                    &mut side_effect_watcher,
                    bounded_idle,
                );
                #[cfg(test)]
                let joined = wait_for_fixture_supervisor_event_or_stop(stop_wake, event).await;
                #[cfg(not(test))]
                let joined = event.await;
                if let Some(joined) = joined
                    && let Some(receipt) =
                        record_joined_pane_process_worker(joined, &mut active_panes, &mut report)?
                {
                    deliver_joined_pane_retirement(&handle, receipt).await?;
                }
            }
        }
        Ok(())
    }
    .await;
    let _ = stop.send(true);
    let settled =
        drain_pane_process_workers(&mut workers, &mut active_panes, &mut report, Some(&handle))
            .await;
    match (result, settled) {
        (Ok(()), Ok(())) => {}
        (Err(primary), Ok(())) => return Err(primary),
        (Ok(()), Err(cleanup)) => return Err(cleanup),
        (Err(primary), Err(cleanup)) => {
            return Err(super::MezError::new(
                primary.kind(),
                format!(
                    "{}; pane worker cleanup also failed: {cleanup}",
                    primary.message()
                ),
            ));
        }
    }
    report.terminal_state = *lifecycle_watcher.borrow();
    Ok(report)
}

/// Wakes only the fixture's original supervisor, including before registration.
/// This selects only around its idle event/join wait: spawned workers and their
/// original native waits stay owned and polled. A wake merely re-enters the loop
/// to recheck stop intent and drain outcomes; it is not successful settlement.
/// No dedicated port means exactly the original event-only wait.
#[cfg(test)]
pub(crate) async fn wait_for_fixture_supervisor_event_or_stop<T>(
    stop_wake: Option<&tokio::sync::Notify>,
    event: impl std::future::Future<Output = Option<T>>,
) -> Option<T> {
    match stop_wake {
        Some(stop_wake) => {
            tokio::select! {
                biased;
                _ = stop_wake.notified() => None,
                event = event => event,
            }
        }
        None => event.await,
    }
}

/// Builds the production dynamic pane-process supervisor service.
pub fn build_async_pane_process_supervisor_service(
    name: impl Into<String>,
    handle: AsyncRuntimeSessionHandle,
    config: AsyncPaneProcessSupervisorServiceConfig,
) -> Result<AsyncRuntimeService> {
    config.validate()?;
    Ok(AsyncRuntimeService::new_auxiliary(name, async move {
        let report = match run_async_pane_process_supervisor_service(handle, config, |_, state| {
            is_terminal_runtime_lifecycle_state(state)
        })
        .await
        {
            Ok(report) => report,
            Err(error) if is_terminal_pane_supervisor_error(&error) => {
                return Ok(AsyncRuntimeServiceExit::completed(0));
            }
            Err(error) => return Err(error),
        };
        let work_units = report
            .spawned_workers
            .saturating_add(report.completed_workers)
            .saturating_add(report.failed_workers);
        Ok(AsyncRuntimeServiceExit::completed(work_units))
    }))
}
