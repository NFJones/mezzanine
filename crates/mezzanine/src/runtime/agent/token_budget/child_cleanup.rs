//! Observes mandatory terminal child cleanup; never grants close or execution
//! authority. The actor owns logical close, the supervisor owns native join.
//! Their observations meet at the frozen child turn and process generation.

use super::activity::RootKey;
use crate::runtime::{PaneProcessInstance, RuntimeSessionService};
use mez_agent::AgentTurnRecord;

#[derive(Debug, Clone)]
pub(super) struct ChildCleanup {
    pub(super) root: RootKey,
    turn: String,
    instance: Option<PaneProcessInstance>,
    closed: bool,
    joined: bool,
}

impl RuntimeSessionService {
    /// Captures original accounting ownership before the close can remove the
    /// binding. Missing process provenance is not a no-process receipt.
    pub(in crate::runtime::agent) fn retain_budget_terminal_child_cleanup(
        &mut self,
        child: &AgentTurnRecord,
    ) {
        let Some(store) = self.persistence.transcript_store() else {
            return;
        };
        let Some(root) = self.capture_bookkeeping_budget_root(child, store) else {
            return;
        };
        let instance = self.adapter_owned_pane_process_instance(&child.pane_id);
        if let Some(entry) = self
            .agent
            .budget_memberships
            .entries
            .get_mut(&child.conversation_id)
        {
            entry.child_cleanup.get_or_insert_with(|| ChildCleanup {
                root,
                turn: child.turn_id.clone(),
                instance,
                closed: false,
                joined: false,
            });
        }
    }

    /// Called only after the original authorized close has returned success.
    /// Does not infer success from absent/replaced panes or a failed close.
    pub(in crate::runtime::agent) fn record_budget_terminal_child_close(
        &mut self,
        child: &AgentTurnRecord,
        original_instance: Option<&PaneProcessInstance>,
    ) {
        if let Some(entry) = self
            .agent
            .budget_memberships
            .entries
            .get_mut(&child.conversation_id)
            && let Some(cleanup) = entry.child_cleanup.as_mut()
            && cleanup.turn == child.turn_id
            && cleanup.instance.as_ref() == original_instance
        {
            cleanup.closed = true;
            if cleanup.joined {
                entry.child_cleanup = None;
            }
        }
        self.refresh_budget_drain_transition_notices();
    }

    /// Only the supervisor's internal clean JoinSet receipt may supply this
    /// fact. Ordinary or synthetic process exit events never reach this port.
    pub(crate) fn record_budget_child_native_join(&mut self, instance: &PaneProcessInstance) {
        for entry in self.agent.budget_memberships.entries.values_mut() {
            if let Some(cleanup) = entry.child_cleanup.as_mut()
                && cleanup.instance.as_ref() == Some(instance)
            {
                cleanup.joined = true;
                if cleanup.closed {
                    entry.child_cleanup = None;
                }
            }
        }
        self.refresh_budget_drain_transition_notices();
    }

    pub(super) fn budget_child_cleanup_pending(&self, root: &RootKey) -> bool {
        self.agent
            .budget_memberships
            .entries
            .values()
            .filter_map(|entry| entry.child_cleanup.as_ref())
            .any(|cleanup| &cleanup.root == root)
    }

    /// Observes only the original obligation without settling or reoffering it.
    #[cfg(test)]
    pub(crate) fn budget_child_cleanup_for_tests(
        &self,
        root: &RootKey,
        child: &AgentTurnRecord,
        instance: &PaneProcessInstance,
    ) -> Option<(bool, bool)> {
        self.agent
            .budget_memberships
            .entries
            .get(&child.conversation_id)
            .and_then(|entry| entry.child_cleanup.as_ref())
            .filter(|cleanup| {
                &cleanup.root == root
                    && cleanup.turn == child.turn_id
                    && cleanup.instance.as_ref() == Some(instance)
            })
            .map(|cleanup| (cleanup.closed, cleanup.joined))
    }
}
