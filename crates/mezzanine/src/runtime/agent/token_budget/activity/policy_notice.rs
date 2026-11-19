//! Non-authorizing policy revision hints. A notice never supplies observed
//! limits, expense, native permission or runnable authority. Revision debt lives
//! only beside the original bounded phase, not in a second queue or root ledger.

use super::*;
use crate::storage::token_usage::TokenUsageStore;
use mez_agent::token_budget::BudgetRootId;

/// Independent durable policy revision domains, never added or aliased.
#[derive(Debug, Clone)]
#[cfg_attr(
    not(test),
    allow(dead_code, reason = "policy publisher remains staged")
)]
pub(crate) enum RuntimeBudgetPolicyRevision {
    Projection(u64),
    RootPolicy(u64),
}

/// Task-local ingress hint, scoped to an original accounting store and root.
/// Publication integration remains staged; replay is not authorization.
#[derive(Debug, Clone)]
pub(crate) struct RuntimeBudgetPolicyNotice {
    pub(crate) store: TokenUsageStore,
    pub(crate) root: BudgetRootId,
    pub(crate) revision: RuntimeBudgetPolicyRevision,
}

impl RuntimeSessionService {
    /// No read or new custody is created here. A query/result may currently own
    /// the phase: retain one wake debt but do not release or duplicate its cell.
    /// Even an unverified future revision can cause at most one reoffer; only
    /// the original accounting writer can authorize an effect.
    pub(crate) fn notice_budget_policy_change(&mut self, notice: RuntimeBudgetPolicyNotice) {
        let eligible: Vec<_> = self
            .agent
            .agent_provider_persistence_generations
            .iter()
            .filter_map(|(id, phase)| {
                if phase.budget_work.is_none()
                    || !phase.issuance.unclaimed()
                    || phase
                        .budget_claim
                        .as_ref()
                        .is_none_or(|claim| claim.transferred())
                {
                    return None;
                }
                let original = self.runtime_budget_request_owner(&phase.turn).ok()??;
                if original.store != notice.store || original.member.root != notice.root {
                    return None;
                }
                let observed = self
                    .budget_activity_key_for_turn(id)
                    .and_then(|key| self.agent.budget_memberships.activity.get(&key))
                    .and_then(|state| state.observed.as_ref());
                let newer = match notice.revision {
                    RuntimeBudgetPolicyRevision::Projection(revision) => {
                        revision
                            > phase
                                .budget_notice_projection
                                .max(observed.map_or(0, |state| state.revisions.projection))
                    }
                    RuntimeBudgetPolicyRevision::RootPolicy(revision) => {
                        revision
                            > phase
                                .budget_notice_root_policy
                                .max(observed.map_or(0, |state| state.revisions.root_policy))
                    }
                };
                newer.then(|| id.clone())
            })
            .collect();
        for id in &eligible {
            if let Some(phase) = self
                .agent
                .agent_provider_persistence_generations
                .get_mut(id)
            {
                match notice.revision {
                    RuntimeBudgetPolicyRevision::Projection(revision) => {
                        phase.budget_notice_projection = revision;
                    }
                    RuntimeBudgetPolicyRevision::RootPolicy(revision) => {
                        phase.budget_notice_root_policy = revision;
                    }
                }
                phase.budget_notice_pending = true;
            }
        }
        if !eligible.is_empty() {
            self.reoffer_budget_persistence_work();
        }
    }

    /// Reconcile after real query retirement via the existing progress pump.
    /// An accepted newer denial satisfies the notice too: a hint is not a lift.
    /// Independent Pause/Stop/binding gates cannot be cleared by wake debt.
    pub(super) fn reconcile_budget_policy_notices(&mut self) {
        let mut expedited = Vec::new();
        let mut observed = Vec::new();
        for (id, phase) in &self.agent.agent_provider_persistence_generations {
            if !phase.budget_notice_pending {
                continue;
            }
            let current = self
                .budget_activity_key_for_turn(id)
                .and_then(|key| self.agent.budget_memberships.activity.get(&key))
                .and_then(|state| state.observed.as_ref());
            if current.is_some_and(|state| {
                state.revisions.projection >= phase.budget_notice_projection
                    && state.revisions.root_policy >= phase.budget_notice_root_policy
            }) {
                observed.push(id.clone());
            } else if !phase.budget_reoffer_queued
                && self.persistence_budget_subject_is_current(&phase.turn)
                && self.budget_persistence_claim_is_quiescent(id)
            {
                expedited.push(id.clone());
            }
        }
        for id in observed {
            if let Some(phase) = self
                .agent
                .agent_provider_persistence_generations
                .get_mut(&id)
            {
                phase.budget_notice_pending = false;
            }
        }
        for id in expedited {
            if let Some(phase) = self
                .agent
                .agent_provider_persistence_generations
                .get_mut(&id)
            {
                phase.budget_notice_pending = false;
                phase.budget_retry_after = Some(std::time::Instant::now());
            }
        }
    }
}
