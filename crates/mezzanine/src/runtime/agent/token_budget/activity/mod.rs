//! Native-binding-qualified root inhibition at the existing actor/worker boundary.
//!
//! One cancellable read per root observes coherent policy and known expense off
//! actor. Sealed outcomes can update only their original live membership capture;
//! stale reads never transfer to a replacement conversation or repository. This
//! descriptive projection is NOT a grant. The native_claim leaf separately
//! claims one exact shell or approved-external offer inside the accounting writer order;
//! actor transfer still checks original permission/ownership boundaries.
//! Other effect families, production assembly and automatic release remain staged.

use super::{BudgetMembership, RuntimeSessionService};
use crate::error::{MezError, Result};
use crate::storage::token_usage::budget::admission::BudgetAdmissionWaitState;
use std::sync::{Arc, Weak};

mod native_claim;
mod policy_notice;
pub(in crate::runtime::agent) use native_claim::RuntimeBudgetConfigEffectPermit;
pub(in crate::runtime::agent) use native_claim::RuntimeBudgetMetadataEffectPermit;
pub(in crate::runtime::agent) use native_claim::RuntimeBudgetPaneWorkloadPermit;
pub(crate) use native_claim::{
    RuntimeBudgetEffectClaim, RuntimeBudgetFilesystemClaimPreparation, RuntimeBudgetNativeClaim,
    RuntimeBudgetNativeClaimPreparation, RuntimeBudgetNativeClaimWork,
    RuntimeBudgetStoredMessagePermit,
};
pub(crate) use policy_notice::RuntimeBudgetPolicyNotice;
#[cfg(test)]
pub(crate) use policy_notice::RuntimeBudgetPolicyRevision;

pub(super) type RootKey = (String, String);

#[derive(Debug)]
pub(super) struct CaptureFailure {
    identity: Weak<()>,
    // Original cause is retained locally, never sent through shared service
    // failure or rendered with private path/payload details.
    _cause: MezError,
}

/// Only Disabled permits the unchanged non-budget path. Refused withholds this
/// claim without converting a root-local qualification failure into service loss.
#[derive(Debug)]
pub(crate) enum RuntimeBudgetActivityPreparation {
    Disabled,
    Refused,
    Read(Box<RuntimeBudgetActivityWork>),
}

/// Weak exact-query witness for a joined reader failure, not read/send authority.
#[derive(Debug)]
pub(crate) struct RuntimeBudgetActivityFailure {
    conversation: String,
    root: RootKey,
    identity: Weak<()>,
    token: Weak<()>,
}

#[derive(Debug, Default)]
pub(super) struct RootActivity {
    pending: Option<Weak<()>>,
    observed: Option<BudgetAdmissionWaitState>,
    failure: Option<MezError>,
}

impl RootActivity {
    fn exhausted(&self) -> bool {
        self.observed.as_ref().is_some_and(|state| {
            state.limits.is_some_and(|limits| {
                limits.input.exhausted(state.known.input)
                    || limits.output.exhausted(state.known.output)
            })
        })
    }

    fn operationally_inhibited(&self) -> bool {
        self.pending.is_some()
            || self.failure.is_some()
            || self
                .observed
                .as_ref()
                .is_none_or(|state| state.limits.is_none())
    }
}

fn key(member: &BudgetMembership) -> RootKey {
    (member.namespace.clone(), member.root.as_str().to_owned())
}

/// Owned native read, not serializable/cloneable policy or effect authority.
/// Its strong token bounds one outstanding query; dropping a borrowed observer
/// cannot let another query replace a still-running original read.
#[derive(Debug)]
pub(crate) struct RuntimeBudgetActivityWork {
    owner: super::request::RuntimeBudgetRequestOwner,
    turn: mez_agent::AgentTurnRecord,
    identity: Weak<()>,
    token: Arc<()>,
    #[cfg(test)]
    panic_reader: bool,
}

#[derive(Debug)]
pub(crate) struct RuntimeBudgetActivityRead {
    work: Box<RuntimeBudgetActivityWork>,
    observed: Result<BudgetAdmissionWaitState>,
}

impl RuntimeBudgetActivityWork {
    pub(crate) fn failure_capture(&self) -> RuntimeBudgetActivityFailure {
        RuntimeBudgetActivityFailure {
            conversation: self.turn.conversation_id.clone(),
            root: key(&self.owner.member),
            identity: self.identity.clone(),
            token: Arc::downgrade(&self.token),
        }
    }

    /// Blocking-worker only. No policy mutation, receipt, attempt or effect is
    /// created. The original kernel lease remains owned through the read.
    pub(crate) fn execute(self: Box<Self>) -> Box<RuntimeBudgetActivityRead> {
        #[cfg(test)]
        if self.panic_reader {
            panic!("private budget activity reader fixture panic");
        }
        let observed = self.owner.store.budget_admission_wait_state(
            &self.owner.member,
            &self.owner.binding_owner,
            &self.owner.lease,
        );
        Box::new(RuntimeBudgetActivityRead {
            work: self,
            observed,
        })
    }
}

impl RuntimeSessionService {
    /// Captures one held turn in stable rotation, including queued turns that
    /// cannot create a provider task until the scheduler lifts their hold.
    /// Scope and revision come from the exact read, never from the cursor.
    /// An in-flight root is skipped.
    pub(crate) fn prepare_held_provider_budget_activity(
        &mut self,
    ) -> Option<Box<RuntimeBudgetActivityWork>> {
        if !self.agent.budget_memberships.enabled {
            return None;
        }
        let cursor = self
            .agent
            .budget_memberships
            .provider_activity_cursor
            .as_deref();
        let turn = self
            .agent
            .pending_agent_provider_tasks
            .iter()
            .chain(
                self.agent
                    .agent_scheduler
                    .queued_turns()
                    .map(|work| &work.turn_id),
            )
            .filter(|id| {
                self.budget_activity_inhibits_turn(id)
                    && !self.budget_activity_read_is_in_flight(id)
                    && !self.agent_turn_is_human_paused(id)
                    && self.budget_activity_key_for_turn(id).is_some()
            })
            .min_by_key(|id| (cursor.is_some_and(|cursor| id.as_str() <= cursor), *id))?
            .clone();
        self.agent.budget_memberships.provider_activity_cursor = Some(turn.clone());
        match self.prepare_budget_activity_claim(&turn) {
            RuntimeBudgetActivityPreparation::Read(work) => Some(work),
            _ => None,
        }
    }

    /// Synthetic projection pressure only, never accounts, bindings or grants.
    /// Optional query tokens test metadata liveness, not physical reader custody.
    #[cfg(test)]
    pub(crate) fn fill_budget_activity_metadata_for_tests(&mut self, pinned: bool) -> Vec<Arc<()>> {
        let activity = &mut self.agent.budget_memberships.activity;
        let mut index = 0usize;
        let mut tokens = Vec::new();
        while activity.len() < super::RUNTIME_BUDGET_MEMBERSHIP_LIMIT {
            let token = pinned.then(|| Arc::new(()));
            activity.insert(
                (
                    "synthetic-detached-namespace".into(),
                    format!("root-{index}"),
                ),
                RootActivity {
                    pending: token.as_ref().map(Arc::downgrade),
                    ..RootActivity::default()
                },
            );
            if let Some(token) = token {
                tokens.push(token);
            }
            index += 1;
        }
        tokens
    }

    #[cfg(test)]
    pub(crate) fn budget_activity_metadata_count_for_tests(&self) -> usize {
        self.agent.budget_memberships.activity.len()
    }

    #[cfg(test)]
    pub(crate) fn inject_budget_activity_fault(&mut self, turn: String, panic_reader: bool) {
        self.agent.budget_memberships.activity_fault = Some((turn, panic_reader));
    }

    #[cfg(test)]
    pub(crate) fn budget_activity_fault_pending_for_tests(&self) -> bool {
        self.agent.budget_memberships.activity_fault.is_some()
    }

    /// Effect-claim ingress contains ONLY errors from this local capture owner.
    /// Transport/actor errors are outside this result and remain independent.
    pub(crate) fn prepare_budget_activity_claim(
        &mut self,
        turn_id: &str,
    ) -> RuntimeBudgetActivityPreparation {
        if !self.agent.budget_memberships.enabled {
            return RuntimeBudgetActivityPreparation::Disabled;
        }
        match self.prepare_budget_activity_read(turn_id) {
            Ok(Some(work)) => RuntimeBudgetActivityPreparation::Read(work),
            Ok(None) => RuntimeBudgetActivityPreparation::Refused,
            Err(error) => {
                if let Some(turn) = self.agent_turn_ledger().turn(turn_id)
                    && let Some(entry) = self
                        .agent
                        .budget_memberships
                        .entries
                        .get(&turn.conversation_id)
                {
                    let conversation = turn.conversation_id.clone();
                    let identity = Arc::downgrade(&entry.identity);
                    let budgets = &mut self.agent.budget_memberships;
                    budgets.activity_capture_failures.retain(|cid, failure| {
                        budgets.entries.get(cid).is_some_and(|entry| {
                            failure.identity.ptr_eq(&Arc::downgrade(&entry.identity))
                        })
                    });
                    budgets.activity_capture_failures.insert(
                        conversation,
                        CaptureFailure {
                            identity,
                            _cause: error,
                        },
                    );
                }
                RuntimeBudgetActivityPreparation::Refused
            }
        }
    }

    /// A reader JoinError retires no effect and grants no retry. Install the
    /// operational refusal only for its original still-current query, without
    /// allowing an old panic callback to overwrite a newer successful read.
    pub(crate) fn fail_budget_activity_read(
        &mut self,
        failure: RuntimeBudgetActivityFailure,
    ) -> bool {
        let budgets = &mut self.agent.budget_memberships;
        if budgets
            .entries
            .get(&failure.conversation)
            .is_none_or(|entry| !failure.identity.ptr_eq(&Arc::downgrade(&entry.identity)))
        {
            return false;
        }
        let Some(state) = budgets.activity.get_mut(&failure.root) else {
            return false;
        };
        if state
            .pending
            .as_ref()
            .is_none_or(|pending| !pending.ptr_eq(&failure.token))
        {
            return false;
        }
        state.pending = None;
        state.failure = Some(MezError::invalid_state(
            "budget activity reader unavailable",
        ));
        true
    }

    /// Captures an existing live account only; this cannot allocate membership.
    /// None coalesces an outstanding original query or preserves disabled
    /// assembly. A cancelled query leaves inhibition until a fresh read settles.
    pub(crate) fn prepare_budget_activity_read(
        &mut self,
        turn_id: &str,
    ) -> Result<Option<Box<RuntimeBudgetActivityWork>>> {
        if !self.agent.budget_memberships.enabled {
            return Ok(None);
        }
        #[cfg(test)]
        if self
            .agent
            .budget_memberships
            .activity_fault
            .as_ref()
            .is_some_and(|(turn, panic)| turn == turn_id && !panic)
        {
            self.agent.budget_memberships.activity_fault = None;
            return Err(MezError::invalid_state(
                "injected budget membership capture unavailable",
            ));
        }
        let Some(turn) = self.agent_turn_ledger().turn(turn_id).cloned() else {
            return Ok(None);
        };
        if self
            .agent_shell_store()
            .get(&turn.pane_id)
            .is_none_or(|session| session.session_id != turn.conversation_id)
        {
            return Ok(None);
        }
        let Some(owner) = self.runtime_budget_request_owner(&turn)? else {
            return Ok(None);
        };
        let identity =
            Arc::downgrade(&self.agent.budget_memberships.entries[&turn.conversation_id].identity);
        let root = key(&owner.member);
        if !self.agent.budget_memberships.activity.contains_key(&root)
            && self.agent.budget_memberships.activity.len()
                >= super::RUNTIME_BUDGET_MEMBERSHIP_LIMIT
        {
            self.reclaim_detached_budget_activity();
        }
        if !self.agent.budget_memberships.activity.contains_key(&root)
            && self.agent.budget_memberships.activity.len()
                >= super::RUNTIME_BUDGET_MEMBERSHIP_LIMIT
        {
            return Err(MezError::invalid_state(
                "budget activity capture capacity unavailable",
            ));
        }
        let state = self
            .agent
            .budget_memberships
            .activity
            .entry(root)
            .or_default();
        if state.pending.as_ref().and_then(Weak::upgrade).is_some() {
            return Ok(None);
        }
        let token = Arc::new(());
        state.pending = Some(Arc::downgrade(&token));
        #[cfg(test)]
        let panic_reader = self
            .agent
            .budget_memberships
            .activity_fault
            .take_if(|(turn, panic)| turn == turn_id && *panic)
            .is_some();
        Ok(Some(Box::new(RuntimeBudgetActivityWork {
            owner,
            turn,
            identity,
            token,
            #[cfg(test)]
            panic_reader,
        })))
    }

    /// Adopts only the original query under its current native capture. Neither
    /// success nor WithinKnownLimits is effect permission. Errors retain their
    /// exact cause and a separate operational hold, never fabricated zero usage.
    pub(crate) fn apply_budget_activity_read(&mut self, read: RuntimeBudgetActivityRead) -> bool {
        let RuntimeBudgetActivityRead { work, observed } = read;
        let Some(entry) = self
            .agent
            .budget_memberships
            .entries
            .get(&work.turn.conversation_id)
        else {
            return false;
        };
        if !work.identity.ptr_eq(&Arc::downgrade(&entry.identity))
            || self
                .runtime_budget_request_owner(&work.turn)
                .ok()
                .flatten()
                .is_none_or(|current| {
                    current.member != work.owner.member
                        || current.binding_owner != work.owner.binding_owner
                        || current.store != work.owner.store
                })
        {
            return false;
        }
        let root = key(&work.owner.member);
        let Some(state) = self.agent.budget_memberships.activity.get_mut(&root) else {
            return false;
        };
        if state
            .pending
            .as_ref()
            .is_none_or(|pending| !pending.ptr_eq(&Arc::downgrade(&work.token)))
        {
            return false;
        }
        state.pending = None;
        let was_exhausted = state.exhausted();
        let mut policy_advanced = false;
        match observed {
            Ok(current) => {
                if state.observed.as_ref().is_some_and(|old| {
                    current.revisions.projection < old.revisions.projection
                        || current.revisions.root_policy < old.revisions.root_policy
                        || current.revisions.accounting < old.revisions.accounting
                        || current.known.input < old.known.input
                        || current.known.output < old.known.output
                }) {
                    state.failure =
                        Some(MezError::conflict("budget activity observation regressed"));
                } else {
                    policy_advanced = state.observed.as_ref().is_some_and(|old| {
                        current.revisions.projection > old.revisions.projection
                            || current.revisions.root_policy > old.revisions.root_policy
                    });
                    state.observed = Some(current);
                    state.failure = None;
                    self.agent
                        .budget_memberships
                        .activity_capture_failures
                        .remove(&work.turn.conversation_id);
                }
            }
            Err(error) => state.failure = Some(error),
        }
        let exhausted = state.exhausted();
        let release_observed =
            was_exhausted && policy_advanced && !exhausted && !state.operationally_inhibited();
        let turns = self
            .agent_turn_ledger()
            .turns()
            .iter()
            .filter(|turn| self.budget_activity_key_for_turn(&turn.turn_id).as_ref() == Some(&root))
            .map(|turn| turn.turn_id.clone())
            .collect::<Vec<_>>();
        let mut expedited = false;
        for turn in turns {
            self.agent
                .agent_scheduler
                .set_budget_exhausted(&turn, exhausted);
            // A qualified sufficient revision is a wake hint, not permission.
            // Preserve the original Work/cell and shared inactive interval;
            // preparation and the native writer still revalidate everything.
            // A live query or issued source must not become another descriptor;
            // independent lifecycle/permission gates remain authoritative at
            // preparation and transfer, not this descriptive wake boundary.
            if release_observed
                && self.budget_persistence_is_numerically_held(&turn)
                && let Some(owner) = self
                    .agent
                    .agent_provider_persistence_generations
                    .get_mut(&turn)
                && !owner.budget_reoffer_queued
                && owner.issuance.unclaimed()
                && owner
                    .budget_claim
                    .as_ref()
                    .is_some_and(RuntimeBudgetEffectClaim::available)
                && owner.budget_work.is_some()
            {
                owner.budget_retry_after = Some(std::time::Instant::now());
                expedited = true;
            }
        }
        if expedited {
            self.reoffer_budget_persistence_work();
        }
        true
    }

    /// Only descriptive actor metadata is reclaimed, and only under pressure.
    /// Membership/preparation custody and durable accounts remain untouched.
    /// A still-owned query pins its projection even after membership departure;
    /// neither this sweep nor query completion attests effect retirement.
    fn reclaim_detached_budget_activity(&mut self) {
        let budgets = &mut self.agent.budget_memberships;
        let roots = budgets
            .entries
            .values()
            .filter_map(|entry| {
                entry
                    .member
                    .as_ref()
                    .map(key)
                    .or_else(|| match &entry.source {
                        super::Source::Inherited { parent, .. } => Some(key(parent)),
                        _ => None,
                    })
            })
            .collect::<std::collections::BTreeSet<_>>();
        budgets.activity.retain(|root, state| {
            roots.contains(root) || state.pending.as_ref().and_then(Weak::upgrade).is_some()
        });
    }

    fn budget_activity_key_for_turn(&self, turn_id: &str) -> Option<RootKey> {
        let turn = self.agent_turn_ledger().turn(turn_id)?;
        let entry = self
            .agent
            .budget_memberships
            .entries
            .get(&turn.conversation_id)?;
        if let Some(member) = &entry.member {
            return Some(key(member));
        }
        // A genuine delegated constructor freezes the activated parent before
        // the child becomes runnable. Depth/labels/current pane cannot supply it.
        match &entry.source {
            super::Source::Inherited { parent, .. } => Some(key(parent)),
            _ => None,
        }
    }

    /// Local deny-only projection. Absence leaves staged callers unchanged;
    /// installed pending/unavailable roots are distinct from numeric exhaustion.
    pub(crate) fn budget_activity_inhibits_turn(&self, turn_id: &str) -> bool {
        self.budget_activity_operationally_inhibits_turn(turn_id)
            || self
                .budget_activity_key_for_turn(turn_id)
                .and_then(|key| self.agent.budget_memberships.activity.get(&key))
                .is_some_and(RootActivity::exhausted)
    }

    /// Distinguishes an observed numeric hold from a read or integrity failure.
    #[cfg(test)]
    pub(crate) fn budget_activity_has_only_numeric_hold_for_tests(&self, turn_id: &str) -> bool {
        self.budget_activity_inhibits_turn(turn_id)
            && !self.budget_activity_operationally_inhibits_turn(turn_id)
    }

    /// A positive observed lift, not merely the absence of a numeric-only hold.
    #[cfg(test)]
    pub(crate) fn budget_activity_observed_unlimited_input_for_tests(&self, turn_id: &str) -> bool {
        !self.budget_activity_inhibits_turn(turn_id)
            && self
                .budget_activity_observed_limits_for_tests(turn_id)
                .is_some_and(|limits| {
                    limits.input == mez_agent::token_budget::TokenLimit::Unlimited
                })
    }

    /// Returns the actor's actual adopted limits, including while exhausted.
    #[cfg(test)]
    pub(crate) fn budget_activity_observed_limits_for_tests(
        &self,
        turn_id: &str,
    ) -> Option<mez_agent::token_budget::BudgetLimits> {
        self.budget_activity_key_for_turn(turn_id)
            .and_then(|key| self.agent.budget_memberships.activity.get(&key))
            .and_then(|state| state.observed.as_ref())
            .and_then(|state| state.limits)
    }

    /// A live same-root read will coalesce another capture. This is not a
    /// policy observation, and a dropped token does not keep this gate closed.
    pub(in crate::runtime::agent) fn budget_activity_read_is_in_flight(
        &self,
        turn_id: &str,
    ) -> bool {
        self.budget_activity_key_for_turn(turn_id)
            .and_then(|key| self.agent.budget_memberships.activity.get(&key))
            .and_then(|state| state.pending.as_ref())
            .and_then(Weak::upgrade)
            .is_some()
    }

    /// A native claim may predate a numeric crossing, never an unresolved
    /// membership/read/integrity refusal. Adoption acknowledgment is not proof
    /// that these independently retained operational gates were cleared.
    pub(in crate::runtime::agent) fn budget_activity_operationally_inhibits_turn(
        &self,
        turn_id: &str,
    ) -> bool {
        if let Some(turn) = self.agent_turn_ledger().turn(turn_id)
            && let Some(failure) = self
                .agent
                .budget_memberships
                .activity_capture_failures
                .get(&turn.conversation_id)
            && self
                .agent
                .budget_memberships
                .entries
                .get(&turn.conversation_id)
                .is_some_and(|entry| failure.identity.ptr_eq(&Arc::downgrade(&entry.identity)))
        {
            return true;
        }
        self.budget_activity_key_for_turn(turn_id)
            .and_then(|key| self.agent.budget_memberships.activity.get(&key))
            .is_some_and(RootActivity::operationally_inhibited)
    }
}
