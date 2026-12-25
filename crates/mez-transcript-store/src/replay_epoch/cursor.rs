//! Immutable indexed archive cuts for one authoritative replay publication.
//!
//! Preparation validates new rows against original source and hashes the frozen
//! prefix before exposing a proposal. Publication rechecks that exact prefix and
//! syncs it under the held lease. Ordinary reads verify a bounded boundary anchor
//! and required index references, then decode only the later tail. They do not
//! claim to audit arbitrary damage in older covered archive bytes; current model
//! payloads remain independently required. No cut acknowledges a pending batch.

use super::{
    AgentTranscriptStore, Payload, ReplayEpochContext, ReplayEpochIdentity, ReplayEpochSnapshot,
    escrow, invalid, payload,
};
use crate::Result;
use crate::{
    TranscriptRowOrigins, encoding::decode_archive_transcript_entry, row_origins::IndexedRowImage,
    store::ConversationTranscriptView,
};
use mez_agent::{
    ContextBlockOccurrenceId, TranscriptEntry, TranscriptRole, transcript::TranscriptContextRecord,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, File},
    io::{BufRead, BufReader, Cursor, Read, Seek, SeekFrom},
    os::unix::fs::OpenOptionsExt,
    sync::{Arc, Mutex},
};

const ANCHOR_BYTES: u64 = 4096;

#[cfg(test)]
thread_local! {
    pub(super) static TAIL_ROW_DECODES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Physical and logical domains are bound by actual contiguous indexed rows,
/// never pane counts. The boundary anchor is portable across exact saved copies.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ArchiveCut {
    through_sequence: u64,
    byte_offset: u64,
    prefix_sha256: String,
    anchor_sha256: String,
    last_row: Option<IndexedRowImage>,
}

impl ArchiveCut {
    /// Rebinds the original logical frontier to an owned content replacement.
    /// Rows are already checked under the mutation lease; this computes only
    /// the physical image that the staged encoder will write. Later rows stay
    /// outside the cut. Original index ownership is supplied independently.
    pub(super) fn for_revised_rows(
        cid: &str,
        rows: &[TranscriptEntry],
        through_sequence: u64,
        last_row: Option<IndexedRowImage>,
    ) -> Result<Self> {
        if through_sequence == 0 {
            return Ok(Self::empty());
        }
        let mut prefix = Sha256::new();
        let mut boundary = Vec::new();
        let mut byte_offset = 0u64;
        let mut count = 0u64;
        for row in rows
            .iter()
            .take_while(|row| row.sequence <= through_sequence)
        {
            count += 1;
            if row.conversation_id != cid || row.sequence != count {
                return Err(invalid("revised cut has foreign or unordered rows"));
            }
            let mut bytes = crate::encoding::encode_transcript_entry(row)?.into_bytes();
            bytes.push(b'\n');
            byte_offset = byte_offset
                .checked_add(bytes.len() as u64)
                .ok_or_else(|| invalid("revised cut offset exhausted"))?;
            prefix.update(&bytes);
            if bytes.len() >= ANCHOR_BYTES as usize {
                boundary = bytes[bytes.len() - ANCHOR_BYTES as usize..].to_vec();
            } else {
                boundary.extend_from_slice(&bytes);
                let excess = boundary.len().saturating_sub(ANCHOR_BYTES as usize);
                boundary.drain(..excess);
            }
        }
        if count != through_sequence {
            return Err(invalid("revised archive lost its original cut"));
        }
        let cut = Self {
            through_sequence,
            byte_offset,
            prefix_sha256: prefix
                .finalize()
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect(),
            anchor_sha256: payload::digest(&boundary),
            last_row,
        };
        cut.validate()?;
        Ok(cut)
    }

    /// Physical frontier captured with this epoch, independent of raw members.
    pub(super) fn through_sequence(&self) -> u64 {
        self.through_sequence
    }

    /// Rebinds the same logical cut to a newly copied archive's physical bytes.
    /// The held fork leases and existing row-image installer own both archives.
    /// Later copied rows remain arrivals; they cannot be hidden by this cut.
    pub(super) fn for_copied_archive(
        store: &AgentTranscriptStore,
        cid: &str,
        through_sequence: u64,
    ) -> Result<Self> {
        if through_sequence == 0 {
            return Ok(Self::empty());
        }
        let mut file =
            open_archive(store, cid, false)?.ok_or_else(|| invalid("copied archive is missing"))?;
        let mut offset = 0u64;
        let mut last = None;
        {
            let mut reader = BufReader::new(&mut file);
            let mut line = String::new();
            for sequence in 1..=through_sequence {
                line.clear();
                let bytes = reader.read_line(&mut line)?;
                if bytes == 0 || !line.ends_with('\n') {
                    return Err(invalid("copied archive does not cover its original cut"));
                }
                let row = decode_archive_transcript_entry(line.trim_end_matches(['\r', '\n']))?;
                if row.conversation_id != cid || row.sequence != sequence {
                    return Err(invalid("copied archive cut has foreign or unordered rows"));
                }
                offset = offset
                    .checked_add(bytes as u64)
                    .ok_or_else(|| invalid("copied archive offset exhausted"))?;
                last = Some(row);
            }
        }
        let row = last.ok_or_else(|| invalid("copied archive cut has no final row"))?;
        let indexed = store
            .indexed_row_reference_locked(cid, through_sequence)?
            .ok_or_else(|| invalid("copied archive cut has no original row image"))?;
        if indexed.digest != store.transcript_entry_revision(&row)? {
            return Err(invalid(
                "copied archive cut does not match its indexed image",
            ));
        }
        let cut = Self {
            through_sequence,
            byte_offset: offset,
            prefix_sha256: prefix_digest(&mut file, &Self::empty(), offset)?,
            anchor_sha256: anchor(&mut file, offset)?,
            last_row: Some(indexed),
        };
        cut.validate()?;
        Ok(cut)
    }

    pub(super) fn empty() -> Self {
        Self {
            through_sequence: 0,
            byte_offset: 0,
            prefix_sha256: payload::digest(&[]),
            anchor_sha256: payload::digest(&[]),
            last_row: None,
        }
    }

    pub(super) fn validate(&self) -> Result<()> {
        if let Some(row) = &self.last_row {
            Payload {
                sha256: row.digest.clone(),
                bytes: 0,
            }
            .validate_format()?;
        }
        for digest in [&self.prefix_sha256, &self.anchor_sha256] {
            Payload {
                sha256: digest.clone(),
                bytes: 0,
            }
            .validate_format()?;
        }
        if self.through_sequence == 0 {
            if self != &Self::empty() {
                return Err(invalid("invalid empty archive cut"));
            }
        } else if self.byte_offset == 0
            || self
                .last_row
                .as_ref()
                .is_none_or(|row| row.sequence != self.through_sequence)
        {
            return Err(invalid("archive cut has no exact final row"));
        }
        Ok(())
    }

    /// Explicit saved copies validate the complete original prefix before
    /// rebinding physical bytes; ordinary history keeps its bounded checks.
    pub(super) fn verify_complete_source(
        &self,
        store: &AgentTranscriptStore,
        cid: &str,
    ) -> Result<()> {
        self.verify(store, cid, true, false)
    }

    fn verify(
        &self,
        store: &AgentTranscriptStore,
        cid: &str,
        full: bool,
        allow_absent: bool,
    ) -> Result<()> {
        self.validate()?;
        if !full
            && let Some(bytes) = store.visit_sealed_window(
                cid,
                self.through_sequence,
                self.byte_offset,
                ANCHOR_BYTES,
                None,
            )?
        {
            if payload::digest(&bytes) != self.anchor_sha256 {
                return Err(invalid("archive cut boundary changed"));
            }
            return self.verify_last_image(store, cid);
        }
        let Some(mut file) = open_archive(store, cid, allow_absent && self.through_sequence == 0)?
        else {
            return Ok(());
        };
        if file.metadata()?.len() < self.byte_offset {
            return Err(invalid("archive is shorter than its committed cut"));
        }
        if anchor(&mut file, self.byte_offset)? != self.anchor_sha256 {
            return Err(invalid("archive cut boundary changed"));
        }
        self.verify_last_image(store, cid)?;
        if full && prefix_digest(&mut file, &Self::empty(), self.byte_offset)? != self.prefix_sha256
        {
            return Err(invalid("frozen archive prefix changed before publication"));
        }
        Ok(())
    }

    fn verify_last_image(&self, store: &AgentTranscriptStore, cid: &str) -> Result<()> {
        if let Some(expected) = &self.last_row
            && store
                .indexed_row_reference_locked(cid, expected.sequence)?
                .as_ref()
                != Some(expected)
        {
            return Err(invalid("required archive cut image changed or disappeared"));
        }
        Ok(())
    }

    /// Model reads need only current payloads and still-unsettled backing. An
    /// archived original additionally requires its real indexed placement inside
    /// this cut before its old immutable payload can cease being active backing.
    pub(super) fn verify_archived(
        &self,
        store: &AgentTranscriptStore,
        cid: &str,
        items: &[escrow::EscrowOccurrence],
    ) -> Result<()> {
        self.verify(store, cid, false, false)?;
        self.verify_archived_placements(store, cid, items)
    }

    /// Checks the exact typed boundary with an authenticated writer still
    /// present. Only committed bytes and indexed placements supply authority.
    pub(super) fn verify_archived_during_recovery(
        &self,
        store: &AgentTranscriptStore,
        cid: &str,
        items: &[escrow::EscrowOccurrence],
    ) -> Result<()> {
        self.validate()?;
        let mut file =
            store.revalidation_archive_boundary(cid, self.through_sequence, self.byte_offset)?;
        if anchor(&mut file, self.byte_offset)? != self.anchor_sha256
            || prefix_digest(&mut file, &Self::empty(), self.byte_offset)? != self.prefix_sha256
        {
            return Err(invalid("archive cut prefix changed"));
        }
        self.verify_last_image(store, cid)?;
        self.verify_archived_placements(store, cid, items)
    }

    /// An archived occurrence must still have its original indexed placement.
    fn verify_archived_placements(
        &self,
        store: &AgentTranscriptStore,
        cid: &str,
        items: &[escrow::EscrowOccurrence],
    ) -> Result<()> {
        for item in items.iter().filter(|item| item.is_archived()) {
            let reference = store
                .indexed_occurrence_reference_locked(
                    cid,
                    item.occurrence_id(),
                    self.through_sequence,
                )?
                .ok_or_else(|| invalid("archived original has no required index reference"))?;
            if reference.sequence > self.through_sequence {
                return Err(invalid("archived original is beyond the committed cut"));
            }
        }
        Ok(())
    }

    /// Durable and actor-captured pending rows share this original-placement
    /// guard. Index loss cannot make an already archived occurrence new again.
    fn reject_reentry(
        &self,
        store: &AgentTranscriptStore,
        cid: &str,
        row: &TranscriptEntry,
    ) -> Result<()> {
        if self.through_sequence > 0
            && let Some(origin) = crate::row_origins::authored_origin(row)?
            && store
                .indexed_occurrence_reference_locked(cid, origin, self.through_sequence)?
                .is_some_and(|old| old.sequence <= self.through_sequence)
        {
            return Err(invalid(
                "an archived occurrence reappeared after its committed cut",
            ));
        }
        Ok(())
    }
}

/// Frozen preparation input retained beside the actual proposal through retry.
#[derive(Clone)]
pub(super) struct ArchiveCapture {
    pub(super) previous: Option<ArchiveCut>,
    pub(super) cut: ArchiveCut,
    pub(super) rows: Vec<TranscriptEntry>,
    pub(super) archived: BTreeSet<ContextBlockOccurrenceId>,
    pub(super) legacy_interruptions: Vec<super::legacy_interruption::LegacyInterruption>,
}

impl ArchiveCapture {
    /// Qualifies captured raw images against the window already read under
    /// the current mutation lease, at preparation and publication. Semantic
    /// equality cannot excuse a changed physical slot, timestamp or wire image.
    /// Uncommitted captured rows remain escrow source when neither their slot
    /// nor occurrence is present; this check does not acknowledge their append.
    pub(super) fn validate_raw_capture(
        rows: &[TranscriptEntry],
        captured: &[TranscriptEntry],
        required_committed: &BTreeSet<u64>,
        sealed_through: u64,
    ) -> Result<()> {
        if captured.is_empty() {
            return Ok(());
        }
        let mut by_occurrence = BTreeMap::new();
        for row in rows {
            if row.role == TranscriptRole::System
                && let Some(record) =
                    TranscriptContextRecord::from_transcript_content(&row.content)?
            {
                by_occurrence.insert(record.record().occurrence_id(), row);
            }
        }
        for row in captured {
            let record = TranscriptContextRecord::from_transcript_content(&row.content)?
                .ok_or_else(|| invalid("captured raw source lost its original occurrence"))?;
            let placed = rows
                .binary_search_by_key(&row.sequence, |actual| actual.sequence)
                .ok()
                .map(|index| &rows[index]);
            // Publication has already verified any sealed prefix byte for
            // byte. Outside it, absence is valid only for pending captures.
            if row.sequence > sealed_through
                && required_committed.contains(&row.sequence)
                && placed.is_none()
            {
                return Err(invalid("captured committed interruption row is missing"));
            }
            if placed.is_some_and(|actual| actual != row)
                || by_occurrence
                    .get(&record.record().occurrence_id())
                    .is_some_and(|actual| *actual != row)
            {
                return Err(invalid(
                    "captured raw source changed its original row image",
                ));
            }
        }
        Ok(())
    }

    pub(super) fn prepare(
        store: &AgentTranscriptStore,
        cid: &str,
        original: (
            Option<&ArchiveCut>,
            Vec<super::legacy_interruption::LegacyInterruption>,
        ),
        backing: impl FnOnce(
            &[TranscriptEntry],
            &TranscriptRowOrigins,
        ) -> Result<(Vec<escrow::EscrowOccurrence>, Vec<TranscriptEntry>)>,
        source: &ReplayEpochContext,
        covered: &[ContextBlockOccurrenceId],
        allow_absent: bool,
    ) -> Result<(Self, Vec<TranscriptEntry>)> {
        store.ensure_row_digest_lookup_index_locked(cid)?;
        let (previous, legacy_interruptions) = original;
        let base = previous.cloned().unwrap_or_else(ArchiveCut::empty);
        let window = read_window(store, cid, &base, allow_absent, None)?;
        let audit_rows = super::legacy_interruption::qualify_archive_tail(
            &legacy_interruptions,
            cid,
            &window.rows,
            base.through_sequence,
        )?;
        let indexed = store.available_indexed_row_origins_locked(cid, &window.rows)?;
        let (items, captured) = backing(&window.rows, &indexed)?;
        let current = source
            .context()
            .chronology()
            .iter()
            .map(|event| {
                (
                    payload::digest(event.block().content.as_bytes()),
                    event.block().content.as_str(),
                )
            })
            .collect::<BTreeMap<_, _>>();
        let execution_sources =
            store.indexed_execution_sources_locked(cid, &window.rows, base.through_sequence)?;
        let qualified = escrow::qualify_rows(
            &items,
            cid,
            &window.rows,
            &execution_sources,
            escrow::RowAdmission::Publication {
                source,
                covered,
                captured: &captured,
            },
            &audit_rows,
            |reference| {
                if let Some(content) = current.get(&reference.sha256) {
                    reference.validate(content.as_bytes())?;
                    Ok((*content).to_owned())
                } else {
                    payload::read(&store.root.join(cid), reference)
                }
            },
        )?;
        let unadopted = qualified
            .arrivals
            .iter()
            .map(|row| row.sequence)
            .collect::<BTreeSet<_>>();
        let prefix = window
            .rows
            .iter()
            .take_while(|row| {
                indexed.contains_key(&row.sequence) && !unadopted.contains(&row.sequence)
            })
            .count();
        let mut cut = base.clone();
        if prefix > 0 {
            let row = &window.rows[prefix - 1];
            cut.through_sequence = row.sequence;
            cut.byte_offset = window.ends[prefix - 1];
            cut.last_row = Some(IndexedRowImage {
                sequence: row.sequence,
                origin: indexed[&row.sequence],
                digest: store.transcript_entry_revision(row)?,
            });
        }
        if let Some(mut file) = open_archive(store, cid, allow_absent)? {
            // One streaming pass also checks the old prefix before extending it;
            // newly observed bytes cannot certify an altered previous cut.
            cut.prefix_sha256 = prefix_digest(&mut file, &base, cut.byte_offset)?;
            cut.anchor_sha256 = anchor(&mut file, cut.byte_offset)?;
        }
        let archived = window
            .rows
            .iter()
            .take(prefix)
            .filter(|row| qualified.copies.contains(&row.sequence))
            .map(|row| indexed[&row.sequence])
            .collect();
        // Repaired costs require the exact physical image to be sealed by this
        // cut. A pending or post-cut original must remain readable after a
        // later ordinary append, when the transient capture is unavailable.
        escrow::require_strict_uncut_records(&items, &captured, cut.through_sequence)?;
        Ok((
            Self {
                previous: previous.cloned(),
                cut,
                rows: window.rows,
                archived,
                legacy_interruptions,
            },
            captured,
        ))
    }

    /// Revalidates the frozen cut/index/source before any publication writes.
    /// Later rows are checked separately; they do not mutate this proposal.
    pub(super) fn verify(
        &self,
        store: &AgentTranscriptStore,
        cid: &str,
        items: &[escrow::EscrowOccurrence],
        admission: escrow::RowAdmission<'_>,
        resolve: impl FnMut(&Payload) -> Result<String>,
        allow_absent: bool,
    ) -> Result<()> {
        self.cut.verify(store, cid, true, allow_absent)?;
        if self.previous.as_ref().is_some_and(|old| {
            old.byte_offset > self.cut.byte_offset
                || old.through_sequence > self.cut.through_sequence
        }) {
            return Err(invalid("archive cut rewound its original source"));
        }
        let execution_sources =
            store.indexed_execution_sources_locked(cid, &self.rows, self.cut.through_sequence)?;
        let audit_rows = super::legacy_interruption::qualify_archive_tail(
            &self.legacy_interruptions,
            cid,
            &self.rows,
            self.previous
                .as_ref()
                .map_or(0, ArchiveCut::through_sequence),
        )?;
        let qualified = escrow::qualify_rows(
            items,
            cid,
            &self.rows,
            &execution_sources,
            admission,
            &audit_rows,
            resolve,
        )?;
        let prefix = self
            .rows
            .iter()
            .take_while(|row| row.sequence <= self.cut.through_sequence)
            .cloned()
            .collect::<Vec<_>>();
        let indexed = store
            .indexed_row_origins_locked(cid, &prefix)?
            .ok_or_else(|| invalid("required frozen prefix images disappeared"))?;
        let archived = prefix
            .iter()
            .filter(|row| qualified.copies.contains(&row.sequence))
            .map(|row| indexed[&row.sequence])
            .collect::<BTreeSet<_>>();
        if archived != self.archived {
            return Err(invalid("archive cut changed original source settlement"));
        }
        Ok(())
    }
}

#[derive(Clone)]
struct Window {
    rows: Vec<TranscriptEntry>,
    ends: Vec<u64>,
}

const MAX_CACHED_TAIL_BYTES: usize = 256 * 1024;
const MAX_CACHED_TAIL_ROWS: usize = 1024;

/// One bounded decoded tail per store handle. It is not a receipt or an
/// observation of the current archive; reuse requires reading the bytes anew.
#[derive(Clone, Default)]
pub(crate) struct ReplayTailCache(Arc<Mutex<Option<Arc<CachedTail>>>>);

impl std::fmt::Debug for ReplayTailCache {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("ReplayTailCache")
    }
}

struct CachedTail {
    conversation: String,
    identity: ReplayEpochIdentity,
    cut: ArchiveCut,
    bytes: Vec<u8>,
    window: Window,
}

fn read_window(
    store: &AgentTranscriptStore,
    cid: &str,
    cut: &ArchiveCut,
    allow_absent: bool,
    identity: Option<&ReplayEpochIdentity>,
) -> Result<Window> {
    cut.validate()?;
    let mut window = Window {
        rows: Vec::new(),
        ends: Vec::new(),
    };
    let prior = identity.and_then(|identity| {
        store
            .replay_tail_cache
            .0
            .lock()
            .ok()?
            .as_ref()
            .filter(|cached| {
                cached.conversation == cid && &cached.identity == identity && &cached.cut == cut
            })
            .cloned()
    });
    let mut retained = Vec::new();
    if let Some(bytes) = store.visit_sealed_window(
        cid,
        cut.through_sequence,
        cut.byte_offset,
        ANCHOR_BYTES,
        Some(&mut |frame, end| {
            let index = window.rows.len();
            let cached = prior.as_ref().and_then(|prior| {
                let start = usize::try_from(end.checked_sub(cut.byte_offset)?)
                    .ok()?
                    .checked_sub(frame.len())?;
                (prior.window.ends.get(index) == Some(&end)
                    && prior.bytes.get(start..start + frame.len()) == Some(frame))
                .then(|| prior.window.rows[index].clone())
            });
            let row = match cached {
                Some(row) => row,
                None => {
                    let line = std::str::from_utf8(frame)
                        .map_err(|_| invalid("invalid archive tail encoding"))?;
                    decode_archive_transcript_entry(line.trim_end_matches(['\r', '\n']))?
                }
            };
            if row.conversation_id != cid || row.sequence != cut.through_sequence + index as u64 + 1
            {
                return Err(invalid("archive tail is missing, reordered or foreign"));
            }
            if end - cut.byte_offset <= MAX_CACHED_TAIL_BYTES as u64 {
                retained.extend_from_slice(frame);
            }
            cut.reject_reentry(store, cid, &row)?;
            window.rows.push(row);
            window.ends.push(end);
            Ok(())
        }),
    )? {
        if payload::digest(&bytes) != cut.anchor_sha256 {
            return Err(invalid("archive cut boundary changed"));
        }
        cut.verify_last_image(store, cid)?;
        if let Some(identity) = identity
            && window.rows.len() <= MAX_CACHED_TAIL_ROWS
            && window.ends.last().copied() == Some(cut.byte_offset + retained.len() as u64)
            && let Ok(mut slot) = store.replay_tail_cache.0.lock()
        {
            *slot = Some(Arc::new(CachedTail {
                conversation: cid.to_owned(),
                identity: identity.clone(),
                cut: cut.clone(),
                bytes: retained,
                window: window.clone(),
            }));
        }
        return Ok(window);
    }
    cut.verify(store, cid, false, allow_absent)?;
    let Some(mut file) = open_archive(store, cid, allow_absent && cut.through_sequence == 0)?
    else {
        return Ok(Window {
            rows: Vec::new(),
            ends: Vec::new(),
        });
    };
    file.seek(SeekFrom::Start(cut.byte_offset))?;
    let empty = || Window {
        rows: Vec::new(),
        ends: Vec::new(),
    };
    let Some(identity) = identity else {
        return decode_window(store, cid, cut, BufReader::new(file), empty());
    };
    let mut bytes = Vec::new();
    (&mut file)
        .take(MAX_CACHED_TAIL_BYTES as u64 + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() > MAX_CACHED_TAIL_BYTES {
        return decode_window(
            store,
            cid,
            cut,
            BufReader::new(Cursor::new(bytes).chain(file)),
            empty(),
        );
    }

    let prior = store.replay_tail_cache.0.lock().ok().and_then(|slot| {
        slot.as_ref()
            .filter(|cached| {
                cached.conversation == cid
                    && &cached.identity == identity
                    && &cached.cut == cut
                    && bytes.starts_with(&cached.bytes)
            })
            .cloned()
    });
    let (prefix, offset) = match prior {
        Some(prior) => {
            // Exact bytes prove parsing and chronology, not today's index.
            for row in &prior.window.rows {
                cut.reject_reentry(store, cid, row)?;
            }
            (prior.window.clone(), prior.bytes.len())
        }
        None => (empty(), 0),
    };
    let window = decode_window(store, cid, cut, &bytes[offset..], prefix)?;
    if offset != bytes.len()
        && window.rows.len() <= MAX_CACHED_TAIL_ROWS
        && let Ok(mut slot) = store.replay_tail_cache.0.lock()
    {
        *slot = Some(Arc::new(CachedTail {
            conversation: cid.to_owned(),
            identity: identity.clone(),
            cut: cut.clone(),
            bytes,
            window: window.clone(),
        }));
    }
    Ok(window)
}

/// Decode new bytes after a checked contiguous prefix. Callers that reuse a
/// prefix must separately verify its current bytes and index dependencies.
fn decode_window(
    store: &AgentTranscriptStore,
    cid: &str,
    cut: &ArchiveCut,
    mut reader: impl BufRead,
    mut window: Window,
) -> Result<Window> {
    let mut offset = window.ends.last().copied().unwrap_or(cut.byte_offset);
    let mut sequence = window
        .rows
        .last()
        .map_or(cut.through_sequence, |row| row.sequence);
    let mut line = String::new();
    loop {
        let bytes = reader.read_line(&mut line)?;
        if bytes == 0 {
            break;
        }
        if !line.ends_with('\n') {
            return Err(invalid("archive tail has an unterminated row"));
        }
        #[cfg(test)]
        TAIL_ROW_DECODES.with(|count| count.set(count.get() + 1));
        let row = decode_archive_transcript_entry(line.trim_end_matches(['\r', '\n']))?;
        sequence = sequence
            .checked_add(1)
            .ok_or_else(|| invalid("archive tail sequence exhausted"))?;
        if row.conversation_id != cid || row.sequence != sequence {
            return Err(invalid("archive tail is missing, reordered or foreign"));
        }
        cut.reject_reentry(store, cid, &row)?;
        offset = offset
            .checked_add(u64::try_from(bytes).map_err(|_| invalid("archive row length exhausted"))?)
            .ok_or_else(|| invalid("archive offset exhausted"))?;
        window.rows.push(row);
        window.ends.push(offset);
        line.clear();
    }
    Ok(window)
}

impl AgentTranscriptStore {
    /// Proves only that this original ordinary batch needs no accounting repair
    /// for typed replay. The caller holds its conversation lease. This is not a
    /// physical-source settlement proof: the original receipt must remain with
    /// its ordinary owner until that owner checks actual bytes and acknowledges.
    pub fn replay_cut_covers_complete_accounting_locked(
        &self,
        batch: &crate::TranscriptAppendBatch,
    ) -> Result<bool> {
        let Some(accounting) = batch.row_accounting() else {
            return Ok(false);
        };
        if batch.has_initial_authority() {
            return Ok(false);
        }
        accounting.validate(batch.entries())?;
        let Some(snapshot) = self.replay_epoch_snapshot_locked(batch.conversation_id())? else {
            return Ok(false);
        };
        let Some(cut) = &snapshot.archive_cut else {
            return Ok(false);
        };
        if batch
            .entries()
            .last()
            .is_none_or(|row| row.sequence > cut.through_sequence)
        {
            return Ok(false);
        }
        let originals = self
            .indexed_row_origins_locked(batch.conversation_id(), batch.entries())?
            .ok_or_else(|| invalid("required archived receipt images disappeared"))?;
        if &originals != accounting.origins() {
            return Err(invalid(
                "archived receipt has a different original append owner",
            ));
        }
        self.verify_ordinary_accounting_committed_locked(batch)?;
        Ok(true)
    }

    /// Reads only the post-cut tail and verifies omitted old pending rows against
    /// full-field index images. The runtime must also check original batch IDs.
    pub fn replay_cursor_view_locked(
        &self,
        cid: &str,
        snapshot: &ReplayEpochSnapshot,
        pending: &[TranscriptEntry],
    ) -> Result<Option<(ConversationTranscriptView, TranscriptRowOrigins)>> {
        let Some(cut) = &snapshot.archive_cut else {
            return Ok(None);
        };
        if self.active_delete_pending(cid)? {
            return Err(invalid(
                "conversation publication or deletion is incomplete",
            ));
        }
        let window = read_window(self, cid, cut, false, Some(&snapshot.identity))?;
        self.check_revalidated_typed_read_locked(cid, cut.through_sequence, &window.rows)?;
        let mut old = BTreeMap::<u64, &TranscriptEntry>::new();
        let mut logical = window
            .rows
            .iter()
            .map(|row| (row.sequence, row.clone()))
            .collect::<BTreeMap<_, _>>();
        for row in pending {
            row.validate()?;
            if row.conversation_id != cid {
                return Err(invalid("pending cursor source is foreign"));
            }
            if row.sequence <= cut.through_sequence {
                if old
                    .insert(row.sequence, row)
                    .is_some_and(|previous| previous != row)
                {
                    return Err(invalid("pending cursor prefix rows conflict"));
                }
            } else if let Some(previous) = logical.get(&row.sequence) {
                if previous != row {
                    return Err(invalid("pending cursor tail conflicts with durable source"));
                }
            } else {
                logical.insert(row.sequence, row.clone());
            }
        }
        let old = old.into_values().cloned().collect::<Vec<_>>();
        let settled = self
            .indexed_row_origins_locked(cid, &old)?
            .ok_or_else(|| invalid("required old pending row images disappeared"))?;
        let logical = logical.into_values().collect::<Vec<_>>();
        let mut expected = cut.through_sequence;
        for row in &logical {
            cut.reject_reentry(self, cid, row)?;
            expected = expected
                .checked_add(1)
                .ok_or_else(|| invalid("logical cursor sequence exhausted"))?;
            if row.sequence != expected {
                return Err(invalid("logical cursor source has a gap"));
            }
        }
        Ok(Some((
            ConversationTranscriptView {
                committed: window.rows,
                logical,
            },
            settled,
        )))
    }

    pub(super) fn replay_archive_tail_locked(
        &self,
        cid: &str,
        cut: &ArchiveCut,
        allow_absent: bool,
    ) -> Result<Vec<TranscriptEntry>> {
        Ok(read_window(self, cid, cut, allow_absent, None)?.rows)
    }

    /// Captures the physical tail already qualified by offline source repair.
    /// No pending rows or missing required backing can supply image evidence.
    pub(crate) fn capture_revalidated_replay_tail_locked(
        &self,
        cid: &str,
        snapshot: &ReplayEpochSnapshot,
        settled: u64,
    ) -> Result<()> {
        let Some(cut) = &snapshot.archive_cut else {
            return Ok(());
        };
        if cut.through_sequence >= settled {
            return Ok(());
        }
        let rows = self.replay_archive_tail_locked(cid, cut, false)?;
        if rows.last().map(|row| row.sequence) != Some(settled) {
            return Err(invalid(
                "archive frontier changed before verified tail capture",
            ));
        }
        self.capture_verified_tail_images_locked(cid, &rows)
    }

    /// Before retiring any row-only receipts, recheck the exact committed
    /// tail images required by typed replay. A retry must not treat the
    /// earlier verified-state rename as proof that those images still exist.
    pub(crate) fn check_revalidated_replay_tail_locked(
        &self,
        cid: &str,
        snapshot: &ReplayEpochSnapshot,
    ) -> Result<()> {
        if let Some(cut) = &snapshot.archive_cut {
            let rows = self.replay_archive_tail_locked(cid, cut, false)?;
            self.check_revalidated_typed_read_locked(cid, cut.through_sequence, &rows)?;
        }
        Ok(())
    }

    /// Rechecks the previously bound tail before recovery can write or retire
    /// receipts. An interrupted writer's uncommitted suffix is not evidence.
    pub(crate) fn check_bound_replay_tail_locked(
        &self,
        cid: &str,
        snapshot: &ReplayEpochSnapshot,
        through: u64,
        interrupted: bool,
    ) -> Result<()> {
        let Some(cut) = snapshot
            .archive_cut
            .as_ref()
            .filter(|cut| cut.through_sequence < through)
        else {
            return Ok(());
        };
        let rows = if interrupted {
            let mut reader = self.revalidation_committed_reader(cid)?;
            let remaining = reader
                .limit()
                .checked_sub(cut.byte_offset)
                .ok_or_else(|| invalid("verified archive cut exceeds committed RAW"))?;
            reader.get_mut().seek(SeekFrom::Start(cut.byte_offset))?;
            reader.set_limit(remaining);
            decode_window(
                self,
                cid,
                cut,
                BufReader::new(reader),
                Window {
                    rows: Vec::new(),
                    ends: Vec::new(),
                },
            )?
            .rows
        } else {
            self.replay_archive_tail_locked(cid, cut, false)?
        };
        let verified = &rows[..rows.partition_point(|row| row.sequence <= through)];
        if verified.last().map(|row| row.sequence) != Some(through)
            || self.indexed_row_origins_locked(cid, verified)?.is_none()
        {
            return Err(invalid("required verified startup tail image is missing"));
        }
        Ok(())
    }
}

fn open_archive(
    store: &AgentTranscriptStore,
    cid: &str,
    allow_absent: bool,
) -> Result<Option<File>> {
    if let Some(file) = store.sealed_reader(cid)? {
        return Ok(Some(file));
    }
    let path = store.selected_raw_path(cid)?;
    match fs::symlink_metadata(&path) {
        Ok(metadata) if metadata.file_type().is_file() => {
            let file = fs::OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
                .open(path)?;
            if !file.metadata()?.is_file() {
                return Err(invalid("archive cut source changed to a nonregular file"));
            }
            Ok(Some(file))
        }
        Ok(_) => Err(invalid("archive cut source is not a regular file")),
        Err(error) if allow_absent && error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}

fn anchor(file: &mut File, offset: u64) -> Result<String> {
    let start = offset.saturating_sub(ANCHOR_BYTES);
    file.seek(SeekFrom::Start(start))?;
    let mut bytes = vec![
        0;
        usize::try_from(offset - start)
            .map_err(|_| invalid("archive anchor is too large"))?
    ];
    file.read_exact(&mut bytes)?;
    if offset > 0 && bytes.last() != Some(&b'\n') {
        return Err(invalid("archive cut is not a row boundary"));
    }
    Ok(payload::digest(&bytes))
}

fn prefix_digest(file: &mut File, previous: &ArchiveCut, through: u64) -> Result<String> {
    if through < previous.byte_offset {
        return Err(invalid("archive prefix offset rewound"));
    }
    file.seek(SeekFrom::Start(0))?;
    let mut hash = Sha256::new();
    let mut position = 0u64;
    let mut buffer = [0; 64 * 1024];
    for boundary in [previous.byte_offset, through] {
        while position < boundary {
            let limit = usize::try_from((boundary - position).min(buffer.len() as u64))
                .map_err(|_| invalid("archive prefix chunk overflow"))?;
            file.read_exact(&mut buffer[..limit])?;
            hash.update(&buffer[..limit]);
            position += limit as u64;
        }
        if boundary == previous.byte_offset && finish_digest(hash.clone()) != previous.prefix_sha256
        {
            return Err(invalid("previous archive prefix changed"));
        }
    }
    Ok(finish_digest(hash))
}

fn finish_digest(hash: Sha256) -> String {
    hash.finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}
