//! Original peer retention intervals at the qualified transcript boundary.
//!
//! These descriptors are not message acknowledgments, live task capabilities,
//! or scheduler receipts. Product storage must qualify their original source
//! and physical precedence before invoking restoration.

use super::*;
use serde::{Deserialize, Serialize};

/// Descriptive aggregate protection for one immutable peer occurrence.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReplayPeerState {
    occurrence: ContextBlockOccurrenceId,
    sequence: u64,
    interval: ExecutionInterval,
    pending: bool,
}

impl ReplayPeerState {
    /// Immutable canonical peer occurrence, independent of display and transport IDs.
    pub fn occurrence(&self) -> ContextBlockOccurrenceId {
        self.occurrence
    }
    /// Original canonical sequence, never an ordinary archive row position.
    pub fn sequence(&self) -> u64 {
        self.sequence
    }
    /// Whether the original aggregate owner still held this protection interval.
    pub fn is_pending(&self) -> bool {
        self.pending
    }
    /// Checks metadata only, never original producer or persistence custody.
    pub fn validate(&self) -> AgentContextResult<()> {
        self.interval.validate()?;
        ContextEventSequence::new(self.sequence)?;
        if !self.interval.known() {
            return Err(invalid());
        }
        Ok(())
    }
}

impl ReplayEpochContext {
    /// Exports original pending intervals and controller-witnessed releases.
    /// A cold checkpoint cannot re-export an absent pin as fresh producer proof.
    pub fn peer_states(&self) -> AgentContextResult<Vec<ReplayPeerState>> {
        self.validate_membership()?;
        let mut states = Vec::new();
        for event in self.context.chronology() {
            if event.block().source != ContextSourceKind::PeerMessage {
                continue;
            }
            let occurrence = event.record().occurrence_id();
            let Some(interval) = self
                .context
                .peer_intervals
                .get(&occurrence)
                .filter(|i| i.known())
            else {
                continue;
            };
            let pending = self.context.peer_message_is_pending(event.sequence());
            if !pending && !self.source_lifecycle.handed_off_peers.contains(&occurrence) {
                continue;
            }
            states.push(ReplayPeerState {
                occurrence,
                sequence: event.sequence().get(),
                interval: interval.clone(),
                pending,
            });
        }
        Ok(states)
    }

    /// Restores only independently qualified original lifecycle. An obsolete
    /// release cannot clear a newer interval; conflicting equal epochs refuse.
    /// This creates source-extension evidence, not any live receive/ACK owner.
    pub fn restore_peer_state(&mut self, state: &ReplayPeerState) -> AgentContextResult<bool> {
        state.validate()?;
        let event = self
            .context
            .chronology()
            .iter()
            .find(|event| event.record().occurrence_id() == state.occurrence)
            .ok_or_else(invalid)?;
        if event.sequence().get() != state.sequence
            || event.block().source != ContextSourceKind::PeerMessage
        {
            return Err(invalid());
        }
        let sequence = event.sequence();
        let previous = self
            .context
            .peer_intervals
            .get(&state.occurrence)
            .ok_or_else(invalid)?;
        if previous.known() && state.interval.generation() < previous.generation() {
            return Ok(false);
        }
        if previous.known() && !state.interval.extends(previous) {
            return Err(invalid());
        }
        if previous == &state.interval && !self.context.peer_message_is_pending(sequence) {
            return Ok(false);
        }
        let mut candidate = self.clone();
        candidate
            .context
            .peer_intervals
            .insert(state.occurrence, state.interval.clone());
        if state.pending {
            candidate.context.pending_peer_messages.insert(sequence);
            candidate
                .source_lifecycle
                .handed_off_peers
                .remove(&state.occurrence);
            candidate.refresh_accounting_sequences([sequence])?;
        } else {
            candidate.release_peer(sequence)?;
        }
        candidate.validate_membership()?;
        *self = candidate;
        Ok(true)
    }
}

fn invalid() -> AgentContextError {
    AgentContextError::new("peer lifecycle source is not qualified")
}
