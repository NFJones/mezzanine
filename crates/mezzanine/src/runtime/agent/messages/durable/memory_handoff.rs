//! Memory-only receive retirement follows actual cursor/scheduler handoff.
//!
//! Original bounded receipts retain the exact occurrence, not a second history
//! or a restored display claim. Backpressure leaves them owned for the next
//! delivery sweep; unrelated input and native storage remain independent.

use super::*;

impl RuntimeSessionService {
    /// Captures the actual occurrence immediately after its memory commit.
    pub(in crate::runtime::agent) fn capture_memory_peer_handoff(
        &self,
        turn: &AgentTurnRecord,
        sequence: u64,
        envelope: &Envelope,
    ) -> Result<Option<MemoryPeerHandoff>> {
        let Some(context) = self.agent_turn_contexts().get(&turn.turn_id) else {
            return Ok(None);
        };
        if !context.has_replay_owner() {
            return Ok(None);
        }
        let label =
            crate::runtime::control::runtime_peer_message_block_label(sequence, &envelope.id);
        let event = self
            .agent_turn_contexts()
            .get(&turn.turn_id)
            .and_then(|context| {
                context.chronology().iter().rev().find(|event| {
                    event.block().source == mez_agent::ContextSourceKind::PeerMessage
                        && event.block().label == label
                })
            })
            .ok_or_else(|| MezError::invalid_state("original memory peer occurrence missing"))?;
        let projection = NativeInputProjection::new(
            TranscriptEntry {
                conversation_id: turn.conversation_id.clone(),
                sequence: 1,
                created_at_unix_seconds: turn.started_at_unix_seconds,
                role: TranscriptRole::System,
                turn_id: turn.turn_id.clone(),
                agent_id: turn.agent_id.clone(),
                pane_id: turn.pane_id.clone(),
                content: event.block().content.clone(),
            },
            event.sequence().get(),
            label,
            event.record(),
        )?;
        Ok(Some(MemoryPeerHandoff {
            turn: turn.clone(),
            projection,
        }))
    }

    /// No cursor, display snapshot or stale turn alone can authorize retirement.
    pub(in crate::runtime::agent) fn retire_memory_peer_handoffs(&mut self) -> Result<()> {
        let ready = self
            .agent
            .received_peer_message_presentations
            .iter()
            .filter(|(_, receipt)| self.received_peer_message_presentation_is_acknowledged(receipt))
            .filter_map(|(id, receipt)| {
                receipt
                    .memory_handoff
                    .clone()
                    .map(|work| (id.clone(), work))
            })
            .collect::<Vec<_>>();
        for (id, work) in ready {
            let current = self
                .agent_shell_store()
                .get(&work.turn.pane_id)
                .is_some_and(|shell| shell.session_id == work.turn.conversation_id)
                && self
                    .agent_turn_ledger()
                    .turn(&work.turn.turn_id)
                    .is_some_and(|turn| {
                        turn.conversation_id == work.turn.conversation_id
                            && turn.started_at_unix_seconds == work.turn.started_at_unix_seconds
                            && !matches!(
                                turn.state,
                                AgentTurnState::Completed
                                    | AgentTurnState::Failed
                                    | AgentTurnState::Interrupted
                            )
                    });
            if current {
                if self
                    .agent
                    .agent_turn_peer_wait_wake_pending
                    .contains(&work.turn.turn_id)
                    || self
                        .agent_turn_ledger()
                        .turn(&work.turn.turn_id)
                        .is_some_and(|turn| {
                            turn.state == AgentTurnState::Queued
                                && !self.agent_work_is_scheduled(&turn.turn_id)
                        })
                {
                    continue;
                }
                self.retire_received_peer_protection(&work.turn, &work.projection)?;
            }
            if let Some(receipt) = self.agent.received_peer_message_presentations.get_mut(&id) {
                receipt.memory_handoff = None;
            }
            self.finish_settled_peer_handoff(&id)?;
        }
        Ok(())
    }
}
