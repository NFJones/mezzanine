//! Writer ordering for one original metadata effect. This direct service port
//! does no actor I/O and retains no parallel queue. Its caller must own the
//! nonclone pass and supervised reader until the actual result is adopted.

use super::*;
use crate::runtime::agent::metadata_effects::{
    MetadataClaimTarget, RuntimeMetadataEffectExecution,
};

impl RuntimeBudgetNativeClaim {
    /// A stale writer result cannot fail or advance a successor's phase, even
    /// if both phases belong to the same turn and have identical action text.
    pub(in crate::runtime::agent) fn matches_metadata_source(
        &self,
        source: &RuntimeMetadataEffectExecution,
    ) -> bool {
        matches!(&self.source, ClaimSource::Metadata { offer, .. }
            if offer.ptr_eq(&Arc::downgrade(&source.budget_offer)))
            && self.reservation.intent == source.budget_claim
            && self.read.work.turn == source.turn
    }
}

pub(in crate::runtime::agent) struct RuntimeBudgetMetadataEffectPermit {
    offer: Weak<()>,
    claim: RuntimeBudgetEffectClaim,
    turn: mez_agent::AgentTurnRecord,
    target: MetadataClaimTarget,
    fork_target: Option<mez_transcript_store::SubagentForkTargetLease>,
}

impl RuntimeBudgetMetadataEffectPermit {
    /// Moves the original destination lease out of the spent effect permit.
    pub(in crate::runtime::agent) fn into_fork_target(
        self,
    ) -> Option<mez_transcript_store::SubagentForkTargetLease> {
        self.fork_target
    }

    pub(in crate::runtime::agent) fn allows(
        &self,
        source: &RuntimeMetadataEffectExecution,
        target: &MetadataClaimTarget,
    ) -> bool {
        self.offer.ptr_eq(&Arc::downgrade(&source.budget_offer))
            && self.offer.strong_count() > 0
            && self.claim == source.budget_claim
            && self.claim.transferred()
            && self.turn == source.turn
            && &self.target == target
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
        let Ok(Some(target)) = source.next_claim_target() else {
            return RuntimeBudgetNativeClaimPreparation::Refused;
        };
        let Some(reservation) = source.budget_claim.reserve() else {
            return RuntimeBudgetNativeClaimPreparation::Refused;
        };
        let owner = self
            .agent
            .agent_provider_persistence_generations
            .get(&source.turn.turn_id);
        let observation_only = owner.is_some_and(|owner| owner.budget_capacity_parked);
        let fork_probe = owner
            .filter(|owner| owner.budget_claim.as_ref() == Some(&source.budget_claim))
            .filter(|owner| owner.issuance.fork_spawn_route().is_some())
            .map(|owner| {
                Box::new(ForkTargetProbe {
                    issuance: owner.issuance.clone(),
                    result: None,
                })
            });
        match self.prepare_budget_activity_claim(&source.turn.turn_id) {
            RuntimeBudgetActivityPreparation::Read(work) => {
                RuntimeBudgetNativeClaimPreparation::Work(Box::new(RuntimeBudgetNativeClaimWork {
                    work,
                    reservation,
                    action: match &target {
                        MetadataClaimTarget::Action(action) => action.id.clone(),
                        MetadataClaimTarget::MacroJudge { .. } => String::new(),
                    },
                    source: ClaimSource::Metadata {
                        offer: Arc::downgrade(&source.budget_offer),
                        target,
                        observation_only,
                        fork_probe,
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
        let ClaimSource::Metadata {
            offer,
            target,
            observation_only,
            fork_probe,
        } = origin
        else {
            return Ok(None);
        };
        if !offer.ptr_eq(&Arc::downgrade(&source.budget_offer))
            || reservation.intent != source.budget_claim
            || read.work.turn != source.turn
        {
            return Ok(None);
        }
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
            || !self.metadata_budget_source_is_current(source)
        {
            return Ok(None);
        }
        // An exact, timely denial or completed parked probe ends active query
        // time. A sufficient probe leaves only fair capacity waiting, not an
        // executable grant. Failed probes and issued claims stay active.
        if (numerically_denied || observation_only)
            && reservation.intent.0.load(Ordering::SeqCst) == 1
        {
            // The source check precedes this clock read. Do not credit an
            // allowance that expired while adopting the observation.
            let now = crate::runtime::current_unix_millis();
            if self
                .agent_turn_ledger()
                .turn(&source.turn.turn_id)
                .is_some_and(|turn| {
                    turn.deadline_at_unix_millis == 0 || now < turn.deadline_at_unix_millis
                })
                && let Some(owner) = self
                    .agent
                    .agent_provider_persistence_generations
                    .get_mut(&source.turn.turn_id)
                && owner.matches_turn(&source.turn)
                && owner.issuance.unclaimed()
                && owner.budget_claim.as_ref() == Some(&reservation.intent)
                && owner
                    .budget_work
                    .as_ref()
                    .is_some_and(|work| work.is_metadata_phase())
            {
                owner.budget_held = numerically_denied;
                self.park_agent_turn_deadline(&source.turn.turn_id, now);
            }
            return Ok(None);
        }
        if observation_only {
            return Ok(None);
        }
        let next = source.next_claim_target()?;
        if next.as_ref() != Some(&target) || reservation.intent.0.load(Ordering::SeqCst) != 2 {
            return Ok(None);
        }
        let current_route = self
            .agent
            .agent_provider_persistence_generations
            .get(&source.turn.turn_id)
            .filter(|owner| owner.issuance.fork_spawn_route().is_some());
        let fork_target = match (current_route, fork_probe) {
            (None, None) => None,
            (Some(owner), Some(probe))
                if owner.issuance == probe.issuance && !owner.issuance.withdrawn() =>
            {
                let lease = probe.result.ok_or_else(|| {
                    MezError::conflict("original fork target lease unavailable")
                })??;
                let route = owner
                    .issuance
                    .fork_spawn_route()
                    .ok_or_else(|| MezError::conflict("original fork route unavailable"))?;
                if !lease.matches_target(&route.store, &route.child) {
                    return Err(MezError::conflict(
                        "ordered fork lease differs from its route",
                    ));
                }
                Some(lease)
            }
            _ => return Ok(None),
        };
        if reservation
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
            target,
            fork_target,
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
