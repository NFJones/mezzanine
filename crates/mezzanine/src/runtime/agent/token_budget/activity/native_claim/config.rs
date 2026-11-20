//! Writer-ordered authority for one original scalar or atomic theme effect.
//! The actor owns the nonclone config pass; only the accounting writer can
//! claim its reservation. Preparation and result transfer never mutate config.
//! Transport/approval continuation and held-time handling remain downstream.

use super::*;
use crate::runtime::agent::config_change::RuntimeConfigEffectExecution;

/// Nonclone, one-step authority. Neither IDs nor descriptive policy snapshots
/// can construct this value. Its source allocation changes after every step.
pub(in crate::runtime::agent) struct RuntimeBudgetConfigEffectPermit {
    offer: Weak<()>,
    claim: RuntimeBudgetEffectClaim,
    turn: mez_agent::AgentTurnRecord,
    actions: Vec<mez_agent::AgentAction>,
}

impl RuntimeBudgetConfigEffectPermit {
    pub(in crate::runtime::agent) fn matches_source(
        &self,
        offer: &Arc<()>,
        claim: &RuntimeBudgetEffectClaim,
    ) -> bool {
        self.offer.ptr_eq(&Arc::downgrade(offer))
            && &self.claim == claim
            && self.claim.transferred()
    }

    pub(in crate::runtime::agent) fn allows(
        &self,
        turn: &mez_agent::AgentTurnRecord,
        actions: &[mez_agent::AgentAction],
    ) -> bool {
        self.offer.strong_count() > 0
            && self.claim.transferred()
            && &self.turn == turn
            && actions.iter().all(|action| self.actions.contains(action))
    }
}

impl RuntimeBudgetNativeClaim {
    /// A stale callback is not authority even to refuse the current pass.
    pub(in crate::runtime::agent) fn matches_config_source(
        &self,
        source: &RuntimeConfigEffectExecution,
    ) -> bool {
        matches!(&self.source, ClaimSource::Config { offer }
            if offer.ptr_eq(&Arc::downgrade(&source.budget_offer)))
            && self.reservation.intent == source.budget_claim
            && self.read.work.turn == source.turn
    }
}

impl RuntimeSessionService {
    /// Captures a query without SQLite/config I/O. Caller must retain the
    /// original pass across supervised execution of the returned nonclone work.
    #[cfg_attr(
        not(test),
        allow(dead_code, reason = "config claim transport remains staged")
    )]
    pub(crate) fn prepare_budget_config_effect_claim(
        &mut self,
        source: &RuntimeConfigEffectExecution,
    ) -> RuntimeBudgetNativeClaimPreparation {
        if !self.runtime_budget_assembly_enabled() {
            return RuntimeBudgetNativeClaimPreparation::Disabled;
        }
        if !self.config_budget_subject_is_current(&source.turn)
            || source
                .next_budget_effect()
                .map_or(true, |actions| actions.is_empty())
        {
            return RuntimeBudgetNativeClaimPreparation::Refused;
        }
        let Some(reservation) = source.budget_claim.reserve() else {
            return RuntimeBudgetNativeClaimPreparation::Refused;
        };
        match self.prepare_budget_activity_claim(&source.turn.turn_id) {
            RuntimeBudgetActivityPreparation::Read(work) => {
                RuntimeBudgetNativeClaimPreparation::Work(Box::new(RuntimeBudgetNativeClaimWork {
                    work,
                    reservation,
                    action: String::new(),
                    source: ClaimSource::Config {
                        offer: Arc::downgrade(&source.budget_offer),
                    },
                    #[cfg(test)]
                    writer_gate: None,
                }))
            }
            _ => RuntimeBudgetNativeClaimPreparation::Refused,
        }
    }

    /// Consumes the original writer result and immediately executes its exact
    /// actor-owned effect without another await. Numeric crossing after a real
    /// writer claim is issued exposure; Pause/Stop/rebind still fence transfer.
    /// None retains the unissued pass, never fabricates a Failed result.
    #[cfg_attr(
        not(test),
        allow(dead_code, reason = "config claim transport remains staged")
    )]
    pub(crate) fn apply_budget_config_effect_claim(
        &mut self,
        source: &mut RuntimeConfigEffectExecution,
        claim: RuntimeBudgetNativeClaim,
    ) -> crate::error::Result<Option<usize>> {
        if !claim.matches_config_source(source) {
            return Ok(None);
        }
        let RuntimeBudgetNativeClaim {
            read,
            mut reservation,
            source: origin,
            ..
        } = claim;
        let ClaimSource::Config { offer } = origin else {
            return Ok(None);
        };
        let transaction_ok = read.observed.is_ok();
        let numerically_denied = read.observed.as_ref().is_ok_and(|state| {
            state.limits.is_some_and(|limits| {
                limits.input.exhausted(state.known.input)
                    || limits.output.exhausted(state.known.output)
            })
        });
        if !self.apply_budget_activity_read(*read)
            || !transaction_ok
            || self.budget_activity_operationally_inhibits_turn(&source.turn.turn_id)
            || !self.config_budget_subject_is_current(&source.turn)
        {
            return Ok(None);
        }
        // Only a successful original denial, still preparing rather than
        // writer-claimed, can exclude time. Direct unretained service passes,
        // failed/lost observations and postclaim crossings earn no hold.
        if numerically_denied && reservation.intent.0.load(Ordering::SeqCst) == 1 {
            if let Some(owner) = self
                .agent
                .agent_provider_persistence_generations
                .get_mut(&source.turn.turn_id)
                && owner.matches_turn(&source.turn)
                && owner.issuance.unclaimed()
                && owner.budget_claim.as_ref() == Some(&reservation.intent)
                && owner
                    .budget_work
                    .as_ref()
                    .is_some_and(|work| work.is_config_phase())
            {
                owner.budget_held = true;
                self.park_agent_turn_deadline(
                    &source.turn.turn_id,
                    crate::runtime::current_unix_millis(),
                );
            }
            return Ok(None);
        }
        let actions = source.next_budget_effect()?;
        if actions.is_empty()
            || reservation
                .intent
                .0
                .compare_exchange(2, 3, Ordering::SeqCst, Ordering::SeqCst)
                .is_err()
        {
            return Ok(None);
        }
        reservation.handed_off = true;
        let permit = RuntimeBudgetConfigEffectPermit {
            offer,
            claim: reservation.intent.clone(),
            turn: source.turn.clone(),
            actions,
        };
        self.execute_admitted_config_effect(source, permit)
            .map(Some)
    }

    fn config_budget_subject_is_current(&self, turn: &mez_agent::AgentTurnRecord) -> bool {
        self.persistence_budget_subject_is_current(turn)
            && self.session.layout_owner_client_id().is_some()
            && !self.agent_provider_failure_is_refused(&turn.turn_id)
            && self
                .agent_turn_ledger()
                .turn(&turn.turn_id)
                .is_some_and(|current| {
                    current.deadline_at_unix_millis == 0
                        || super::super::super::super::current_unix_millis()
                            < current.deadline_at_unix_millis
                })
    }
}
