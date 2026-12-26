//! One current provider-persistence phase, not a replay queue. Its original
//! task survives loss of the ordered driver, including while awaiting native
//! budget observation, blocking execution, or actor publication. Only a joined
//! successful publication releases this slot. Failure retains source/evidence
//! but never retries either execution or an ambiguously applied actor request.

use super::*;
use crate::host::async_runtime::actor_types::BudgetPersistenceDispatch;
use crate::runtime::{RuntimeAgentProviderPersistenceWork, RuntimeEvent};

#[cfg(test)]
use crate::runtime::{PersistenceEvent, RuntimeAgentProviderPersistenceOutcome};

mod executor;
use executor::ExecutorCustody;
mod reader;
use reader::ReaderCustody;

#[derive(Clone, Debug, Default)]
pub(in crate::host::async_runtime) struct PhaseReport {
    pub completed: u64,
    pub failed: u64,
    pub submitted: usize,
    pub applied: usize,
}

enum State {
    Running(tokio::task::JoinHandle<Result<PhaseReport>>),
    Joined(Result<PhaseReport>),
}

struct Phase {
    // Diagnostic source only, never used to recreate a worker or new grant.
    _source: Box<RuntimeAgentProviderPersistenceWork>,
    _evidence: Arc<Mutex<Option<RuntimeEvent>>>,
    executor: Arc<ExecutorCustody>,
    reader: Arc<ReaderCustody>,
    fork: Arc<ForkCustody>,
    #[cfg(test)]
    abort: tokio::task::AbortHandle,
    state: tokio::sync::Mutex<State>,
}

impl Phase {
    /// Borrows the installed handle across observation. Cancellation leaves it
    /// installed; actual task exit, not the driver's exit, establishes joining.
    async fn join(&self) -> Result<PhaseReport> {
        let mut state = self.state.lock().await;
        if let State::Running(task) = &mut *state {
            let result = task.await.unwrap_or_else(|_| {
                Err(MezError::invalid_state(
                    "provider persistence phase task failed; source retained; replay disabled",
                ))
            });
            *state = State::Joined(result);
        }
        // A phase JoinError is not the blocking executor's exit. Join that
        // original owner independently, preserving the initiating phase error.
        self.reader.retire().await;
        let executor = self.executor.retire().await;
        let fork = self.fork.join().await;
        match &*state {
            State::Joined(result) => result
                .clone()
                .and_then(|report| executor.and(fork).map(|()| report)),
            State::Running(_) => Err(MezError::invalid_state("persistence phase join missing")),
        }
    }
}

/// The sole writer owns at most one phase, installed synchronously before its
/// first await. A failed phase prevents replacement, retaining its exact source
/// and publication evidence until this original writer owner is retired.
#[derive(Default)]
pub(in crate::host::async_runtime) struct ProviderPhaseCustody(
    Mutex<Option<Arc<Phase>>>,
    BookkeepingReaderState,
    #[cfg(test)] Mutex<Option<PhaseOffers>>,
    #[cfg(test)] Mutex<Option<SavedSqliteProbe>>,
    #[cfg(test)] AtomicBool,
);

/// Eligible reads stay actor-visible for the lifetime of the independent reader.
#[derive(Default)]
struct BookkeepingReaderState(AtomicBool, std::sync::OnceLock<Arc<AtomicBool>>);

#[cfg(test)]
struct SavedSqliteProbe {
    turn: String,
    outcome: Option<RuntimeAgentProviderPersistenceOutcome>,
    committed: Option<tokio::sync::oneshot::Sender<PersistenceEvent>>,
    release: Option<tokio::sync::oneshot::Receiver<()>>,
}

#[cfg(test)]
struct PhaseOffers {
    turn: String,
    first_generation: Option<u64>,
    count: usize,
}

impl ProviderPhaseCustody {
    pub(super) fn bind_bookkeeping_stop(&self, stop: Arc<AtomicBool>) {
        let _ = self.1.1.set(stop);
    }

    pub(super) fn enable_bookkeeping_reader(&self) {
        self.1.0.store(true, Ordering::Release);
    }

    pub(super) fn disable_bookkeeping_reader(&self) {
        self.1.0.store(false, Ordering::Release);
    }

    pub(in crate::host::async_runtime) fn has_bookkeeping_reader(&self) -> bool {
        self.1.0.load(Ordering::Acquire)
    }

    pub(in crate::host::async_runtime) async fn execute(
        &self,
        handle: &AsyncRuntimeSessionHandle,
        work: Box<RuntimeAgentProviderPersistenceWork>,
    ) -> Result<PhaseReport> {
        if work.bookkeeping_read.is_some()
            && let Some(stop) = self.1.1.get()
        {
            work.issuance.bind_bookkeeping_stop(stop.clone());
        }
        // Observe descriptors before admission can refuse them without an event.
        #[cfg(test)]
        if let Some(offers) = self.2.lock().unwrap().as_mut()
            && offers.turn == work.turn.turn_id
        {
            offers.first_generation.get_or_insert(work.generation);
            offers.count = offers.count.saturating_add(1);
        }
        let phase = {
            let mut slot = self
                .0
                .lock()
                .map_err(|_| MezError::invalid_state("persistence phase slot poisoned"))?;
            if slot.is_some() {
                return Err(MezError::invalid_state(
                    "original persistence phase still owns settlement",
                ));
            }
            let source = work.clone();
            let evidence = Arc::new(Mutex::new(None));
            let retained = evidence.clone();
            let handle = handle.clone();
            let executor = Arc::new(ExecutorCustody::default());
            let worker = executor.clone();
            let reader = Arc::new(ReaderCustody::default());
            let observer = reader.clone();
            let fork = Arc::new(ForkCustody::default());
            let fork_worker = fork.clone();
            #[cfg(test)]
            let fail_publication = self.4.swap(false, Ordering::AcqRel);
            let task = tokio::spawn(async move {
                execute_and_publish(
                    handle,
                    work,
                    retained,
                    worker,
                    observer,
                    fork_worker,
                    #[cfg(test)]
                    fail_publication,
                )
                .await
            });
            let phase = Arc::new(Phase {
                _source: source,
                _evidence: evidence,
                executor,
                reader,
                fork,
                #[cfg(test)]
                abort: task.abort_handle(),
                state: tokio::sync::Mutex::new(State::Running(task)),
            });
            *slot = Some(phase.clone());
            phase
        };
        let report = phase.join().await?;
        #[cfg(test)]
        if let Some(probe) = self.3.lock().unwrap().as_mut()
            && probe.turn == phase._source.turn.turn_id
        {
            let evidence = phase._evidence.lock().unwrap();
            if let Some(RuntimeEvent::AgentProvider(
                super::super::AgentProviderEvent::PersistenceSettled { outcome },
            )) = evidence.as_ref()
            {
                probe.outcome.get_or_insert_with(|| (**outcome).clone());
            }
        }
        let mut slot = self
            .0
            .lock()
            .map_err(|_| MezError::invalid_state("persistence phase slot poisoned"))?;
        if slot
            .as_ref()
            .is_some_and(|current| Arc::ptr_eq(current, &phase))
        {
            *slot = None;
        }
        Ok(report)
    }

    /// Joins only the existing task. It never starts, reoffers, republishes or
    /// retries work, including after a publication error with uncertain effects.
    pub(super) async fn retire(&self) -> Result<()> {
        let phase = self
            .0
            .lock()
            .map_err(|_| MezError::invalid_state("persistence phase slot poisoned"))?
            .clone();
        if let Some(phase) = phase {
            phase.join().await?;
        }
        Ok(())
    }

    #[cfg(test)]
    pub(in crate::host::async_runtime) async fn retire_for_tests(&self) -> Result<()> {
        self.retire().await
    }

    #[cfg(test)]
    pub(super) fn fail_next_publication_for_tests(&self) {
        self.4.store(true, Ordering::Release);
    }

    #[cfg(test)]
    pub(super) fn watch_offers_for_tests(&self, turn: String) {
        let mut offers = self.2.lock().unwrap();
        assert!(offers.is_none());
        *offers = Some(PhaseOffers {
            turn,
            first_generation: None,
            count: 0,
        });
    }

    #[cfg(test)]
    pub(super) fn offers_for_tests(&self) -> (Option<u64>, usize) {
        let offers = self.2.lock().unwrap();
        let offers = offers.as_ref().expect("phase offer watcher not installed");
        (offers.first_generation, offers.count)
    }

    /// Observes one real append and pauses its publication, never its write.
    /// Dropping the release sender also opens the barrier during fixture unwind.
    #[cfg(test)]
    pub(super) fn hold_saved_sqlite_ack_for_tests(
        &self,
        turn: String,
    ) -> (
        tokio::sync::oneshot::Receiver<PersistenceEvent>,
        tokio::sync::oneshot::Sender<()>,
    ) {
        let (committed, observed) = tokio::sync::oneshot::channel();
        let (resume, release) = tokio::sync::oneshot::channel();
        let mut probe = self.3.lock().unwrap();
        assert!(probe.is_none());
        *probe = Some(SavedSqliteProbe {
            turn,
            outcome: None,
            committed: Some(committed),
            release: Some(release),
        });
        (observed, resume)
    }

    #[cfg(test)]
    pub(in crate::host::async_runtime) async fn observe_saved_sqlite_ack_for_tests(
        &self,
        event: &PersistenceEvent,
    ) {
        let Some((committed, release)) = (|| {
            let PersistenceEvent::TranscriptClaim { outcome, .. } = event else {
                return None;
            };
            let PersistenceEvent::TranscriptCompleted { batch, .. } = outcome.as_ref() else {
                return None;
            };
            let mut probe = self.3.lock().unwrap();
            let probe = probe.as_mut()?;
            if !batch.entries().iter().any(|row| {
                row.turn_id == probe.turn
                    && row
                        .content
                        .starts_with("[late SQLite action result after interruption/v1]")
            }) {
                return None;
            }
            Some((probe.committed.take()?, probe.release.take()?))
        })() else {
            return;
        };
        if committed.send(event.clone()).is_ok() {
            let _ = release.await;
        }
    }

    #[cfg(test)]
    pub(super) fn saved_sqlite_outcome_for_tests(
        &self,
    ) -> Option<RuntimeAgentProviderPersistenceOutcome> {
        self.3.lock().unwrap().as_ref()?.outcome.clone()
    }

    #[cfg(test)]
    pub(super) fn abort_for_tests(&self) {
        self.0.lock().unwrap().as_ref().unwrap().abort.abort();
    }

    #[cfg(test)]
    pub(super) fn joined_for_tests(&self) -> bool {
        let slot = self.0.lock().unwrap();
        slot.as_ref().is_none_or(|phase| {
            phase
                .state
                .try_lock()
                .is_ok_and(|state| matches!(*state, State::Joined(_)))
                && phase.executor.joined_for_tests()
                && phase.reader.joined_for_tests()
        })
    }

    #[cfg(all(test, target_os = "linux"))]
    pub(super) fn reader_subject_for_tests(&self) -> Option<(String, String)> {
        self.0
            .lock()
            .unwrap()
            .as_ref()?
            .reader
            .retained_subject_for_tests()
    }

    /// Copies diagnostic evidence only; never supplies an execution capability.
    #[cfg(test)]
    pub(super) fn outcome_for_tests(
        &self,
    ) -> Option<crate::runtime::RuntimeAgentProviderPersistenceOutcome> {
        let phase = self.0.lock().unwrap().clone()?;
        let evidence = phase._evidence.lock().unwrap();
        match evidence.as_ref() {
            Some(RuntimeEvent::AgentProvider(
                super::super::AgentProviderEvent::PersistenceSettled { outcome },
            )) => Some((**outcome).clone()),
            _ => phase.executor.outcome_for_tests(),
        }
    }
}

/// Saves the immutable completion before entering the fallible publication
/// suffix. Only the existing pre-application-capacity helper may retry that
/// exact event; all other errors leave evidence without automatic replay.
async fn execute_and_publish(
    handle: AsyncRuntimeSessionHandle,
    work: Box<RuntimeAgentProviderPersistenceWork>,
    retained: Arc<Mutex<Option<RuntimeEvent>>>,
    executor: Arc<ExecutorCustody>,
    reader: Arc<ReaderCustody>,
    fork: Arc<ForkCustody>,
    #[cfg(test)] fail_publication: bool,
) -> Result<PhaseReport> {
    let turn_id = work.turn.turn_id.clone();
    let generation = work.generation;
    let provider_id = work.provider_id.clone();
    let claimed = claim_budget_work(&handle, work, &reader, &fork).await;
    let settled = match claimed {
        Ok(Some(work)) => executor.execute(work).await,
        Ok(None) => Ok(None),
        Err(error) => Err(error),
    };
    let mut report = PhaseReport::default();
    let event = match settled {
        Ok(Some(outcome)) => {
            report.completed = 1;
            Some(super::super::AgentProviderEvent::PersistenceSettled {
                outcome: Box::new(outcome),
            })
        }
        Ok(None) => {
            report.completed = 1;
            None
        }
        Err(error) => {
            report.failed = 1;
            Some(super::super::AgentProviderEvent::PersistenceFailed {
                turn_id,
                generation,
                provider_id,
                kind: "persistence".into(),
                message: error.message().to_owned(),
            })
        }
    };
    if let Some(event) = event {
        *retained
            .lock()
            .map_err(|_| MezError::invalid_state("persistence phase evidence poisoned"))? =
            Some(RuntimeEvent::AgentProvider(event.clone()));
        #[cfg(test)]
        if fail_publication {
            return Err(MezError::invalid_state(
                "injected bookkeeping publication failure",
            ));
        }
        let ingress =
            super::super::pane_io::submit_persistence_bookkeeping_result_bounded(&handle, event)
                .await?;
        report.submitted = ingress.accepted;
        report.applied = ingress.applied;
    }
    Ok(report)
}

/// The supervised path separates preparation, original raw-reader observation,
/// and actor transfer. Cancellation cannot detach a reader already installed;
/// only this running phase, not retirement, may transfer its sealed result.
async fn claim_budget_work(
    handle: &AsyncRuntimeSessionHandle,
    work: Box<RuntimeAgentProviderPersistenceWork>,
    reader: &ReaderCustody,
    fork: &ForkCustody,
) -> Result<Option<Box<RuntimeAgentProviderPersistenceWork>>> {
    if work.budget_claim.is_none() {
        return Ok(Some(work));
    }
    let ordered_fork = work.issuance.fork_spawn_route().is_some();
    let preparation = handle.prepare_budget_persistence_work(work).await?;
    let crate::runtime::RuntimeBudgetNativeClaimPreparation::Work(work) = preparation else {
        return Ok(None);
    };
    let failure = work.failure_capture();
    match reader.execute(work).await {
        Ok(claim) if ordered_fork => {
            fork.execute(handle.clone(), claim).await?;
            Ok(None)
        }
        Ok(claim) => handle.finish_budget_persistence_work(claim).await,
        Err(_) => {
            handle.fail_budget_persistence_reader(failure).await?;
            Ok(None)
        }
    }
}

/// The fork task owns its blocking publication, adoption and compensation as
/// one ordered unit. Joining the outer phase cannot detach this original task.
#[derive(Default)]
struct ForkCustody(tokio::sync::Mutex<Option<tokio::task::JoinHandle<Result<()>>>>);

impl ForkCustody {
    /// Install custody before sending the allocating actor request. Losing
    /// the phase observer cannot drop a pending or buffered transfer reply.
    async fn execute(
        &self,
        handle: AsyncRuntimeSessionHandle,
        claim: Box<crate::runtime::RuntimeBudgetNativeClaim>,
    ) -> Result<()> {
        let mut slot = self.0.lock().await;
        if slot.is_some() {
            return Err(MezError::invalid_state("original fork task already exists"));
        }
        *slot = Some(tokio::spawn(async move {
            match handle.transfer_budget_persistence_work(claim).await? {
                Some(BudgetPersistenceDispatch::Fork(work)) => {
                    execute_ordered_fork(&handle, work).await
                }
                None => Ok(()),
                Some(BudgetPersistenceDispatch::Provider(_)) => Err(MezError::invalid_state(
                    "fork transfer returned provider work",
                )),
            }
        }));
        Self::join_slot(&mut slot).await
    }

    /// Join only previously issued work, never retry an actor request.
    async fn join(&self) -> Result<()> {
        let mut slot = self.0.lock().await;
        Self::join_slot(&mut slot).await
    }

    async fn join_slot(slot: &mut Option<tokio::task::JoinHandle<Result<()>>>) -> Result<()> {
        let Some(task) = slot.as_mut() else {
            return Ok(());
        };
        let result = task.await;
        *slot = None;
        result.map_err(|_| MezError::invalid_state("ordered fork task failed; replay disabled"))?
    }
}

/// Executes and, on an explicit refusal, compensates using the same lease.
/// An ambiguous actor delivery must not delete a potentially adopted child.
pub(in crate::host::async_runtime) async fn execute_ordered_fork(
    handle: &AsyncRuntimeSessionHandle,
    work: Box<crate::runtime::RuntimeOrderedForkWork>,
) -> Result<()> {
    let mut publication = tokio::task::spawn_blocking(move || work.publish())
        .await
        .map_err(|_| {
            MezError::invalid_state("ordered fork publication worker failed; replay disabled")
        })?;
    let decision = handle.adopt_ordered_fork(&mut publication).await?;
    if decision == crate::runtime::RuntimeOrderedForkDecision::Compensate {
        // Failure to compensate is local: preserve the original storage
        // evidence rather than stopping the serial writer or retrying deletion.
        let conversation = publication
            .issuance
            .fork_spawn_route()
            .map(|route| route.child.clone());
        if !matches!(
            tokio::task::spawn_blocking(move || publication.compensate()).await,
            Ok(Ok(()))
        ) {
            eprintln!("failed fork history retained for checked recovery: {conversation:?}");
        }
    }
    Ok(())
}
