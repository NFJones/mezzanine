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
use crate::storage::token_usage::budget::receipts::BudgetReceiptSettlement;
use std::sync::{Arc, Weak};

mod native_claim;
mod policy_notice;
mod root_drain;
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
pub(crate) use root_drain::{RuntimeBudgetRootReport, RuntimeBudgetRootState};

pub(in crate::runtime::agent) type RootKey = (String, String);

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
    pane: Option<String>,
    drain_state: Option<root_drain::RuntimeBudgetRootState>,
    drain_notice_pending: bool,
    accounting_drain_notified: bool,
    transcript_drain_notified: bool,
    sqlite_drain_notified: bool,
    filesystem_drain_notified: bool,
    native_shell_drain_notified: bool,
    external_drain_notified: bool,
    child_cleanup_drain_notified: bool,
    request_wait_drain_notified: bool,
    joined_result_drain_notified: bool,
    // No dispatch or delivery authority survives here. Keep even an abandoned
    // witness until the host proves retirement; dropping it is not evidence.
    native_shell_joins: Vec<crate::runtime::RuntimeNativeShellJoinWitness>,
}

/// Deny-only floor from the exact terminal receipt. A stale query may retire
/// its token but cannot supersede this evidence or clear an independent fault.
#[derive(Debug)]
pub(super) struct CompletionCrossing {
    revisions: crate::storage::token_usage::budget::admission::BudgetAdmissionRevisions,
    known: mez_agent::token_budget::UsageTotals,
    coverage: mez_agent::token_budget::UsageCoverage,
}

impl CompletionCrossing {
    fn covered_by(&self, observed: &BudgetAdmissionWaitState) -> bool {
        observed.revisions.projection >= self.revisions.projection
            && observed.revisions.root_policy >= self.revisions.root_policy
            && observed.revisions.accounting >= self.revisions.accounting
            && observed.known.input >= self.known.input
            && observed.known.output >= self.known.output
    }
}

// Bound outstanding original joins independently of historical turn IDs. A
// full slot withholds only a new shell transfer for this root, never cleanup.
const MAX_NATIVE_SHELL_JOINS_PER_ROOT: usize = 64;

impl RootActivity {
    fn native_shell_join_pending(&self) -> bool {
        self.native_shell_joins.iter().any(|join| !join.retired())
    }

    fn has_native_shell_join_capacity(&mut self) -> bool {
        self.native_shell_joins.retain(|join| !join.retired());
        self.native_shell_joins.len() < MAX_NATIVE_SHELL_JOINS_PER_ROOT
    }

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

fn entry_activity_root(entry: &super::Entry) -> Option<RootKey> {
    // Delegation freezes the activated parent before the child can run.
    // An unresolved child still retains that root, not a pane or agent label.
    entry
        .member
        .as_ref()
        .map(key)
        .or_else(|| match &entry.source {
            super::Source::Inherited { parent, .. } => Some(key(parent)),
            _ => None,
        })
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

    /// Isolates the production sweep's receipt pins from the membership pin.
    /// Restore the exact membership before another actor operation can run.
    #[cfg(test)]
    pub(crate) fn sweep_budget_activity_without_membership_for_tests(
        &mut self,
        member: &BudgetMembership,
    ) -> bool {
        let root = key(member);
        let budgets = &mut self.agent.budget_memberships;
        assert!(budgets.activity.contains_key(&root));
        let entry = budgets.entries.remove(&member.conversation).unwrap();
        let sweep = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            self.reclaim_detached_budget_activity();
        }));
        let budgets = &mut self.agent.budget_memberships;
        budgets.entries.insert(member.conversation.clone(), entry);
        if let Err(panic) = sweep {
            std::panic::resume_unwind(panic);
        }
        budgets.activity.contains_key(&root)
    }

    /// Exercises projection only; the actor/receipt qualification is tested by
    /// the connected completion waiter fixtures.
    #[cfg(test)]
    pub(crate) fn project_budget_completion_crossing_for_tests(
        &mut self,
        member: &BudgetMembership,
        settled: &BudgetReceiptSettlement,
    ) {
        self.retain_budget_completion_crossing(member, settled);
    }

    /// Model a reclaimed parent and a waiting child without adding native
    /// bindings or durable accounts. Only the metadata sweep is under test.
    #[cfg(test)]
    pub(crate) fn with_crossing_pressure_for_tests<T>(
        &mut self,
        member: &BudgetMembership,
        exercise: impl FnOnce(&mut Self, &BudgetMembership) -> T,
    ) -> T {
        let budgets = &mut self.agent.budget_memberships;
        let entry = budgets.entries.get_mut(&member.conversation).unwrap();
        assert_eq!(entry.member.as_ref(), Some(member));
        let original = entry.clone();
        let mut other_entry = original.clone();
        entry.member = None;
        entry.lease = None;
        entry.ready = false;
        entry.source = super::Source::Inherited {
            parent: member.clone(),
            operation: "fixture-child".to_owned(),
            started_at: 1,
        };
        let mut other = member.clone();
        other.conversation = "fixture-other-conversation".to_owned();
        other.root = mez_agent::token_budget::BudgetRootId::new("fixture-other-root").unwrap();
        other_entry.member = Some(other.clone());
        other_entry.lease = None;
        other_entry.ready = false;
        assert!(
            budgets
                .entries
                .insert(other.conversation.clone(), other_entry)
                .is_none()
        );
        for index in 1..super::RUNTIME_BUDGET_MEMBERSHIP_LIMIT {
            budgets.completion_crossings.insert(
                ("fixture-detached".to_owned(), format!("root-{index}")),
                CompletionCrossing {
                    revisions:
                        crate::storage::token_usage::budget::admission::BudgetAdmissionRevisions {
                            projection: 1,
                            root_policy: 1,
                            accounting: 2,
                        },
                    known: mez_agent::token_budget::UsageTotals {
                        input: 11,
                        output: 3,
                    },
                    coverage: mez_agent::token_budget::UsageCoverage {
                        input_complete: true,
                        output_complete: true,
                    },
                },
            );
        }
        assert_eq!(
            budgets.completion_crossings.len(),
            super::RUNTIME_BUDGET_MEMBERSHIP_LIMIT
        );
        let result = exercise(self, &other);
        let budgets = &mut self.agent.budget_memberships;
        budgets
            .entries
            .insert(member.conversation.clone(), original);
        budgets.entries.remove(&other.conversation);
        budgets.completion_crossings.remove(&key(&other));
        result
    }

    #[cfg(test)]
    pub(crate) fn budget_completion_crossing_count_for_tests(&self) -> usize {
        self.agent.budget_memberships.completion_crossings.len()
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

    /// Called only after the actor qualifies the original settled claim. Do not
    /// replace an existing query or use this deny-only evidence to lift a hold.
    pub(super) fn retain_budget_completion_crossing(
        &mut self,
        member: &BudgetMembership,
        settled: &BudgetReceiptSettlement,
    ) {
        let root = key(member);
        let budgets = &mut self.agent.budget_memberships;
        if !budgets.completion_crossings.contains_key(&root)
            && budgets.completion_crossings.len() >= super::RUNTIME_BUDGET_MEMBERSHIP_LIMIT
        {
            let live = budgets.retained_activity_roots();
            budgets
                .completion_crossings
                .retain(|root, _| live.contains(root));
        }
        let floor = CompletionCrossing {
            revisions: settled.revisions,
            known: settled.known,
            coverage: settled.coverage,
        };
        if budgets
            .activity
            .get(&root)
            .and_then(|state| state.observed.as_ref())
            .is_some_and(|observed| observed.limits.is_some() && floor.covered_by(observed))
        {
            return;
        }
        if let Some(previous) = budgets.completion_crossings.get_mut(&root) {
            let floor_supersedes_accounting =
                floor.revisions.accounting >= previous.revisions.accounting;
            previous.revisions.projection = previous
                .revisions
                .projection
                .max(floor.revisions.projection);
            previous.revisions.root_policy = previous
                .revisions
                .root_policy
                .max(floor.revisions.root_policy);
            previous.revisions.accounting = previous
                .revisions
                .accounting
                .max(floor.revisions.accounting);
            previous.known.input = previous.known.input.max(floor.known.input);
            previous.known.output = previous.known.output.max(floor.known.output);
            if floor_supersedes_accounting {
                // Coverage is a property of one accounting revision, not a
                // permanent AND across receipts. A transient incomplete
                // observation while another attempt settles must not mask a
                // later complete terminal observation at a newer revision.
                previous.coverage = floor.coverage;
            }
        } else {
            // The current capture has an activated member, so at least one
            // slot belongs to this root after pruning at the membership bound.
            budgets.completion_crossings.insert(root.clone(), floor);
        }
        let turns: Vec<_> = self
            .agent_turn_ledger()
            .turns()
            .iter()
            .filter(|turn| self.budget_activity_key_for_turn(&turn.turn_id).as_ref() == Some(&root))
            .map(|turn| turn.turn_id.clone())
            .collect();
        for turn in turns {
            self.agent.agent_scheduler.set_budget_exhausted(&turn, true);
        }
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
        let budgets = &mut self.agent.budget_memberships;
        let Some(state) = budgets.activity.get_mut(&root) else {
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
        state.pane = Some(work.turn.pane_id.clone());
        let crossing = budgets.completion_crossings.get(&root);
        let was_exhausted = crossing.is_some() || state.exhausted();
        let was_operationally_inhibited = state.operationally_inhibited();
        let mut policy_advanced = false;
        let mut adopted = false;
        match observed {
            Ok(current) if crossing.is_some_and(|floor| !floor.covered_by(&current)) => {
                // This query predates the settled crossing. It consumed only
                // its own token; the last qualified state is unchanged.
            }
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
                    }) || crossing.is_some_and(|floor| {
                        current.revisions.projection > floor.revisions.projection
                            || current.revisions.root_policy > floor.revisions.root_policy
                    });
                    if current.limits.is_some() {
                        budgets.completion_crossings.remove(&root);
                    }
                    state.observed = Some(current);
                    state.failure = None;
                    adopted = true;
                    budgets
                        .activity_capture_failures
                        .remove(&work.turn.conversation_id);
                }
            }
            Err(error) => state.failure = Some(error),
        }
        let exhausted = budgets.completion_crossings.contains_key(&root) || state.exhausted();
        let release_observed =
            was_exhausted && policy_advanced && !exhausted && !state.operationally_inhibited();
        if (was_exhausted || was_operationally_inhibited)
            && !exhausted
            && !state.operationally_inhibited()
        {
            self.note_request_stall_settlement();
        }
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
        if adopted {
            self.present_budget_effect_drains(&root, &work.turn.pane_id);
        }
        self.sync_budget_root_drain_notice(&root);
        true
    }

    /// Positive component evidence only; missing receipts cannot establish
    /// physical retirement, required bookkeeping, or whole-root quiescence.
    fn present_budget_effect_drains(&mut self, root: &RootKey, pane: &str) {
        // A live accounting owner still owns issued expense; a stale
        // observed snapshot alone is not positive settlement evidence.
        let accounting = self
            .agent
            .provider_accounting_owners
            .values()
            .any(|owner| owner.budget_root.as_ref() == Some(root))
            || self
                .agent
                .compaction_accounting_owners
                .values()
                .any(|owner| owner.registered_budget_root() == Some(root))
            || self
                .agent
                .remember_accounting_owners
                .values()
                .any(|owner| owner.registered_budget_root() == Some(root))
            || self
                .agent
                .budget_memberships
                .activity
                .get(root)
                .and_then(|state| state.observed.as_ref())
                .is_some_and(|state| state.root_unsettled_attempts > 0);
        let filesystem = self.filesystem_budget_settlement_pending(root);
        let native_shell =
            self.native_budget_settlement_pending(root) || self.native_shell_join_pending(root);
        let external = self.external_budget_settlement_pending(root);
        let transcript = self.persistence.required_terminal_archive_pending(root)
            || self
                .pending_budget_group_archive_roots()
                .any(|owner| owner == root)
            || self
                .agent
                .replay_epoch_publications
                .values()
                .any(|work| work.budget_root() == Some(root));
        let child_cleanup = self.budget_child_cleanup_pending(root);
        let request_wait = self
            .pending_budget_request_wait_roots()
            .any(|owner| owner == root);
        let joined_result = self
            .pending_budget_joined_result_roots()
            .any(|owner| owner == root);
        self.present_budget_effect_drain(root, pane, request_wait, "targeted wait", |state| {
            &mut state.request_wait_drain_notified
        });
        self.present_budget_effect_drain(
            root,
            pane,
            joined_result,
            "joined task result",
            |state| &mut state.joined_result_drain_notified,
        );
        self.present_budget_effect_drain(
            root,
            pane,
            child_cleanup,
            "child pane cleanup",
            |state| &mut state.child_cleanup_drain_notified,
        );
        self.present_budget_effect_drain(root, pane, transcript, "required transcript", |state| {
            &mut state.transcript_drain_notified
        });
        self.present_budget_effect_drain(root, pane, accounting, "provider accounting", |state| {
            &mut state.accounting_drain_notified
        });
        let sqlite = self
            .agent
            .persistence_custody
            .issued_budget_roots()
            .any(|owner| owner == root);
        self.present_budget_effect_drain(root, pane, sqlite, "SQLite action", |state| {
            &mut state.sqlite_drain_notified
        });
        self.present_budget_effect_drain(root, pane, filesystem, "filesystem", |state| {
            &mut state.filesystem_drain_notified
        });
        self.present_budget_effect_drain(root, pane, native_shell, "native shell", |state| {
            &mut state.native_shell_drain_notified
        });
        self.present_budget_effect_drain(root, pane, external, "external action", |state| {
            &mut state.external_drain_notified
        });
    }

    fn present_budget_effect_drain(
        &mut self,
        root: &RootKey,
        pane: &str,
        pending: bool,
        component: &'static str,
        notified: fn(&mut RootActivity) -> &mut bool,
    ) {
        let activity = &mut self.agent.budget_memberships.activity;
        let Some(state) = activity.get_mut(root) else {
            return;
        };
        if !pending {
            *notified(state) = false;
            return;
        }
        // Unavailable policy is not a lift. Keep the last notification for
        // the same pending settlement until a qualified within-limit read.
        if state
            .observed
            .as_ref()
            .and_then(|read| read.limits)
            .is_none()
        {
            return;
        }
        if !state.exhausted() {
            *notified(state) = false;
            return;
        }
        if !*notified(state)
            && self
                .append_agent_status_text_to_terminal_buffer(
                    pane,
                    &format!(
                        "agent: session token budget draining; root {}; original {component} settlement pending",
                        root.1
                    ),
                )
                .is_ok()
            && let Some(state) = self.agent.budget_memberships.activity.get_mut(root)
        {
            *notified(state) = true;
        }
    }

    /// Only descriptive actor metadata is reclaimed, and only under pressure.
    /// Membership/preparation custody and durable accounts remain untouched.
    /// Existing qualified settlement owners pin the original slot even after
    /// membership departure; activity metadata is descriptive only.
    fn reclaim_detached_budget_activity(&mut self) {
        self.reclaim_retired_replay_writers();
        let mut roots = self.agent.budget_memberships.retained_activity_roots();
        roots.extend(
            self.pending_budget_shell_roots()
                .chain(self.pending_budget_external_roots())
                .chain(self.pending_budget_filesystem_roots())
                .chain(self.persistence.required_terminal_archive_roots())
                .chain(self.pending_budget_group_archive_roots())
                .chain(self.pending_budget_request_wait_roots())
                .chain(self.pending_budget_joined_result_roots())
                .chain(self.agent.persistence_custody.issued_budget_roots())
                .chain(
                    self.agent
                        .provider_accounting_owners
                        .values()
                        .filter_map(|owner| owner.budget_root.as_ref()),
                )
                .chain(
                    self.agent
                        .compaction_accounting_owners
                        .values()
                        .filter_map(|owner| owner.registered_budget_root()),
                )
                .chain(
                    self.agent
                        .remember_accounting_owners
                        .values()
                        .filter_map(|owner| owner.registered_budget_root()),
                )
                .chain(
                    self.agent
                        .replay_epoch_publications
                        .values()
                        .filter_map(|work| work.budget_root()),
                )
                .cloned(),
        );
        roots.extend(
            self.agent
                .agent_provider_persistence_generations
                .values()
                .filter_map(|owner| self.budget_activity_key_for_turn(&owner.turn.turn_id)),
        );
        // Retained inference holds and settled responses both own original
        // root custody, including after membership departure.
        roots.extend(
            self.agent
                .budget_memberships
                .provider_waits
                .values()
                .filter_map(super::provider_wait::ProviderWait::original_budget_member)
                .map(|member| (member.namespace.clone(), member.root.as_str().to_owned())),
        );
        let budgets = &mut self.agent.budget_memberships;
        budgets.activity.retain(|root, state| {
            roots.contains(root)
                || state.pending.as_ref().and_then(Weak::upgrade).is_some()
                || state.native_shell_join_pending()
        });
    }

    /// Check capacity before transferring a new worker. The caller installs
    /// the witness in the same actor step, without refreshing root membership.
    pub(in crate::runtime::agent) fn can_track_native_shell_join(
        &mut self,
        root: &RootKey,
    ) -> bool {
        self.native_budget_shell_receipt_count(root) < MAX_NATIVE_SHELL_JOINS_PER_ROOT
            && self
                .agent
                .budget_memberships
                .activity
                .get_mut(root)
                .is_some_and(RootActivity::has_native_shell_join_capacity)
    }

    /// The writer-qualified activity slot was checked in this same actor step.
    pub(in crate::runtime::agent) fn track_native_shell_join(
        &mut self,
        root: &RootKey,
        join: crate::runtime::RuntimeNativeShellJoinWitness,
    ) {
        self.agent
            .budget_memberships
            .activity
            .get_mut(root)
            .expect("native shell claim checked its original activity slot")
            .native_shell_joins
            .push(join);
    }

    fn native_shell_join_pending(&self, root: &RootKey) -> bool {
        self.agent
            .budget_memberships
            .activity
            .get(root)
            .is_some_and(RootActivity::native_shell_join_pending)
    }

    /// Read only the physical-join component for the supplied original root.
    #[cfg(test)]
    pub(crate) fn native_shell_join_pending_for_tests(&self, root: &RootKey) -> bool {
        self.native_shell_join_pending(root)
    }

    /// Installs one host-owned join witness through the production capacity and
    /// tracking checks for root drain regressions.
    #[cfg(test)]
    pub(crate) fn track_native_shell_join_for_tests(
        &mut self,
        root: &(String, String),
        join: crate::runtime::RuntimeNativeShellJoinWitness,
    ) {
        assert!(self.can_track_native_shell_join(root));
        self.track_native_shell_join(root, join);
    }

    /// Descriptive ownership only. A later enrollment or replacement cannot
    /// assign this original archive to a root retroactively.
    pub(in crate::runtime::agent) fn capture_bookkeeping_budget_root(
        &self,
        turn: &mez_agent::AgentTurnRecord,
        store: &crate::storage::transcript::AgentTranscriptStore,
    ) -> Option<RootKey> {
        let root = self.capture_ready_budget_root(turn)?;
        let entry = self
            .agent
            .budget_memberships
            .entries
            .get(&turn.conversation_id)?;
        (store == &entry.transcripts).then_some(root)
    }

    /// Freezes descriptive attribution for new work under the ready accounting
    /// binding. A turn need not import history from the membership repository.
    pub(in crate::runtime::agent) fn capture_ready_budget_root(
        &self,
        turn: &mez_agent::AgentTurnRecord,
    ) -> Option<RootKey> {
        if !self.runtime_budget_assembly_enabled() || !self.runtime_budget_membership_is_ready(turn)
        {
            return None;
        }
        self.agent
            .budget_memberships
            .entries
            .get(&turn.conversation_id)?
            .member
            .as_ref()
            .map(key)
    }

    fn budget_activity_key_for_turn(&self, turn_id: &str) -> Option<RootKey> {
        let turn = self.agent_turn_ledger().turn(turn_id)?;
        let entry = self
            .agent
            .budget_memberships
            .entries
            .get(&turn.conversation_id)?;
        entry_activity_root(entry)
    }

    /// Local deny-only projection. Absence leaves staged callers unchanged;
    /// installed pending/unavailable roots are distinct from numeric exhaustion.
    pub(crate) fn budget_activity_inhibits_turn(&self, turn_id: &str) -> bool {
        self.budget_activity_operationally_inhibits_turn(turn_id)
            || self
                .budget_activity_key_for_turn(turn_id)
                .is_some_and(|key| {
                    let budgets = &self.agent.budget_memberships;
                    budgets.completion_crossings.contains_key(&key)
                        || budgets
                            .activity
                            .get(&key)
                            .is_some_and(RootActivity::exhausted)
                })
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

impl super::RuntimeBudgetMemberships {
    fn retained_activity_roots(&self) -> std::collections::BTreeSet<RootKey> {
        self.entries
            .values()
            .filter_map(entry_activity_root)
            .chain(
                self.entries
                    .values()
                    .filter_map(|entry| entry.child_cleanup.as_ref())
                    .map(|cleanup| cleanup.root.clone()),
            )
            .collect()
    }
}
