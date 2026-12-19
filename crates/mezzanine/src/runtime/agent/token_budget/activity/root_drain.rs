//! Canonical root drain inventory and local quiescence projection.
//!
//! This is descriptive status only. It never grants a claim, cancels an issued
//! effect, or replaces the original completion/retirement owners.

use super::*;
use crate::storage::token_usage::budget::admission::BudgetAdmissionRevisions;
use crate::storage::token_usage::budget::membership::BudgetMembership;
use mez_agent::token_budget::{BudgetLimits, BudgetRootId, UsageCoverage, UsageTotals};

/// Root budget state from the authoritative observed policy/accounting and the
/// canonical issued-work inventory. Only proved settlement is quiescent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RuntimeBudgetRootState {
    Open,
    BudgetExhaustedDraining,
    BudgetExhaustedQuiescent,
    /// Pending read, read failure, missing policy, or an incomplete binding.
    OperationalHold,
}

/// Bounded local root report. No payload, peer content, or model explanation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RuntimeBudgetRootReport {
    pub(crate) namespace: String,
    pub(crate) root: BudgetRootId,
    pub(crate) state: RuntimeBudgetRootState,
    pub(crate) limits: Option<BudgetLimits>,
    pub(crate) known: UsageTotals,
    pub(crate) coverage: UsageCoverage,
    pub(crate) exhausted_input: bool,
    pub(crate) exhausted_output: bool,
    pub(crate) outstanding_attempts: i64,
    pub(crate) root_outstanding: bool,
    pub(crate) revisions: Option<BudgetAdmissionRevisions>,
    pub(crate) pending_components: Vec<&'static str>,
}

impl RuntimeBudgetRootReport {
    #[cfg_attr(
        not(test),
        allow(dead_code, reason = "local status consumers are downstream")
    )]
    pub(crate) fn is_quiescent(&self) -> bool {
        self.state == RuntimeBudgetRootState::BudgetExhaustedQuiescent
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct RootDrainInventory {
    pub(super) provider_result: bool,
    pub(super) provider_persistence: bool,
    pub(super) request_wait: bool,
    pub(super) joined_result: bool,
    pub(super) child_cleanup: bool,
    pub(super) transcript: bool,
    pub(super) accounting: bool,
    pub(super) sqlite: bool,
    pub(super) filesystem: bool,
    pub(super) native_shell: bool,
    pub(super) external: bool,
}

impl RootDrainInventory {
    pub(super) fn pending_components(&self) -> Vec<&'static str> {
        let mut pending = Vec::new();
        for (is_pending, name) in [
            (self.request_wait, "targeted wait"),
            (self.joined_result, "joined task result"),
            (self.child_cleanup, "child pane cleanup"),
            (self.transcript, "required transcript"),
            (self.accounting, "provider accounting"),
            (self.provider_result, "retained provider result"),
            (self.provider_persistence, "provider persistence"),
            (self.sqlite, "SQLite action"),
            (self.filesystem, "filesystem"),
            (self.native_shell, "native shell"),
            (self.external, "external action"),
        ] {
            if is_pending {
                pending.push(name);
            }
        }
        pending
    }
}

fn member_matches_root(member: &BudgetMembership, root: &RootKey) -> bool {
    member.namespace == root.0 && member.root.as_str() == root.1
}

impl RuntimeSessionService {
    pub(super) fn root_drain_inventory(&self, root: &RootKey) -> RootDrainInventory {
        let provider_result = self
            .agent
            .budget_memberships
            .provider_waits
            .values()
            .any(|wait| {
                wait.settled_budget_member()
                    .is_some_and(|member| member_matches_root(member, root))
            });
        let provider_persistence = self
            .agent
            .agent_provider_persistence_generations
            .values()
            .any(|owner| {
                self.budget_activity_key_for_turn(&owner.turn.turn_id)
                    .as_ref()
                    == Some(root)
                    || self
                        .runtime_budget_request_owner(&owner.turn)
                        .ok()
                        .flatten()
                        .is_some_and(|original| member_matches_root(&original.member, root))
            });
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
        let transcript = self.persistence.required_terminal_archive_pending(root)
            || self
                .pending_budget_group_archive_roots()
                .any(|owner| owner == root)
            || self
                .agent
                .replay_epoch_publications
                .values()
                .any(|work| work.budget_root() == Some(root));
        RootDrainInventory {
            provider_result,
            provider_persistence,
            request_wait: self
                .pending_budget_request_wait_roots()
                .any(|owner| owner == root),
            joined_result: self
                .pending_budget_joined_result_roots()
                .any(|owner| owner == root),
            child_cleanup: self.budget_child_cleanup_pending(root),
            transcript,
            accounting,
            sqlite: self
                .agent
                .persistence_custody
                .issued_budget_roots()
                .any(|owner| owner == root),
            filesystem: self.filesystem_budget_settlement_pending(root),
            native_shell: self.native_budget_settlement_pending(root)
                || self.native_shell_join_pending(root),
            external: self.external_budget_settlement_pending(root),
        }
    }

    /// Report only observed/retained state for the original root. Quiescent is
    /// returned only for a qualified within-policy exhausted root whose entire
    /// canonical issued-work inventory is positively settled.
    pub(crate) fn runtime_budget_root_report(
        &self,
        root: &RootKey,
    ) -> Option<RuntimeBudgetRootReport> {
        let budgets = &self.agent.budget_memberships;
        let activity = budgets.activity.get(root);
        let crossing = budgets.completion_crossings.get(root);
        if activity.is_none() && crossing.is_none() {
            return None;
        }
        let root_id = BudgetRootId::new(root.1.clone()).ok()?;
        let observed = activity.and_then(|state| state.observed.as_ref());
        let limits = observed.and_then(|state| state.limits);
        let crossing_newer = crossing
            .is_some_and(|crossing| observed.is_none_or(|observed| !crossing.covered_by(observed)));
        let known = if crossing_newer {
            crossing.map(|crossing| crossing.known).unwrap_or_default()
        } else {
            observed.map(|state| state.known).unwrap_or_default()
        };
        let coverage = if crossing_newer {
            crossing
                .map(|crossing| crossing.coverage)
                .unwrap_or_default()
        } else {
            observed.map(|state| state.coverage).unwrap_or_default()
        };
        let revisions = if crossing_newer {
            crossing.map(|crossing| crossing.revisions)
        } else {
            observed.map(|state| state.revisions)
        };
        let exhausted_input = limits.is_some_and(|limits| limits.input.exhausted(known.input));
        let exhausted_output = limits.is_some_and(|limits| limits.output.exhausted(known.output));
        let pending_components = self.root_drain_inventory(root).pending_components();
        let capture_failed = budgets.entries.iter().any(|(conversation, entry)| {
            entry_activity_root(entry).as_ref() == Some(root)
                && budgets
                    .activity_capture_failures
                    .get(conversation)
                    .is_some_and(|failure| {
                        failure
                            .identity
                            .ptr_eq(&std::sync::Arc::downgrade(&entry.identity))
                    })
        });
        let operational_hold =
            capture_failed || activity.is_none_or(RootActivity::operationally_inhibited);
        let numeric_exhausted = crossing.is_some() || exhausted_input || exhausted_output;
        let state = if operational_hold {
            RuntimeBudgetRootState::OperationalHold
        } else if numeric_exhausted {
            if pending_components.is_empty() {
                RuntimeBudgetRootState::BudgetExhaustedQuiescent
            } else {
                RuntimeBudgetRootState::BudgetExhaustedDraining
            }
        } else {
            RuntimeBudgetRootState::Open
        };
        Some(RuntimeBudgetRootReport {
            namespace: root.0.clone(),
            root: root_id,
            state,
            limits,
            known,
            coverage,
            exhausted_input,
            exhausted_output,
            outstanding_attempts: observed.map_or(0, |state| state.root_unsettled_attempts),
            root_outstanding: observed.is_some_and(|state| state.root_unsettled_attempts > 0),
            revisions,
            pending_components,
        })
    }

    /// Emit one local transition notice only when the proved root phase changes.
    /// Repeated withdrawals while draining remain suppressed as the same state.
    pub(in crate::runtime::agent) fn sync_budget_root_drain_notice(&mut self, root: &RootKey) {
        let Some(report) = self.runtime_budget_root_report(root) else {
            return;
        };
        let state = report.state;
        let previous = self
            .agent
            .budget_memberships
            .activity
            .get(root)
            .and_then(|state| state.drain_state);
        if previous == Some(state) {
            if let Some(activity) = self.agent.budget_memberships.activity.get_mut(root) {
                activity.drain_notice_pending = false;
            }
            return;
        }
        let emit = matches!(
            state,
            RuntimeBudgetRootState::BudgetExhaustedDraining
                | RuntimeBudgetRootState::BudgetExhaustedQuiescent
        );
        if !emit {
            // Transient operational holds do not invalidate a previously
            // proved drain/quiescent transition. Only an explicit Open phase
            // resets the dedup record for a later genuine exhaustion.
            if state == RuntimeBudgetRootState::Open
                && let Some(activity) = self.agent.budget_memberships.activity.get_mut(root)
            {
                activity.drain_state = Some(RuntimeBudgetRootState::Open);
                activity.drain_notice_pending = false;
            }
            return;
        }
        let Some(pane) = self
            .agent
            .budget_memberships
            .activity
            .get(root)
            .and_then(|state| state.pane.clone())
            .or_else(|| {
                self.agent
                    .budget_memberships
                    .entries
                    .values()
                    .find(|entry| {
                        entry_activity_root(entry).as_ref() == Some(root) && entry.member.is_some()
                    })
                    .map(|entry| entry.pane.clone())
            })
        else {
            if let Some(activity) = self.agent.budget_memberships.activity.get_mut(root) {
                activity.drain_notice_pending = matches!(
                    state,
                    RuntimeBudgetRootState::BudgetExhaustedDraining
                        | RuntimeBudgetRootState::BudgetExhaustedQuiescent
                );
            }
            return;
        };
        let text = match state {
            RuntimeBudgetRootState::BudgetExhaustedDraining => format!(
                "agent: token budget state; root {}; BudgetExhausted/Draining",
                report.root.as_str(),
            ),
            RuntimeBudgetRootState::BudgetExhaustedQuiescent => format!(
                "agent: token budget state; root {}; BudgetExhausted/Quiescent; settled",
                report.root.as_str(),
            ),
            _ => return,
        };
        if self
            .append_ephemeral_agent_status_text_to_terminal_buffer(&pane, &text)
            .is_ok()
            && let Some(activity) = self.agent.budget_memberships.activity.get_mut(root)
        {
            activity.drain_state = Some(state);
            activity.drain_notice_pending = false;
        } else if let Some(activity) = self.agent.budget_memberships.activity.get_mut(root) {
            activity.drain_notice_pending = true;
        }
    }

    /// Cheap boundary sweep: only roots already announced draining can settle.
    pub(crate) fn refresh_budget_drain_transition_notices(&mut self) {
        if !self.agent.budget_memberships.enabled {
            return;
        }
        let roots = self
            .agent
            .budget_memberships
            .activity
            .iter()
            .filter(|(_, state)| {
                state.drain_notice_pending
                    || state.drain_state == Some(RuntimeBudgetRootState::BudgetExhaustedDraining)
            })
            .map(|(root, _)| root.clone())
            .collect::<Vec<_>>();
        for root in roots {
            self.sync_budget_root_drain_notice(&root);
        }
    }
}
