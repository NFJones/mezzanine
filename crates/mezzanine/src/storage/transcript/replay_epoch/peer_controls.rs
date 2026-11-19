//! Original peer producer/sequence qualification, using the same immutable
//! escrow and fingerprint-checked source index as execution lifecycle controls.
//! No model body, transport ACK or scheduler capability is restored here.

use super::*;
use mez_agent::transcript::{TranscriptContextEvent, TranscriptContextRecord};
use mez_agent::{ContextSourceKind, TranscriptEntry, TranscriptRole};

pub(crate) fn qualify(
    snapshot: Option<&ReplayEpochSnapshot>,
    conversation: &str,
    rows: &[TranscriptEntry],
) -> Result<Vec<mez_agent::ReplayPeerState>> {
    if snapshot.is_some_and(|s| s.conversation_id() != conversation) {
        return Err(invalid("peer controls have a foreign replay snapshot"));
    }
    let empty = BTreeMap::new();
    escrow::qualify_peer_controls(
        snapshot
            .and_then(|s| s.escrow.as_deref())
            .unwrap_or_default(),
        conversation,
        rows,
        snapshot.map(|s| &s.execution_sources).unwrap_or(&empty),
    )
}

/// Returns source provenance for an inherited control before ordinary append.
pub(crate) fn origin(
    snapshot: Option<&ReplayEpochSnapshot>,
    rows: &[TranscriptEntry],
    id: ContextBlockOccurrenceId,
) -> Result<Option<(String, String, String)>> {
    for row in rows {
        if row.role == TranscriptRole::System
            && let Some(record) = TranscriptContextRecord::from_transcript_content(&row.content)?
            && record.record().occurrence_id() == id
        {
            let peer = matches!(
                record.event(),
                TranscriptContextEvent::NativePeerMessage { .. }
                    | TranscriptContextEvent::PromptBoundary {
                        source: ContextSourceKind::PeerMessage,
                        ..
                    }
            );
            if !peer {
                return Err(invalid("peer control names non-peer source"));
            }
            return Ok(Some((
                row.turn_id.clone(),
                row.agent_id.clone(),
                row.pane_id.clone(),
            )));
        }
    }
    if let Some(snapshot) = snapshot {
        if let Some(origin) =
            escrow::peer_origin(snapshot.escrow.as_deref().unwrap_or_default(), id)
        {
            return Ok(Some(origin));
        }
        if let Some(source) = snapshot
            .execution_sources
            .get(&id)
            .filter(|s| s.peer_sequence.is_some())
        {
            return Ok(Some((
                source.turn_id.clone(),
                source.agent_id.clone(),
                source.pane_id.clone(),
            )));
        }
    }
    Ok(None)
}
