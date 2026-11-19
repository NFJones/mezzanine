//! Writer ordering for one original metadata effect. This direct service port
//! does no actor I/O and retains no parallel queue. Its caller must own the
//! nonclone pass and supervised reader until the actual result is adopted.

use super::*;
use crate::runtime::agent::metadata_effects::RuntimeMetadataEffectExecution;

pub(in crate::runtime::agent) struct RuntimeBudgetMetadataEffectPermit {
    offer: Weak<()>,
    claim: RuntimeBudgetEffectClaim,
    turn: mez_agent::AgentTurnRecord,
    action: mez_agent::AgentAction,
}

impl RuntimeBudgetMetadataEffectPermit {
    pub(in crate::runtime::agent) fn allows(
        &self,
        source: &RuntimeMetadataEffectExecution,
        action: &mez_agent::AgentAction,
    ) -> bool {
        self.offer.ptr_eq(&Arc::downgrade(&source.budget_offer))
            && self.offer.strong_count() > 0
            && self.claim == source.budget_claim
            && self.claim.transferred()
            && self.turn == source.turn
            && &self.action == action
    }
}

impl RuntimeSessionService {
    pub(crate) fn prepare_budget_metadata_effect_claim(
        &mut self,
        source: &RuntimeMetadataEffectExecution,
    ) -> RuntimeBudgetNativeClaimPreparation {
        if !self.runtime_budget_assembly_enabled() {
            return RuntimeBudgetNativeClaimPreparation::Disabled;
        }
        if !self.metadata_budget_source_is_current(source) {
            return RuntimeBudgetNativeClaimPreparation::Refused;
        }
        let Ok(Some((_, action))) = source.next_budget_effect() else {
            return RuntimeBudgetNativeClaimPreparation::Refused;
        };
        let Some(reservation) = source.budget_claim.reserve() else {
            return RuntimeBudgetNativeClaimPreparation::Refused;
        };
        match self.prepare_budget_activity_claim(&source.turn.turn_id) {
            RuntimeBudgetActivityPreparation::Read(work) => {
                RuntimeBudgetNativeClaimPreparation::Work(Box::new(RuntimeBudgetNativeClaimWork {
                    work,
                    reservation,
                    action: action.id.clone(),
                    source: ClaimSource::Metadata {
                        offer: Arc::downgrade(&source.budget_offer),
                        action,
                    },
                    #[cfg(test)]
                    writer_gate: None,
                }))
            }
            _ => RuntimeBudgetNativeClaimPreparation::Refused,
        }
    }

    /// Numeric refusal retains the original pass. A prior genuine writer claim
    /// survives a later crossing, never Pause/Stop/rebind or integrity refusal.
    /// Direct passes earn no inactive time; retained transport owns that clock.
    pub(crate) fn apply_budget_metadata_effect_claim(
        &mut self,
        source: &mut RuntimeMetadataEffectExecution,
        claim: RuntimeBudgetNativeClaim,
    ) -> Result<Option<usize>> {
        let RuntimeBudgetNativeClaim {
            read,
            mut reservation,
            source: origin,
            ..
        } = claim;
        let ClaimSource::Metadata { offer, action } = origin else {
            return Ok(None);
        };
        if !offer.ptr_eq(&Arc::downgrade(&source.budget_offer))
            || reservation.intent != source.budget_claim
            || read.work.turn != source.turn
        {
            return Ok(None);
        }
        let transaction_ok = read.observed.is_ok();
        if !self.apply_budget_activity_read(*read)
            || !transaction_ok
            || self.budget_activity_operationally_inhibits_turn(&source.turn.turn_id)
            || !self.metadata_budget_source_is_current(source)
        {
            return Ok(None);
        }
        let next = source.next_budget_effect()?;
        if next.is_none_or(|(_, next)| next != action)
            || reservation
                .intent
                .0
                .compare_exchange(2, 3, Ordering::SeqCst, Ordering::SeqCst)
                .is_err()
        {
            return Ok(None);
        }
        reservation.handed_off = true;
        let permit = RuntimeBudgetMetadataEffectPermit {
            offer,
            claim: reservation.intent.clone(),
            turn: source.turn.clone(),
            action,
        };
        self.execute_admitted_metadata_effect(source, permit)
            .map(Some)
    }

    fn metadata_budget_source_is_current(&self, source: &RuntimeMetadataEffectExecution) -> bool {
        self.persistence_budget_subject_is_current(&source.turn)
            && !self.agent_provider_failure_is_refused(&source.turn.turn_id)
            && self
                .agent_turn_ledger()
                .turn(&source.turn.turn_id)
                .is_some_and(|current| {
                    current.deadline_at_unix_millis == 0
                        || crate::runtime::current_unix_millis() < current.deadline_at_unix_millis
                })
            && self
                .agent_turn_executions()
                .get(&source.turn.turn_id)
                .is_none_or(|current| current == source.execution())
            && self
                .ensure_completion_settlement_source_current(&source.turn, source.execution())
                .is_ok()
    }
}
