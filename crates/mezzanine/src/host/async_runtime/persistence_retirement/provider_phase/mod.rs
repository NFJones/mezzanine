//! One current provider-persistence phase, not a replay queue. Its original
//! task survives loss of the ordered driver, including while awaiting native
//! budget observation, blocking execution, or actor publication. Only a joined
//! successful publication releases this slot. Failure retains source/evidence
//! but never retries either execution or an ambiguously applied actor request.

use super::*;
use crate::runtime::{RuntimeAgentProviderPersistenceWork, RuntimeEvent, RuntimeEventBatch};

mod executor;
use executor::ExecutorCustody;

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
        let executor = self.executor.retire().await;
        match &*state {
            State::Joined(result) => result.clone().and_then(|report| executor.map(|()| report)),
            State::Running(_) => Err(MezError::invalid_state("persistence phase join missing")),
        }
    }
}

/// The sole writer owns at most one phase, installed synchronously before its
/// first await. A failed phase prevents replacement, retaining its exact source
/// and publication evidence until this original writer owner is retired.
#[derive(Default)]
pub(in crate::host::async_runtime) struct ProviderPhaseCustody(Mutex<Option<Arc<Phase>>>);

impl ProviderPhaseCustody {
    pub(in crate::host::async_runtime) async fn execute(
        &self,
        handle: &AsyncRuntimeSessionHandle,
        work: Box<RuntimeAgentProviderPersistenceWork>,
    ) -> Result<PhaseReport> {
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
            let task =
                tokio::spawn(
                    async move { execute_and_publish(handle, work, retained, worker).await },
                );
            let phase = Arc::new(Phase {
                _source: source,
                _evidence: evidence,
                executor,
                #[cfg(test)]
                abort: task.abort_handle(),
                state: tokio::sync::Mutex::new(State::Running(task)),
            });
            *slot = Some(phase.clone());
            phase
        };
        let report = phase.join().await?;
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
        })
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
) -> Result<PhaseReport> {
    let turn_id = work.turn.turn_id.clone();
    let generation = work.generation;
    let provider_id = work.provider_id.clone();
    let settled = match handle.claim_budget_persistence_work(work).await {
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
        let event = RuntimeEvent::AgentProvider(event);
        *retained
            .lock()
            .map_err(|_| MezError::invalid_state("persistence phase evidence poisoned"))? =
            Some(event.clone());
        let mut batch = RuntimeEventBatch::new();
        batch.push(event);
        let ingress =
            super::super::pane_io::submit_pane_runtime_events_bounded(&handle, batch).await?;
        report.submitted = ingress.accepted;
        report.applied = ingress.applied;
    }
    Ok(report)
}
