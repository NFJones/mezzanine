//! Original blocking executor custody, outside the fallible phase task.
//!
//! A cancelled phase may stop observing this handle but cannot detach it. The
//! cached outcome is diagnostic after phase loss: retirement never publishes,
//! reexecutes, or converts an executor join into successful phase settlement.

use super::*;
use crate::runtime::RuntimeAgentProviderPersistenceOutcome;

type Outcome = Result<Option<RuntimeAgentProviderPersistenceOutcome>>;

enum ExecutorState {
    Unstarted,
    Running(tokio::task::JoinHandle<Result<RuntimeAgentProviderPersistenceOutcome>>),
    Joined(Box<Outcome>),
}

pub(super) struct ExecutorCustody(tokio::sync::Mutex<ExecutorState>);

impl Default for ExecutorCustody {
    fn default() -> Self {
        Self(tokio::sync::Mutex::new(ExecutorState::Unstarted))
    }
}

impl ExecutorCustody {
    /// Installs the actual executor before yielding after spawn. The phase is
    /// the sole caller; a second invocation is refused rather than replayed.
    pub(super) async fn execute(&self, work: Box<RuntimeAgentProviderPersistenceWork>) -> Outcome {
        let mut state = self.0.lock().await;
        if !matches!(*state, ExecutorState::Unstarted) {
            return Err(MezError::invalid_state(
                "original persistence executor already exists",
            ));
        }
        *state = ExecutorState::Running(tokio::task::spawn_blocking(move || {
            crate::runtime::execute_agent_provider_persistence_work(*work)
        }));
        Self::join_locked(&mut state).await;
        match &*state {
            ExecutorState::Joined(result) => (**result).clone(),
            _ => Err(MezError::invalid_state("persistence executor join missing")),
        }
    }

    /// Borrows rather than removes the raw handle. No fallible/awaiting step
    /// occurs between actual join and installing its first immutable result.
    async fn join_locked(state: &mut ExecutorState) {
        if let ExecutorState::Running(task) = state {
            let joined = task
                .await
                .map_err(|error| {
                    let cause = if error.is_panic() {
                        "panic"
                    } else {
                        "cancelled"
                    };
                    MezError::invalid_state(format!(
                        "provider persistence worker join failed: {cause}"
                    ))
                })
                .and_then(|outcome| outcome)
                .map(|outcome| {
                    (!outcome.duplicate_delivery && !outcome.withdrawn_delivery).then_some(outcome)
                });
            *state = ExecutorState::Joined(Box::new(joined));
        }
    }

    /// Joins physical task ownership, not successful application. An operation
    /// Err is retained for the phase's existing failure-event contract; it must
    /// not turn an already-published local failure into service failure.
    pub(super) async fn retire(&self) -> Result<()> {
        let mut state = self.0.lock().await;
        Self::join_locked(&mut state).await;
        match &*state {
            ExecutorState::Unstarted | ExecutorState::Joined(_) => Ok(()),
            ExecutorState::Running(_) => {
                Err(MezError::invalid_state("persistence executor join missing"))
            }
        }
    }

    #[cfg(test)]
    pub(super) fn joined_for_tests(&self) -> bool {
        self.0.try_lock().is_ok_and(|state| {
            matches!(*state, ExecutorState::Unstarted | ExecutorState::Joined(_))
        })
    }

    #[cfg(test)]
    pub(super) fn outcome_for_tests(&self) -> Option<RuntimeAgentProviderPersistenceOutcome> {
        let state = self.0.try_lock().ok()?;
        match &*state {
            ExecutorState::Joined(result) => result.as_ref().as_ref().ok()?.clone(),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn executor_error_is_joined_not_successfully_applied() {
        let owner = ExecutorCustody(tokio::sync::Mutex::new(ExecutorState::Running(
            tokio::task::spawn_blocking(|| Err(MezError::invalid_state("original executor error"))),
        )));
        owner.retire().await.unwrap();
        owner.retire().await.unwrap();
        assert!(owner.joined_for_tests());
        let state = owner.0.lock().await;
        let ExecutorState::Joined(result) = &*state else {
            panic!("actual executor must join");
        };
        assert_eq!(
            result.as_ref().as_ref().unwrap_err().message(),
            "original executor error"
        );
    }
}
