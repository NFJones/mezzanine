//! Original peer producer/sequence qualification, using the same immutable
//! escrow and fingerprint-checked source index as execution lifecycle controls.
//! No model body, transport ACK or scheduler capability is restored here.

use super::*;
use mez_agent::transcript::{
    TranscriptContextEvent, TranscriptContextRecord, TranscriptPeerStateRecord,
};
use mez_agent::{ContextSourceKind, TranscriptEntry, TranscriptRole};

impl AgentTranscriptStore {
    /// Checks new controls under the caller's append lease. Select only the
    /// referenced source rows, never unrelated historical controls. A replay
    /// root may instead own the source in verified escrow or the covered index.
    pub(crate) fn check_peer_control_append_locked<'a>(
        &self,
        conversation: &str,
        controls: impl Iterator<Item = &'a TranscriptEntry>,
        proposed_sources: impl Iterator<Item = &'a TranscriptEntry>,
    ) -> Result<()> {
        self.check_peer_control_sources_locked(conversation, controls, proposed_sources, None)
    }

    /// Preflights accepted controls without altering replay authority. An
    /// interrupted cut must already be authenticated against its exact receipt
    /// under this same conversation lease.
    pub(crate) fn check_startup_peer_control_sources_locked<'a>(
        &self,
        conversation: &str,
        rows: impl Iterator<Item = &'a TranscriptEntry> + Clone,
        interrupted: bool,
    ) -> Result<()> {
        self.check_peer_control_sources_locked(conversation, rows.clone(), rows, Some(interrupted))
    }

    /// Shares source qualification between live append and startup preflight.
    /// A startup read never upgrades replay authority or reads an unfinished
    /// physical suffix as an original source.
    fn check_peer_control_sources_locked<'a>(
        &self,
        conversation: &str,
        controls: impl Iterator<Item = &'a TranscriptEntry>,
        proposed_sources: impl Iterator<Item = &'a TranscriptEntry>,
        startup_interrupted: Option<bool>,
    ) -> Result<()> {
        let mut requested = BTreeSet::new();
        let mut rows = Vec::new();
        for row in controls.filter(|row| row.role == TranscriptRole::System) {
            if let Some(control) = TranscriptPeerStateRecord::from_transcript_content(&row.content)?
            {
                requested.insert(control.state().occurrence());
                rows.push(row.clone());
            }
        }
        if requested.is_empty() {
            return Ok(());
        }

        let mut sources = BTreeMap::new();
        let mut select = |row: &TranscriptEntry| -> Result<()> {
            if row.role == TranscriptRole::System
                && let Some(record) =
                    TranscriptContextRecord::from_transcript_content(&row.content)?
                && requested.contains(&record.record().occurrence_id())
            {
                if sources.get(&row.sequence).is_some_and(|old| old != row) {
                    return Err(invalid("peer append source rows conflict"));
                }
                sources.insert(row.sequence, row.clone());
            }
            Ok(())
        };
        let mut scan = |file: &mut dyn std::io::Read| {
            let mut checked = Ok(());
            Self::visit_validated_transcript(conversation, file, |row| {
                if checked.is_ok() {
                    checked = select(&row);
                }
            })?;
            checked
        };
        if startup_interrupted == Some(true) {
            scan(&mut self.revalidation_committed_reader(conversation)?)?;
        } else if let Some(originals) = self.sealed_occurrences(conversation, &requested)? {
            for row in originals {
                select(&row)?;
            }
        } else {
            match self.history_reader(conversation) {
                Ok(mut file) => scan(&mut file)?,
                Err(error) if error.kind() == crate::TranscriptStoreErrorKind::NotFound => {}
                Err(error) => return Err(error),
            }
        }
        for row in proposed_sources {
            select(row)?;
        }
        let found = sources.values().try_fold(BTreeSet::new(), |mut ids, row| {
            if let Some(record) = TranscriptContextRecord::from_transcript_content(&row.content)? {
                ids.insert(record.record().occurrence_id());
            }
            Ok::<_, TranscriptStoreError>(ids)
        })?;
        let mut snapshot = if requested.is_subset(&found) {
            None
        } else if let Some(interrupted) = startup_interrupted {
            self.inspect_replay_epoch_during_recovery_locked(conversation, interrupted)?
                .map(|(snapshot, _)| snapshot)
        } else {
            self.replay_epoch_snapshot_locked(conversation)?
        };
        if let Some(snapshot) = &mut snapshot {
            snapshot.execution_sources = self.indexed_execution_sources_locked(
                conversation,
                &rows,
                snapshot.covered_archive_frontier(),
            )?;
        }
        rows.extend(sources.into_values());
        qualify(snapshot.as_ref(), conversation, &rows)?;
        Ok(())
    }
}

pub fn qualify(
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
pub fn origin(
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
