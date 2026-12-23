//! Local successful task handoff for plain waits. Bridge payloads do not
//! establish ownership, and retiring a detached pane does not retire delivery.

use mez_agent::ContextEventSequence;

use super::request_waits::ParentAnchor;
use super::{AgentTurnRecord, AgentTurnState, Result, RuntimeSessionService};

/// One exact child turn's bounded output, owned by a single active parent turn.
#[derive(Debug, Clone)]
pub(super) struct OwnedChildCompletion {
    parent: AgentTurnRecord,
    incarnation: mez_agent::messaging::MessageNativeIncarnation,
    anchor: ParentAnchor,
    label: String,
    content: String,
    sequence: Option<ContextEventSequence>,
    pinned: bool,
    wake_admitted: bool,
}

impl RuntimeSessionService {
    /// Called only from terminal execution/state publication after loop and
    /// workflow ownership has been resolved, while the native route still exists.
    /// Returns the native output label for the bridge's presentation reference.
    pub(super) fn retain_owned_child_completion(
        &mut self,
        child: &AgentTurnRecord,
        output: &str,
    ) -> Option<String> {
        if !self.subagent_lineage_has_live_parent_authority(&child.agent_id)
            || self.pane_is_closing(&child.pane_id)
            || (child.cooperation_mode.is_none()
                && child.trigger == mez_agent::AgentTurnTrigger::UserPrompt)
            || matches!(
                child.cooperation_mode.as_deref(),
                Some("routed-worker" | "macro-step" | "macro-orchestration")
            )
            || self
                .agent
                .macro_managed_subagent_agents
                .contains_key(&child.agent_id)
            || self
                .agent
                .settled_subagent_result_turns
                .contains(&child.turn_id)
            || self
                .agent_turn_ledger()
                .turn(&child.turn_id)
                .is_none_or(|current| {
                    current.agent_id != child.agent_id
                        || current.conversation_id != child.conversation_id
                        || current.started_at_unix_seconds != child.started_at_unix_seconds
                })
            || self
                .agent_shell_store()
                .get(&child.pane_id)
                .is_none_or(|shell| shell.session_id != child.conversation_id)
        {
            return None;
        }
        let lineage = self.subagent_lineage(&child.agent_id)?;
        let parent = self.runtime_agent_active_turn(&lineage.parent_agent_id)?;
        let shell = self.agent_shell_store().get(&parent.pane_id)?;
        // Persistent tasks can run on a later prompt in the owned conversation.
        // A detached task instead needs its exact live spawn route.
        let owned = if let Some(owner) = self.persistent_subagent(&child.agent_id) {
            owner.parent_agent_id == parent.agent_id
                && owner.parent_conversation_id == parent.conversation_id
                && owner.conversation_id == child.conversation_id
        } else {
            self.subagent_task_parent(&child.turn_id).as_deref() == Some(parent.agent_id.as_str())
                && self.owns_detached_task_completion(&parent, child)
        };
        if !owned || self.pane_is_closing(&parent.pane_id) {
            return None;
        }
        let label = format!("owned-child-completion:{}", child.turn_id);
        let output = output.chars().take(3072).collect::<String>();
        let content = format!(
            "[local owned-child terminal occurrence]\noccurrence_id={label}\nchild_agent={} child_task={} child_conversation={} outcome=completed\n[untrusted child output]\n{output}\n[end untrusted child output]\n{}",
            child.agent_id,
            child.turn_id,
            child.conversation_id,
            crate::runtime::control::PEER_MESSAGE_TRUST_GUIDANCE,
        );
        let receipt = OwnedChildCompletion {
            incarnation: shell.native_message_incarnation.clone(),
            anchor: self.capture_request_parent_anchor(&parent),
            parent,
            label: label.clone(),
            content,
            sequence: None,
            pinned: false,
            wake_admitted: false,
        };
        self.agent
            .owned_child_completions
            .entry(child.turn_id.clone())
            .or_insert(receipt);
        Some(label)
    }

    /// Commit and pin the exact native occurrence before considering any wake.
    /// A pin retry must not append a second copy of the result.
    pub(super) fn commit_owned_child_completions(&mut self, turn: &AgentTurnRecord) -> Result<()> {
        let receipts = self
            .agent
            .owned_child_completions
            .iter()
            .filter(|(_, receipt)| receipt.parent.turn_id == turn.turn_id)
            .map(|(id, receipt)| (id.clone(), receipt.clone()))
            .collect::<Vec<_>>();
        for (id, receipt) in receipts {
            if !self.owned_child_completion_parent_current(turn, &receipt) {
                self.remove_owned_child_completion(&id);
                continue;
            }
            if !self.request_parent_anchor_is_current(turn, &receipt.anchor) {
                continue;
            }
            if receipt.pinned {
                continue;
            }
            let sequence = match receipt.sequence {
                Some(sequence) => sequence,
                None => {
                    let Some(context) = self.agent_turn_contexts_mut().get_mut(&turn.turn_id)
                    else {
                        continue;
                    };
                    let sequence = context
                        .append_peer_message_event(receipt.label.clone(), receipt.content)?;
                    if let Some(stored) = self.agent.owned_child_completions.get_mut(&id) {
                        stored.sequence = Some(sequence);
                    }
                    sequence
                }
            };
            let Some(context) = self.agent_turn_contexts_mut().get_mut(&turn.turn_id) else {
                continue;
            };
            context.retain_pending_peer_message(sequence)?;
            if let Some(stored) = self.agent.owned_child_completions.get_mut(&id) {
                stored.pinned = true;
            }
            self.bind_request_terminal_output_reference(
                turn,
                &id,
                &format!(
                    "Exact captured child task {id} completed. Its output is recorded at {}.",
                    receipt.label
                ),
                Some(sequence),
            );
        }
        Ok(())
    }

    fn owned_child_completion_parent_current(
        &self,
        turn: &AgentTurnRecord,
        receipt: &OwnedChildCompletion,
    ) -> bool {
        turn.agent_id == receipt.parent.agent_id
            && turn.pane_id == receipt.parent.pane_id
            && turn.conversation_id == receipt.parent.conversation_id
            && turn.started_at_unix_seconds == receipt.parent.started_at_unix_seconds
            && matches!(
                turn.state,
                AgentTurnState::Queued | AgentTurnState::Running | AgentTurnState::Blocked
            )
            && !self.pane_is_closing(&turn.pane_id)
            && self
                .agent_shell_store()
                .get(&turn.pane_id)
                .is_some_and(|shell| {
                    shell.session_id == turn.conversation_id
                        && shell.native_message_incarnation == receipt.incarnation
                })
    }

    pub(super) fn owned_child_completion_context_pending(&self, turn: &AgentTurnRecord) -> bool {
        // A transient process lookup can delay committing this receipt, but
        // cannot transfer output custody to the selected-request fallback.
        self.agent.owned_child_completions.values().any(|receipt| {
            receipt.parent.turn_id == turn.turn_id
                && !receipt.pinned
                && self.owned_child_completion_parent_current(turn, receipt)
        })
    }

    pub(super) fn owned_child_completion_can_wake(&self, turn: &AgentTurnRecord) -> bool {
        self.agent
            .joined_peer_wait_completions
            .contains(&turn.turn_id)
            || self.agent.owned_child_completions.values().any(|receipt| {
                receipt.parent.turn_id == turn.turn_id
                    && receipt.pinned
                    && !receipt.wake_admitted
                    && self.owned_child_completion_parent_current(turn, receipt)
                    && self.request_parent_anchor_is_current(turn, &receipt.anchor)
            })
    }

    /// A coalesced plain-wait wake spends only the wake, not the protected source.
    pub(super) fn mark_owned_child_completion_wake(&mut self, turn_id: &str) {
        self.agent.joined_peer_wait_completions.remove(turn_id);
        for receipt in self.agent.owned_child_completions.values_mut() {
            if receipt.parent.turn_id == turn_id && receipt.pinned {
                receipt.wake_admitted = true;
            }
        }
    }

    pub(super) fn retire_owned_child_completions(&mut self, turn_id: &str) {
        let ids = self
            .agent
            .owned_child_completions
            .iter()
            .filter(|(_, receipt)| receipt.parent.turn_id == turn_id)
            .map(|(id, _)| id.clone())
            .collect::<Vec<_>>();
        for id in ids {
            self.remove_owned_child_completion(&id);
        }
        self.agent.joined_peer_wait_completions.remove(turn_id);
    }

    fn remove_owned_child_completion(&mut self, id: &str) {
        if let Some(receipt) = self.agent.owned_child_completions.remove(id)
            && let Some(sequence) = receipt.sequence
        {
            self.release_request_pin_if_unheld(&receipt.parent.turn_id, sequence);
        }
    }

    pub(super) fn owned_child_completion_source_is_held(
        &self,
        turn_id: &str,
        sequence: ContextEventSequence,
    ) -> bool {
        self.agent
            .owned_child_completions
            .values()
            .any(|receipt| receipt.parent.turn_id == turn_id && receipt.sequence == Some(sequence))
    }

    /// Only an ordinary request carrying the exact pinned occurrence may
    /// acknowledge this receipt. Model-visible text is never an identity.
    pub(super) fn capture_owned_child_completion_context(
        &self,
        dispatch: &super::super::RuntimeAgentProviderDispatch,
    ) -> Vec<ContextEventSequence> {
        if dispatch
            .interaction_kind
            .is_some_and(|kind| kind != mez_agent::ModelInteractionKind::ActionExecution)
        {
            return Vec::new();
        }
        let chronology = dispatch.context.durable().chronology();
        self.agent
            .owned_child_completions
            .values()
            .filter_map(|receipt| {
                let sequence = receipt.sequence?;
                (receipt.pinned
                    && receipt.parent.turn_id == dispatch.turn.turn_id
                    && self.owned_child_completion_parent_current(&dispatch.turn, receipt)
                    && chronology.iter().any(|event| event.sequence() == sequence))
                .then_some(sequence)
            })
            .collect()
    }

    pub(super) fn consume_owned_child_completion_context(
        &mut self,
        turn: &AgentTurnRecord,
        claimed: &[ContextEventSequence],
    ) {
        if claimed.is_empty() {
            return;
        }
        let ids = self
            .agent
            .owned_child_completions
            .iter()
            .filter(|(_, receipt)| {
                receipt.parent.turn_id == turn.turn_id
                    && receipt
                        .sequence
                        .is_some_and(|sequence| claimed.contains(&sequence))
                    && self.owned_child_completion_parent_current(turn, receipt)
            })
            .map(|(id, _)| id.clone())
            .collect::<Vec<_>>();
        for id in ids {
            self.remove_owned_child_completion(&id);
        }
    }

    pub(super) fn owned_child_completion_parents(&self) -> impl Iterator<Item = &str> {
        self.agent
            .owned_child_completions
            .values()
            .map(|receipt| receipt.parent.turn_id.as_str())
            .chain(
                self.agent
                    .joined_peer_wait_completions
                    .iter()
                    .map(String::as_str),
            )
    }

    /// Reuses peer delivery polling only while there is something to retry.
    pub(super) fn has_pending_owned_child_completion(&self) -> bool {
        self.agent
            .owned_child_completions
            .values()
            .any(|receipt| !receipt.pinned)
            || self.owned_child_completion_parents().any(|turn_id| {
                !self.agent_turn_is_human_paused(turn_id)
                    && self.has_running_plain_peer_wait(turn_id)
            })
    }
}
