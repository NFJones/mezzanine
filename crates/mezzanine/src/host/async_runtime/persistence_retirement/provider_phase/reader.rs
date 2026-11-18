//! The original native budget reader belongs to the retained phase slot, not
//! its abortable task. A late result stays sealed here: retirement may join it
//! but cannot transfer its grant, execute persistence, or create another query.

use super::*;
use crate::runtime::{RuntimeBudgetNativeClaim, RuntimeBudgetNativeClaimWork};

type Observation = Result<Box<RuntimeBudgetNativeClaim>>;

enum ReaderState {
    Unstarted,
    Running(tokio::task::JoinHandle<Box<RuntimeBudgetNativeClaim>>),
    Joined(Observation),
    Delivered,
}

pub(super) struct ReaderCustody(tokio::sync::Mutex<ReaderState>);

impl Default for ReaderCustody {
    fn default() -> Self {
        Self(tokio::sync::Mutex::new(ReaderState::Unstarted))
    }
}

impl ReaderCustody {
    /// Installs the actual blocking handle before yielding. Only the original
    /// phase can consume its noncloneable result, once, for ordinary transfer.
    pub(super) async fn execute(&self, work: Box<RuntimeBudgetNativeClaimWork>) -> Observation {
        let mut state = self.0.lock().await;
        if !matches!(*state, ReaderState::Unstarted) {
            return Err(MezError::invalid_state(
                "original persistence budget reader already exists",
            ));
        }
        *state = ReaderState::Running(tokio::task::spawn_blocking(move || work.execute()));
        Self::join_locked(&mut state).await;
        match std::mem::replace(&mut *state, ReaderState::Delivered) {
            ReaderState::Joined(result) => result,
            _ => Err(MezError::invalid_state(
                "persistence budget reader join missing",
            )),
        }
    }

    /// Cancellation never removes the handle. Actual join and result capture
    /// are adjacent synchronous steps; no replay is needed to recover evidence.
    async fn join_locked(state: &mut ReaderState) {
        if let ReaderState::Running(task) = state {
            let result = task.await.map_err(|error| {
                let cause = if error.is_panic() {
                    "panic"
                } else {
                    "cancelled"
                };
                MezError::invalid_state(format!("persistence budget reader join failed: {cause}"))
            });
            *state = ReaderState::Joined(result);
        }
    }

    /// Joins only; a result retained after phase loss is never delivered to the
    /// actor. Operation failure remains distinct from observed physical exit.
    pub(super) async fn retire(&self) {
        let mut state = self.0.lock().await;
        Self::join_locked(&mut state).await;
    }

    #[cfg(test)]
    pub(super) fn joined_for_tests(&self) -> bool {
        self.0
            .try_lock()
            .is_ok_and(|state| !matches!(*state, ReaderState::Running(_)))
    }

    #[cfg(all(test, target_os = "linux"))]
    pub(super) fn retained_subject_for_tests(&self) -> Option<(String, String)> {
        let state = self.0.try_lock().ok()?;
        let ReaderState::Joined(Ok(claim)) = &*state else {
            return None;
        };
        let (turn, action) = claim.subject();
        Some((turn.to_owned(), action.to_owned()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Physical exit is retained even when the original reader unwinds. No
    /// late failure callback or actor transfer is manufactured by retirement.
    #[tokio::test]
    async fn reader_join_error_is_cached_without_transfer() {
        let owner = ReaderCustody(tokio::sync::Mutex::new(ReaderState::Running(
            tokio::task::spawn_blocking(|| panic!("private reader payload")),
        )));
        owner.retire().await;
        owner.retire().await;
        assert!(owner.joined_for_tests());
        let state = owner.0.lock().await;
        let ReaderState::Joined(Err(error)) = &*state else {
            panic!("original failed reader must remain joined");
        };
        assert_eq!(
            error.message(),
            "persistence budget reader join failed: panic"
        );
    }
}
