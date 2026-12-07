//! Exact archive evidence for the legacy stop marker that occupied an authored
//! follow-up's reservation. This is descriptive evidence, never a replay event.

use super::{Payload, ReplaySourceOrigin, encode, invalid};
use crate::Result;
use crate::encoding::{decode_transcript_entry, encode_transcript_entry};
use mez_agent::transcript::{TranscriptContextEvent, TranscriptContextRecord};
use mez_agent::{ContextBlockOccurrenceId, TranscriptEntry, TranscriptRole};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

/// Limits the metadata carried forward in each immutable publication.
const LIMIT: usize = 256 * 1024;

/// Keeps the note's exact original wire image and a digest of the first
/// reserved follow-up row. A copied checkpoint may expose this note, but it
/// cannot use the parent row as an arrival in the child conversation.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct LegacyInterruption {
    #[serde(with = "marker_image")]
    marker: TranscriptEntry,
    followup: Payload,
    reservation: u64,
    followup_id: ContextBlockOccurrenceId,
}

mod marker_image {
    use super::*;

    pub(super) fn serialize<S: serde::Serializer>(
        row: &TranscriptEntry,
        serializer: S,
    ) -> std::result::Result<S::Ok, S::Error> {
        let image = encode_transcript_entry(row).map_err(serde::ser::Error::custom)?;
        serializer.serialize_str(&image)
    }

    pub(super) fn deserialize<'de, D: serde::Deserializer<'de>>(
        deserializer: D,
    ) -> std::result::Result<TranscriptEntry, D::Error> {
        let image = String::deserialize(deserializer)?;
        let row = decode_transcript_entry(image.trim_end_matches(['\r', '\n']))
            .map_err(serde::de::Error::custom)?;
        if encode_transcript_entry(&row).map_err(serde::de::Error::custom)? != image {
            return Err(serde::de::Error::custom(
                "noncanonical legacy interruption receipt row",
            ));
        }
        Ok(row)
    }
}

impl LegacyInterruption {
    /// Captures only a pair already qualified against the actual rewind.
    pub(super) fn capture(
        marker: &TranscriptEntry,
        followup: &TranscriptEntry,
        rewind: mez_agent::ImportedArrivalRewind,
    ) -> Result<Self> {
        let evidence = Self {
            marker: marker.clone(),
            followup: Payload::new(encode_transcript_entry(followup)?.as_bytes()),
            reservation: rewind.reserved.get(),
            followup_id: rewind.arrival,
        };
        if rewind.previous != Some(evidence.validate()?)
            || rewind.previous_sequence != Some(rewind.reserved)
            || rewind.next <= rewind.reserved.get()
        {
            return Err(invalid(
                "legacy interruption does not match the rejected reservation",
            ));
        }
        evidence.verify_followup(followup)?;
        Ok(evidence)
    }

    pub(super) fn marker(&self) -> &TranscriptEntry {
        &self.marker
    }

    /// Rebinds the physical image only after the ordinary copy has produced
    /// the same contents and occurrence IDs with its new owner and timestamp.
    pub(super) fn retarget_archive_copy(
        &mut self,
        followup: &TranscriptEntry,
        target: &str,
        rows: &[TranscriptEntry],
    ) -> Result<()> {
        self.verify_followup(followup)?;
        let checked_copy = |original: &TranscriptEntry| -> Result<TranscriptEntry> {
            let candidate = rows
                .binary_search_by_key(&original.sequence, |row| row.sequence)
                .ok()
                .map(|index| &rows[index])
                .ok_or_else(|| invalid("saved copy lost legacy interruption evidence"))?;
            let mut expected = original.clone();
            expected.conversation_id = target.into();
            expected.created_at_unix_seconds = candidate.created_at_unix_seconds;
            if &expected != candidate {
                return Err(invalid("saved copy changed legacy interruption evidence"));
            }
            Ok(expected)
        };
        let marker = checked_copy(&self.marker)?;
        let followup = checked_copy(followup)?;
        self.marker = marker;
        self.followup = Payload::new(encode_transcript_entry(&followup)?.as_bytes());
        self.verify_followup(&followup)
    }

    /// Checks physical custody of the exact original pair. Rows inside an
    /// independently checked cut are not part of the tail. A copied receipt
    /// describes its ancestor and cannot qualify any target archive row.
    pub(super) fn verify_archive_tail(
        &self,
        conversation: &str,
        committed: &[TranscriptEntry],
        sealed_through: u64,
    ) -> Result<()> {
        if self.marker.conversation_id != conversation {
            return Ok(());
        }
        let at = |sequence| {
            committed
                .binary_search_by_key(&sequence, |row| row.sequence)
                .ok()
                .map(|index| &committed[index])
        };
        if self.marker.sequence > sealed_through && at(self.marker.sequence) != Some(&self.marker) {
            return Err(invalid(
                "original legacy interruption row changed or disappeared",
            ));
        }
        let sequence = self
            .marker
            .sequence
            .checked_add(1)
            .ok_or_else(|| invalid("legacy follow-up archive slot overflowed"))?;
        if sequence > sealed_through {
            let row =
                at(sequence).ok_or_else(|| invalid("original legacy follow-up row disappeared"))?;
            self.verify_followup(row)?;
        }
        Ok(())
    }

    fn verify_followup(&self, row: &TranscriptEntry) -> Result<()> {
        if self.marker.sequence.checked_add(1) != Some(row.sequence)
            || self.marker.conversation_id != row.conversation_id
            || self.marker.agent_id != row.agent_id
            || self.marker.pane_id != row.pane_id
            || self.marker.turn_id == row.turn_id
            || row.role != TranscriptRole::System
        {
            return Err(invalid("legacy follow-up changed original placement"));
        }
        self.followup
            .validate(encode_transcript_entry(row)?.as_bytes())?;
        let record = TranscriptContextRecord::from_transcript_content(&row.content)?
            .ok_or_else(|| invalid("legacy follow-up has no authored record"))?;
        let reserved = match record.event() {
            TranscriptContextEvent::UserEvent { event_sequence, .. }
            | TranscriptContextEvent::TaskAdmission { event_sequence, .. }
            | TranscriptContextEvent::McpCatalogSnapshot { event_sequence, .. }
            | TranscriptContextEvent::PromptBoundary {
                event_sequence: Some(event_sequence),
                ..
            } => *event_sequence,
            _ => return Err(invalid("legacy follow-up has no authored reservation")),
        };
        if record.record().occurrence_id() != self.followup_id || reserved != self.reservation {
            return Err(invalid("legacy follow-up changed original reservation"));
        }
        Ok(())
    }

    pub(super) fn marker_id(&self) -> Result<ContextBlockOccurrenceId> {
        let record = TranscriptContextRecord::from_transcript_content(&self.marker.content)?
            .ok_or_else(|| invalid("legacy interruption has no authored record"))?;
        if !matches!(
            record.event(),
            TranscriptContextEvent::InterruptedTurn {
                event_sequence: None,
                ..
            }
        ) {
            return Err(invalid(
                "legacy interruption has an authored reservation or wrong kind",
            ));
        }
        Ok(record.record().occurrence_id())
    }

    fn validate(&self) -> Result<ContextBlockOccurrenceId> {
        self.marker.validate()?;
        ReplaySourceOrigin::new(
            &self.marker.turn_id,
            &self.marker.agent_id,
            &self.marker.pane_id,
        )?;
        self.followup.validate_format()?;
        let id = self.marker_id()?;
        if self.marker.role != TranscriptRole::System
            || id == self.followup_id
            || self.reservation == 0
            || self.marker.sequence.checked_add(1).is_none()
        {
            return Err(invalid("invalid legacy interruption evidence"));
        }
        Ok(id)
    }
}

/// Verifies the complete bounded set before carrying it across publication.
pub(super) fn validate(evidence: &[LegacyInterruption]) -> Result<()> {
    let mut ids = std::collections::BTreeSet::new();
    let mut slots = std::collections::BTreeSet::new();
    if encode(&evidence)?.len() > LIMIT {
        return Err(invalid(
            "legacy interruption evidence exceeds publication limit",
        ));
    }
    for note in evidence {
        if !ids.insert(note.validate()?)
            || !slots.insert((&note.marker.conversation_id, note.marker.sequence))
        {
            return Err(invalid("duplicate legacy interruption evidence"));
        }
    }
    Ok(())
}

/// A local marker can occupy only its original archive slot. All note IDs,
/// including inherited ones without a local row, remain reserved for audit.
#[derive(Default)]
pub(super) struct AuditRows<'a> {
    markers: BTreeMap<u64, &'a TranscriptEntry>,
    occurrences: BTreeSet<ContextBlockOccurrenceId>,
}

impl AuditRows<'_> {
    pub(super) fn is_original(
        &self,
        row: &TranscriptEntry,
        occurrence: ContextBlockOccurrenceId,
    ) -> Result<bool> {
        if let Some(original) = self.markers.get(&row.sequence) {
            if *original != row {
                return Err(invalid("legacy interruption conflicts with replay source"));
            }
            return Ok(true);
        }
        if self.occurrences.contains(&occurrence) {
            return Err(invalid(
                "audit-only legacy interruption repeats canonical source",
            ));
        }
        Ok(false)
    }
}

/// The caller supplies the positive committed view and its independently
/// verified cut. A receipt inherited by a model-only copy has no local row.
pub(super) fn qualify_archive_tail<'a>(
    notes: &'a [LegacyInterruption],
    conversation: &str,
    committed: &[TranscriptEntry],
    sealed_through: u64,
) -> Result<AuditRows<'a>> {
    let mut audit = AuditRows::default();
    for note in notes {
        note.verify_archive_tail(conversation, committed, sealed_through)?;
        audit.occurrences.insert(note.marker_id()?);
        let marker = note.marker();
        if marker.conversation_id == conversation && marker.sequence > sealed_through {
            audit.markers.insert(marker.sequence, marker);
        }
    }
    Ok(audit)
}
