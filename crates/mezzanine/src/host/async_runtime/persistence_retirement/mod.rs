//! Actual ordered-writer custody across service-wrapper and cleanup cancellation.
//!
//! The supervisor binds typed dependencies before spawning any service wrapper.
//! Its own dependency spans all retained producer retirement; provider work also
//! retains a same-actor dependency independently of the outer supervisor future.
//! The actual writer captures only work control, never its handle owner. Joins
//! borrow the original handle and cache its result, so lost observers neither
//! restart writes nor detach a handle during ordinary supervised retirement.
//! Last-owner drop requests stop only; it is not an observed drain/join receipt.

mod provider_phase;
pub(super) use provider_phase::ProviderPhaseCustody;
pub(super) use provider_phase::execute_ordered_fork;

use super::side_effects::{
    AsyncPersistenceSideEffectServiceReport, AsyncRuntimeSideEffectServiceConfig,
    run_async_persistence_side_effect_service_with_retirement,
};
use super::{
    AsyncRuntimeServiceExit, AsyncRuntimeSessionHandle, MezError, Result,
    is_terminal_runtime_lifecycle_state,
};
use futures_util::FutureExt;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, AtomicUsize, Ordering},
};

/// Writer inputs/control, deliberately separate from the actual handle owner.
struct PersistenceWork {
    /// Original actor, never a same-name replacement or another session writer.
    handle: AsyncRuntimeSessionHandle,
    /// Original normal-service drain budget; cleanup does not renew action budgets.
    config: AsyncRuntimeSideEffectServiceConfig,
    /// Stop permits the final drain only after all admitted publishers retire.
    stop: AtomicBool,
    /// Exact live dependency leases, including the supervisor retirement barrier.
    dependents: AtomicUsize,
    /// Normal poll/lifecycle completion can release the wrapper during cleanup.
    normal_complete: tokio::sync::watch::Sender<bool>,
    /// First actual driver failure, observed before dependent retirement waits.
    failure: Mutex<Option<MezError>>,
    /// One original provider phase survives actual driver exit, not only wrapper loss.
    provider_phase: ProviderPhaseCustody,
    /// Cancels a contended lock wait without closing admission for live publishers.
    stop_bookkeeping_lock_wait: Arc<AtomicBool>,
    /// Closes reader admission after publisher retirement or writer loss.
    stop_reader: AtomicBool,
    bookkeeping_phase: ProviderPhaseCustody,
    bookkeeping_report: Mutex<provider_phase::PhaseReport>,
    bookkeeping_failure: Mutex<Option<MezError>>,
    #[cfg(test)]
    bookkeeping_start_gate: Mutex<Option<tokio::sync::oneshot::Receiver<()>>>,
}

/// Actual running handle or its observed historical result.
enum PersistenceDriverState {
    /// No writer task exists; supervisor starts it before wrappers can be aborted.
    Unstarted,
    /// Never moved out of shared custody across an await.
    Running(tokio::task::JoinHandle<Result<AsyncPersistenceSideEffectServiceReport>>),
    /// Cached actual join, including failure, independently of wrapper observation.
    Joined(Result<AsyncPersistenceSideEffectServiceReport>),
}

/// External handle owner; its actual task captures only separate work control.
struct PersistenceDriver {
    /// Short synchronous start gate; never held across a join or actor operation.
    started: Mutex<bool>,
    /// Actual task and result remain available after cancelled join observers.
    state: tokio::sync::Mutex<PersistenceDriverState>,
    reader: tokio::sync::Mutex<Option<tokio::task::JoinHandle<()>>>,
    reader_panicked: AtomicBool,
    /// Original writer and dependency control shared with its task.
    work: Arc<PersistenceWork>,
    /// Actual task cancellation control independent of a borrowed join handle.
    #[cfg(all(test, target_os = "linux"))]
    abort: Mutex<Option<tokio::task::AbortHandle>>,
}
impl Drop for PersistenceDriver {
    /// Last-owner loss requests a final drain; dropping a handle proves no join.
    fn drop(&mut self) {
        self.work.stop.store(true, Ordering::Release);
        self.work
            .stop_bookkeeping_lock_wait
            .store(true, Ordering::Release);
        self.work.stop_reader.store(true, Ordering::Release);
    }
}

/// Shared actual persistence driver, retained outside its abortable wrapper.
#[derive(Clone)]
pub(super) struct PersistenceServiceRetirement(Arc<PersistenceDriver>);
impl std::fmt::Debug for PersistenceServiceRetirement {
    /// Never prints actor identity, paths, source bytes or allocation addresses.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("PersistenceServiceRetirement")
    }
}

/// One non-cloneable publisher lifetime; grants neither write nor replay rights.
pub(super) struct PersistenceDependency {
    /// Keeps both the actual handle and original actor writer in root custody.
    writer: PersistenceServiceRetirement,
}
impl std::fmt::Debug for PersistenceDependency {
    /// Dependency debug output carries no source or actor authority data.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("PersistenceDependency")
    }
}
impl PersistenceDependency {
    /// Requests drain-only operation before waiting on this publisher's joins.
    pub(super) fn request_stop(&self) {
        self.writer.request_stop();
    }

    /// Reads the original writer's observed failure without asserting storage
    /// success or invalidating an already completed historical transfer.
    pub(super) fn failure(&self) -> Result<Option<MezError>> {
        self.writer.observe_completed_nonblocking()?;
        self.writer
            .0
            .work
            .failure
            .lock()
            .map(|failure| failure.clone())
            .map_err(|_| MezError::invalid_state("persistence failure custody lock poisoned"))
    }
}

impl Drop for PersistenceDependency {
    /// Exactly one decrement matches this lease's checked increment.
    fn drop(&mut self) {
        self.writer.0.work.dependents.fetch_sub(1, Ordering::AcqRel);
    }
}

impl PersistenceServiceRetirement {
    /// Captures a validated builder's original writer without spawning work.
    pub(super) fn new(
        handle: AsyncRuntimeSessionHandle,
        config: AsyncRuntimeSideEffectServiceConfig,
    ) -> Self {
        let (normal_complete, _) = tokio::sync::watch::channel(false);
        Self(Arc::new(PersistenceDriver {
            started: Mutex::new(false),
            state: tokio::sync::Mutex::new(PersistenceDriverState::Unstarted),
            reader: tokio::sync::Mutex::new(None),
            reader_panicked: AtomicBool::new(false),
            #[cfg(all(test, target_os = "linux"))]
            abort: Mutex::new(None),
            work: Arc::new(PersistenceWork {
                handle,
                config,
                stop: AtomicBool::new(false),
                dependents: AtomicUsize::new(0),
                normal_complete,
                failure: Mutex::new(None),
                provider_phase: ProviderPhaseCustody::default(),
                stop_bookkeeping_lock_wait: Arc::new(AtomicBool::new(false)),
                stop_reader: AtomicBool::new(false),
                bookkeeping_phase: ProviderPhaseCustody::default(),
                bookkeeping_report: Mutex::new(provider_phase::PhaseReport::default()),
                bookkeeping_failure: Mutex::new(None),
                #[cfg(test)]
                bookkeeping_start_gate: Mutex::new(None),
            }),
        }))
    }

    /// Compares actual admission allocation, never session labels or store paths.
    pub(super) fn same_actor(&self, handle: &AsyncRuntimeSessionHandle) -> bool {
        Arc::ptr_eq(&self.0.work.handle.sender.ingress, &handle.sender.ingress)
    }

    /// Tests exact writer actor identity before sole-writer registration.
    pub(super) fn same_writer_actor(&self, other: &Self) -> bool {
        self.same_actor(&other.0.work.handle)
    }

    /// Registers one bounded lifetime before starting any supervised wrapper.
    pub(super) fn dependency(&self) -> Result<PersistenceDependency> {
        let started = self
            .0
            .started
            .lock()
            .map_err(|_| MezError::invalid_state("persistence driver start lock poisoned"))?;
        if *started || self.0.work.stop.load(Ordering::Acquire) {
            return Err(MezError::invalid_state(
                "persistence dependencies must register before writer start",
            ));
        }
        self.0
            .work
            .dependents
            .try_update(Ordering::AcqRel, Ordering::Acquire, |count| {
                count.checked_add(1)
            })
            .map_err(|_| MezError::invalid_state("persistence dependency count overflow"))?;
        Ok(PersistenceDependency {
            writer: self.clone(),
        })
    }

    /// Starts the sole actual writer synchronously, including pre-poll shutdown.
    /// Join paths always call this gate before locking the asynchronous state.
    pub(super) fn start(&self) -> Result<()> {
        self.start_with_bookkeeping_reader(true)
    }

    /// Test control for the same writer fallback that production uses whenever
    /// the independent reader is unavailable.
    #[cfg(test)]
    pub(super) fn start_ordered_only_for_tests(&self) -> Result<()> {
        self.start_with_bookkeeping_reader(false)
    }

    #[cfg(test)]
    pub(super) fn hold_bookkeeping_start_for_tests(&self) -> tokio::sync::oneshot::Sender<()> {
        assert!(!*self.0.started.lock().unwrap());
        let (release, gate) = tokio::sync::oneshot::channel();
        assert!(
            self.0
                .work
                .bookkeeping_start_gate
                .lock()
                .unwrap()
                .replace(gate)
                .is_none()
        );
        release
    }

    #[cfg(test)]
    pub(super) fn independent_bookkeeping_count_for_tests(&self) -> u64 {
        self.0.work.bookkeeping_report.lock().unwrap().completed
    }

    #[cfg(test)]
    pub(super) fn fail_next_bookkeeping_publication_for_tests(&self) {
        self.0
            .work
            .bookkeeping_phase
            .fail_next_publication_for_tests();
    }

    #[cfg(test)]
    pub(super) fn failed_bookkeeping_turn_for_tests(&self) -> Option<String> {
        let failure = self.0.work.bookkeeping_failure.lock().unwrap();
        failure.as_ref()?;
        self.0
            .work
            .bookkeeping_phase
            .outcome_for_tests()
            .map(|outcome| outcome.turn.turn_id)
    }

    fn start_with_bookkeeping_reader(&self, separate_reader: bool) -> Result<()> {
        let mut started = self
            .0
            .started
            .lock()
            .map_err(|_| MezError::invalid_state("persistence driver start lock poisoned"))?;
        if *started {
            return Ok(());
        }
        let mut state = self.0.state.try_lock().map_err(|_| {
            MezError::invalid_state("unstarted persistence driver unexpectedly borrowed")
        })?;
        let mut reader = self.0.reader.try_lock().map_err(|_| {
            MezError::invalid_state("unstarted bookkeeping reader unexpectedly borrowed")
        })?;
        self.0
            .work
            .provider_phase
            .bind_bookkeeping_stop(self.0.work.stop_bookkeeping_lock_wait.clone());
        self.0
            .work
            .bookkeeping_phase
            .bind_bookkeeping_stop(self.0.work.stop_bookkeeping_lock_wait.clone());
        if separate_reader {
            self.0.work.provider_phase.enable_bookkeeping_reader();
            let read_work = self.0.work.clone();
            *reader = Some(tokio::spawn(async move {
                read_work.run_bookkeeping_reader().await
            }));
        }
        let work = self.0.work.clone();
        let worker = tokio::spawn(async move {
            // Abort and early startup/I/O failure must also stop the reader.
            struct StopReader<'a>(&'a PersistenceWork);
            impl Drop for StopReader<'_> {
                fn drop(&mut self) {
                    self.0
                        .stop_bookkeeping_lock_wait
                        .store(true, Ordering::Release);
                    self.0.stop_reader.store(true, Ordering::Release);
                }
            }
            let _stop_reader = StopReader(&work);
            // Normal budget completion still releases the wrapper. This SAME
            // writer continues final draining while registered publishers can
            // create required records, without recovering/replaying their work.
            let config = AsyncRuntimeSideEffectServiceConfig {
                max_polls: u64::MAX,
                ..work.config
            };
            run_async_persistence_side_effect_service_with_retirement(
                &work.handle,
                config,
                |polls, lifecycle| {
                    let normal_end = polls >= work.config.max_polls
                        || is_terminal_runtime_lifecycle_state(lifecycle);
                    let dependents = work.dependents.load(Ordering::Acquire);
                    if normal_end && dependents != 0 {
                        work.normal_complete.send_replace(true);
                    }
                    let stopping = normal_end || work.stop.load(Ordering::Acquire);
                    if stopping {
                        work.stop_bookkeeping_lock_wait
                            .store(true, Ordering::Release);
                    }
                    if stopping && dependents == 0 {
                        work.stop_reader.store(true, Ordering::Release);
                    }
                    stopping
                },
                || work.dependents.load(Ordering::Acquire) == 0,
                Some(&work.provider_phase),
            )
            .await
        });
        #[cfg(all(test, target_os = "linux"))]
        let abort = worker.abort_handle();
        *state = PersistenceDriverState::Running(worker);
        *started = true;
        #[cfg(all(test, target_os = "linux"))]
        {
            *self
                .0
                .abort
                .lock()
                .map_err(|_| MezError::invalid_state("persistence abort control poisoned"))? =
                Some(abort);
        }
        Ok(())
    }

    /// Observes an actually ready retained join when its wrapper already ended.
    /// Readiness only selects a poll: the actual JoinHandle result is required
    /// and cached before a dependent can report writer unavailability.
    fn observe_completed_nonblocking(&self) -> Result<()> {
        let Ok(mut state) = self.0.state.try_lock() else {
            return Ok(());
        };
        if let PersistenceDriverState::Running(worker) = &mut *state
            && worker.is_finished()
            && let Some(joined) = (&mut *worker).now_or_never()
        {
            let result = Self::joined_result(joined);
            *state = PersistenceDriverState::Joined(result);
            if let PersistenceDriverState::Joined(result) = &*state {
                self.retain_failure(result)?;
            }
        }
        Ok(())
    }

    /// Converts an observed actual join without arbitrary panic payloads.
    fn joined_result(
        joined: std::result::Result<
            Result<AsyncPersistenceSideEffectServiceReport>,
            tokio::task::JoinError,
        >,
    ) -> Result<AsyncPersistenceSideEffectServiceReport> {
        joined
            .map_err(|error| {
                let cause = if error.is_panic() {
                    "panic"
                } else {
                    "cancelled"
                };
                MezError::invalid_state(format!("persistence driver task failed: {cause}"))
            })
            .and_then(|result| result)
    }

    /// Conserves the first actual failure independently of wrapper observation.
    fn retain_failure(
        &self,
        result: &Result<AsyncPersistenceSideEffectServiceReport>,
    ) -> Result<()> {
        if let Err(error) = result {
            self.0
                .work
                .failure
                .lock()
                .map_err(|_| MezError::invalid_state("persistence failure custody lock poisoned"))?
                .get_or_insert_with(|| error.clone());
        }
        Ok(())
    }

    /// Borrows the actual writer join; cancellation leaves its handle installed.
    async fn join(&self) -> Result<AsyncPersistenceSideEffectServiceReport> {
        self.start()?;
        let mut state = self.0.state.lock().await;
        if let PersistenceDriverState::Running(worker) = &mut *state {
            let result = Self::joined_result(worker.await);
            *state = PersistenceDriverState::Joined(result);
            if let PersistenceDriverState::Joined(result) = &*state {
                self.retain_failure(result)?;
            }
        }
        self.0.work.stop_reader.store(true, Ordering::Release);
        let phase = self.0.work.provider_phase.retire().await;
        let mut reader = self.0.reader.lock().await;
        if let Some(task) = reader.as_mut() {
            if task.await.is_err() {
                self.0.reader_panicked.store(true, Ordering::Release);
            }
            *reader = None;
        }
        // Retirement observes the original phase error without replaying it.
        let bookkeeping = self.0.work.bookkeeping_phase.retire().await;
        match &*state {
            // Preserve the original driver failure; phase failure/evidence is
            // separately cached in its original slot, never reexecuted.
            PersistenceDriverState::Joined(result) => {
                let mut report = result.clone()?;
                phase?;
                bookkeeping?;
                if self.0.reader_panicked.load(Ordering::Acquire) {
                    return Err(MezError::invalid_state("bookkeeping reader task failed"));
                }
                if let Some(error) = self
                    .0
                    .work
                    .bookkeeping_failure
                    .lock()
                    .map_err(|_| {
                        MezError::invalid_state("bookkeeping reader failure lock poisoned")
                    })?
                    .clone()
                {
                    return Err(error);
                }
                let independent = self.0.work.bookkeeping_report.lock().map_err(|_| {
                    MezError::invalid_state("bookkeeping reader report lock poisoned")
                })?;
                report.drained = report
                    .drained
                    .saturating_add(independent.completed)
                    .saturating_add(independent.failed);
                report.completed = report.completed.saturating_add(independent.completed);
                report.failed = report.failed.saturating_add(independent.failed);
                report.submitted_events = report
                    .submitted_events
                    .saturating_add(independent.submitted);
                report.applied_events = report.applied_events.saturating_add(independent.applied);
                Ok(report)
            }
            _ => Err(MezError::invalid_state("persistence driver join missing")),
        }
    }

    /// Observes normal completion without dropping actual cleanup handle custody.
    /// Finite poll completion is separate from a supervised final writer join.
    pub(super) async fn run_wrapper(&self) -> Result<AsyncRuntimeServiceExit> {
        self.start()?;
        let mut normal = self.0.work.normal_complete.subscribe();
        tokio::select! {
            biased;
            joined = self.join() => joined.map(|report| AsyncRuntimeServiceExit::completed(
                report.completed.saturating_add(report.failed))),
            completed = normal.wait_for(|complete| *complete) => {
                completed.map_err(|_| MezError::invalid_state("persistence completion signal lost"))?;
                Ok(AsyncRuntimeServiceExit::completed(0))
            }
        }
    }

    /// Cancels only the actual writer task for owned failure-custody controls.
    #[cfg(all(test, target_os = "linux"))]
    pub(super) fn abort_driver_for_tests(&self) {
        self.start().unwrap();
        self.0.abort.lock().unwrap().as_ref().unwrap().abort();
    }

    /// Observes the retained phase's actual join, independently of driver success.
    #[cfg(test)]
    pub(super) fn provider_phase_joined_for_tests(&self) -> bool {
        self.0.work.provider_phase.joined_for_tests()
    }

    #[cfg(test)]
    pub(super) fn watch_provider_phase_offers_for_tests(&self, turn: String) {
        self.0.work.provider_phase.watch_offers_for_tests(turn);
    }

    #[cfg(test)]
    pub(super) fn provider_phase_offers_for_tests(&self) -> (Option<u64>, usize) {
        self.0.work.provider_phase.offers_for_tests()
    }

    #[cfg(test)]
    pub(super) fn hold_saved_sqlite_ack_for_tests(
        &self,
        turn: String,
    ) -> (
        tokio::sync::oneshot::Receiver<crate::runtime::PersistenceEvent>,
        tokio::sync::oneshot::Sender<()>,
    ) {
        self.0
            .work
            .provider_phase
            .hold_saved_sqlite_ack_for_tests(turn)
    }

    #[cfg(test)]
    pub(super) fn saved_sqlite_outcome_for_tests(
        &self,
    ) -> Option<crate::runtime::RuntimeAgentProviderPersistenceOutcome> {
        self.0.work.provider_phase.saved_sqlite_outcome_for_tests()
    }

    #[cfg(test)]
    pub(super) fn abort_provider_phase_for_tests(&self) {
        self.0.work.provider_phase.abort_for_tests();
    }

    #[cfg(all(test, target_os = "linux"))]
    pub(super) fn provider_reader_subject_for_tests(&self) -> Option<(String, String)> {
        self.0.work.provider_phase.reader_subject_for_tests()
    }

    /// Copies retained outcome evidence after publication failure, without replay.
    #[cfg(test)]
    pub(super) fn provider_phase_outcome_for_tests(
        &self,
    ) -> Option<crate::runtime::RuntimeAgentProviderPersistenceOutcome> {
        self.0.work.provider_phase.outcome_for_tests()
    }

    /// Stops optional admission while retained publishers keep essential I/O live.
    /// This atomic signal grants no join, storage acceptance or replay authority.
    pub(super) fn request_stop(&self) {
        self.0.work.stop.store(true, Ordering::Release);
        self.0
            .work
            .stop_bookkeeping_lock_wait
            .store(true, Ordering::Release);
    }

    /// Requests final drain after publisher retirement and observes the SAME task.
    /// Cancelling this observer leaves the actual join available for resumption.
    pub(super) async fn retire(&self) -> Result<AsyncPersistenceSideEffectServiceReport> {
        self.request_stop();
        self.join().await
    }
}

impl PersistenceWork {
    /// At most one checked terminal read is in flight per writer. Do not cancel
    /// a request or phase while it could own a result; retire the original join.
    async fn run_bookkeeping_reader(&self) {
        struct ReaderActive<'a>(&'a ProviderPhaseCustody);
        impl Drop for ReaderActive<'_> {
            fn drop(&mut self) {
                self.0.disable_bookkeeping_reader();
            }
        }
        let _active = ReaderActive(&self.provider_phase);
        #[cfg(test)]
        {
            let gate = self.bookkeeping_start_gate.lock().unwrap().take();
            if let Some(gate) = gate {
                let _ = gate.await;
            }
        }
        let mut wake = self.handle.side_effect_delivery_watcher();
        while !self.stop_reader.load(Ordering::Acquire) {
            match self.handle.take_provider_bookkeeping().await {
                Ok(Some(work)) => match self.bookkeeping_phase.execute(&self.handle, work).await {
                    Ok(phase) => {
                        let mut total = self
                            .bookkeeping_report
                            .lock()
                            .unwrap_or_else(|error| error.into_inner());
                        total.completed = total.completed.saturating_add(phase.completed);
                        total.failed = total.failed.saturating_add(phase.failed);
                        total.submitted = total.submitted.saturating_add(phase.submitted);
                        total.applied = total.applied.saturating_add(phase.applied);
                    }
                    Err(error) => {
                        self.retain_bookkeeping_failure("settlement", error);
                        break;
                    }
                },
                Ok(None) => tokio::select! {
                    changed = wake.changed() => {
                        if changed.is_err() {
                            break;
                        }
                    }
                    () = tokio::time::sleep(self.config.idle_interval) => {}
                },
                Err(error) => {
                    self.retain_bookkeeping_failure("admission", error);
                    break;
                }
            }
        }
    }

    /// Report degraded isolation immediately, without treating it as loss of
    /// the ordered writer or granting replay of the reader's original phase.
    fn retain_bookkeeping_failure(&self, stage: &'static str, error: MezError) {
        eprintln!(
            "mez: independent bookkeeping reader stopped (stage={stage}, kind={:?}); replay disabled",
            error.kind()
        );
        self.bookkeeping_failure
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .get_or_insert_with(|| {
                error.with_context(format!("bookkeeping reader {stage} failed"))
            });
    }
}

/// Actual actor/driver qualification independent of native worker fixtures.
#[cfg(test)]
mod tests;
