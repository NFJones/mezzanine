//! Writer-ordered authorization for one original, not-yet-issued stored send.

use super::*;
use crate::runtime::agent::completion::RuntimeMessageActionSource;

/// The original reservation stays held through the synchronous start attempt.
/// Dropping this value cannot issue anything or authorize a replacement source.
pub(crate) struct RuntimeBudgetStoredMessagePermit {
    offer: Weak<()>,
    reservation: ClaimReservation,
}

impl RuntimeBudgetStoredMessagePermit {
    pub(in crate::runtime::agent) fn allows(
        &self,
        offer: &Arc<()>,
        intent: &RuntimeBudgetEffectClaim,
    ) -> bool {
        self.offer.ptr_eq(&Arc::downgrade(offer))
            && &self.reservation.intent == intent
            && intent.transferred()
    }
}

impl RuntimeSessionService {
    pub(crate) fn prepare_budget_stored_message_claim(
        &mut self,
        source: &RuntimeMessageActionSource,
    ) -> RuntimeBudgetNativeClaimPreparation {
        use RuntimeBudgetNativeClaimPreparation::{Disabled, Refused, Work};
        if !self.runtime_budget_assembly_enabled() {
            return Disabled;
        }
        let Some((turn, action, offer, intent)) = self.stored_message_budget_candidate(source)
        else {
            return Refused;
        };
        let Some(reservation) = intent.reserve() else {
            return Refused;
        };
        let (turn, action) = (turn.to_owned(), action.to_owned());
        match self.prepare_budget_activity_claim(&turn) {
            RuntimeBudgetActivityPreparation::Read(work) => {
                Work(Box::new(RuntimeBudgetNativeClaimWork {
                    work,
                    reservation,
                    action,
                    source: ClaimSource::StoredMessage { offer },
                    #[cfg(test)]
                    writer_gate: None,
                }))
            }
            _ => Refused,
        }
    }

    /// Collect the original observation even if Stop retired the send during
    /// I/O. Only the live original can receive a start permit.
    pub(crate) fn finish_budget_stored_message_claim(
        &mut self,
        source: &RuntimeMessageActionSource,
        claim: RuntimeBudgetNativeClaim,
    ) -> Option<RuntimeBudgetStoredMessagePermit> {
        let RuntimeBudgetNativeClaim {
            read,
            reservation,
            action,
            source: origin,
        } = claim;
        let ClaimSource::StoredMessage { offer } = origin else {
            return None;
        };
        let turn = read.work.turn.turn_id.clone();
        let transaction_ok = read.observed.is_ok();
        if !self.apply_budget_activity_read(*read)
            || !transaction_ok
            || self.budget_activity_operationally_inhibits_turn(&turn)
        {
            return None;
        }
        let (live_turn, live_action, live_offer, intent) =
            self.stored_message_budget_candidate(source)?;
        if live_turn != turn
            || live_action != action
            || !offer.ptr_eq(&live_offer)
            || intent != &reservation.intent
            || intent
                .0
                .compare_exchange(2, 3, Ordering::SeqCst, Ordering::SeqCst)
                .is_err()
        {
            return None;
        }
        Some(RuntimeBudgetStoredMessagePermit { offer, reservation })
    }
}
