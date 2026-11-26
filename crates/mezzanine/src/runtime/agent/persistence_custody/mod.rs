//! Bounded diagnostic custody for original ordinary persistence phases.
//!
//! Reserve before Work leaves the actor, including with budget assembly off.
//! Stop can withdraw an unissued reservation, but cannot erase an issued source.
//! A stale report needs the same allocation, generation and immutable owner;
//! retaining it grants no application, wake, refusal, replay or replacement-pane
//! authority. Successful current adoption transfers evidence to its normal owner.
//! Unresolved/stale slots are never evicted to make room for fresh effects.

use super::*;
use crate::runtime::agent_state::{
    RuntimeAgentProviderPersistenceOutcome, RuntimeAgentProviderPersistenceWork,
    RuntimeProviderPersistenceIssuance,
};
use crate::runtime::persistence::RuntimeCompletionCandidateWitness;

/// Count bound for reserved plus retained phases, not a new execution queue.
const MAX_PHASES: usize = 128;

pub(super) struct PersistenceCustody {
    slots: BTreeMap<(String, u64), Slot>,
    limit: usize,
}

impl Default for PersistenceCustody {
    fn default() -> Self {
        Self {
            slots: BTreeMap::new(),
            limit: MAX_PHASES,
        }
    }
}

impl RuntimeSessionService {
    /// Tiny positive fixture limits exercise the real pre-dispatch refusal.
    #[cfg(test)]
    pub(crate) fn set_persistence_custody_limit_for_tests(&mut self, limit: usize) {
        assert!((1..=MAX_PHASES).contains(&limit));
        self.agent.persistence_custody.limit = limit;
    }
}

impl std::fmt::Debug for PersistenceCustody {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PersistenceCustody")
            .field("reserved_or_retained", &self.slots.len())
            .finish_non_exhaustive()
    }
}

struct Slot {
    turn: AgentTurnRecord,
    issuance: RuntimeProviderPersistenceIssuance,
    budget_root: Option<super::token_budget::activity::RootKey>,
    outcome: Option<Box<RuntimeAgentProviderPersistenceOutcome>>,
    original_ephemeral: bool,
    archive: Option<Result<bookkeeping::RuntimeBookkeepingTranscriptReadWork>>,
    witness: Option<RuntimeCompletionCandidateWitness>,
}

impl RuntimeSessionService {
    /// Freeze the saved destination before the first worker offer. A missing
    /// or unreadable target is not evidence that an issued result can retire.
    pub(super) fn reserve_provider_persistence_custody(
        &mut self,
        work: &RuntimeAgentProviderPersistenceWork,
    ) -> Result<()> {
        // A frozen target policy is positive evidence. An absent source,
        // missing store or current pane flag is not a no-save witness.
        let original_ephemeral = self.runtime_budget_assembly_enabled()
            && self
                .agent_turn_history_source(&work.turn.turn_id)
                .and_then(|source| source.ephemeral())
                == Some(true);
        let archive = (self.runtime_budget_assembly_enabled()
            && !self.agent_turn_transcript_is_ephemeral(&work.turn))
        .then(|| self.agent_turn_transcript_store(&work.turn.turn_id))
        .flatten()
        .map(|store| self.capture_completion_transcript_read(store, &work.turn));
        let reserved = self.agent.persistence_custody.reserve(work);
        if reserved.is_err() {
            self.clear_agent_provider_persistence_generation(&work.turn.turn_id, work.generation);
        } else if let Some(slot) = self
            .agent
            .persistence_custody
            .slots
            .get_mut(&(work.turn.turn_id.clone(), work.generation))
        {
            slot.original_ephemeral = original_ephemeral;
            slot.archive = archive;
        }
        reserved
    }

    /// An interrupted owner may settle a stale result without adopting it.
    /// Losing a generation or failing a successor does not establish Stop.
    pub(super) fn archive_stale_provider_persistence(&mut self, turn: &str, generation: u64) {
        if !self
            .agent_turn_ledger()
            .turn(turn)
            .is_some_and(|owner| owner.state == AgentTurnState::Interrupted)
        {
            return;
        }
        let key = (turn.to_owned(), generation);
        let Some(slot) = self.agent.persistence_custody.slots.get_mut(&key) else {
            return;
        };
        if slot.budget_root.is_none() || slot.witness.is_some() {
            return;
        }
        let Some(outcome) = slot.outcome.as_deref() else {
            return;
        };
        // Only the first retained result of this single issued action can
        // establish success. No-save waives the append, not the result.
        if slot.original_ephemeral
            && outcome.execution_failure.is_none()
            && outcome.memory_results.len() + outcome.issue_results.len() == 1
            && outcome
                .memory_results
                .iter()
                .chain(&outcome.issue_results)
                .all(|(_, result)| result.status == ActionStatus::Succeeded && !result.is_error)
        {
            self.agent.persistence_custody.slots.remove(&key);
            return;
        }
        let Some(Ok(read)) = slot.archive.as_ref() else {
            return;
        };
        let candidate =
            Self::detached_sqlite_bookkeeping_candidate(&slot.turn, read.clone(), outcome);
        let accepted = match self
            .persistence
            .retain_completion_bookkeeping_candidate(candidate)
        {
            Ok(accepted) => accepted,
            Err(error) => {
                slot.archive = Some(Err(error));
                return;
            }
        };
        let witness = accepted.witness().clone();
        let candidate_generation = witness.generation();
        slot.witness = Some(witness);
        slot.archive = None;
        if !self.persistence.transcript_uses_adapter() {
            let _ = self.complete_completion_candidate_inline(candidate_generation);
        }
    }

    pub(in crate::runtime) fn retire_archived_detached_sqlite_receipts(&mut self) {
        self.agent.persistence_custody.slots.retain(|_, slot| {
            !slot
                .witness
                .as_ref()
                .is_some_and(|witness| witness.checked_source().append_settled())
        });
    }
}

impl PersistenceCustody {
    pub(super) fn reserve(&mut self, work: &RuntimeAgentProviderPersistenceWork) -> Result<()> {
        self.slots.retain(|_, slot| !slot.issuance.withdrawn());
        let key = (work.turn.turn_id.clone(), work.generation);
        if self.slots.contains_key(&key) {
            return Err(MezError::conflict(
                "provider persistence custody already reserved",
            ));
        }
        if self.slots.len() >= self.limit {
            return Err(MezError::invalid_state(
                "provider persistence outcome custody full; no new phase issued",
            ));
        }
        self.slots.insert(
            key,
            Slot {
                turn: work.turn.clone(),
                issuance: work.issuance.clone(),
                budget_root: None,
                outcome: None,
                original_ephemeral: false,
                archive: None,
                witness: None,
            },
        );
        Ok(())
    }

    /// Attribution only: a writer grant supplies the original root, while the
    /// separate issuance cell determines whether an executor owns settlement.
    pub(super) fn bind_budget_root(
        &mut self,
        turn: &str,
        generation: u64,
        issuance: &RuntimeProviderPersistenceIssuance,
        root: super::token_budget::activity::RootKey,
    ) {
        if let Some(slot) = self.slots.get_mut(&(turn.to_owned(), generation))
            && &slot.issuance == issuance
        {
            slot.budget_root.get_or_insert(root);
        }
    }

    pub(super) fn issued_budget_roots(
        &self,
    ) -> impl Iterator<Item = &super::token_budget::activity::RootKey> {
        self.slots.values().filter_map(|slot| {
            if slot.issuance.claimed() {
                slot.budget_root.as_ref()
            } else {
                None
            }
        })
    }

    /// False rejects a report that conflicts with a reserved original source.
    /// No slot means there is no stale custody authority (read-only phases use
    /// their separate owner); it does not manufacture a reservation on ingress.
    pub(super) fn observe(&mut self, outcome: &RuntimeAgentProviderPersistenceOutcome) -> bool {
        let Some(slot) = self
            .slots
            .get_mut(&(outcome.turn.turn_id.clone(), outcome.generation))
        else {
            return true;
        };
        if slot.issuance != outcome.issuance
            || !slot.issuance.claimed()
            || slot.turn.turn_id != outcome.turn.turn_id
            || slot.turn.agent_id != outcome.turn.agent_id
            || slot.turn.pane_id != outcome.turn.pane_id
            || slot.turn.conversation_id != outcome.turn.conversation_id
        {
            return false;
        }
        // First actual outcome only. Repeated deliveries cannot replace cause,
        // results or continuation context, nor acquire application authority.
        if slot.outcome.is_none() {
            slot.outcome = Some(Box::new(outcome.clone()));
        }
        true
    }

    pub(super) fn release(&mut self, turn: &str, generation: u64) {
        self.slots.remove(&(turn.to_owned(), generation));
    }

    pub(super) fn release_withdrawn(&mut self) {
        self.slots.retain(|_, slot| !slot.issuance.withdrawn());
    }

    /// An outstanding original phase still owns its source even if its live
    /// generation has been removed. Only a withdrawn phase cannot start.
    pub(super) fn has_unwithdrawn_phase(&self, turn_id: &str) -> bool {
        self.slots
            .iter()
            .any(|((id, _), slot)| id == turn_id && !slot.issuance.withdrawn())
    }

    #[cfg(test)]
    pub(super) fn matches(&self, outcome: &RuntimeAgentProviderPersistenceOutcome) -> bool {
        self.slots
            .get(&(outcome.turn.turn_id.clone(), outcome.generation))
            .and_then(|slot| slot.outcome.as_deref())
            == Some(outcome)
    }
}
