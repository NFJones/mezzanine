//! Physical RAW frame seals. Version six adds these to the ordinary placement
//! transaction, not to the replay projection. Each complete TSV frame is a
//! segment. The last frame is the active tail unless it exceeds the byte cap,
//! in which case it is a dedicated sealed segment and the tail is empty.
//! Only a checked append may omit untouched segments. No offset, cache hit or
//! SQLite row acknowledges a receipt or substitutes for the selected RAW bytes.

use super::*;
use rusqlite::{Connection, OpenFlags, OptionalExtension, params};
use std::fs::File;

mod forest;
mod suffix;

const ROWS: u64 = 128;
const BYTES: u64 = 1024 * 1024;
const MAX_HOT: usize = 64;
type Hash = [u8; 32];
type FrameVisitor<'a> = dyn FnMut(&[u8], u64) -> Result<()> + 'a;

#[derive(Clone, Debug, Default)]
pub(crate) struct Frontiers(Arc<Mutex<BTreeMap<String, Cut>>>);

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Cut {
    identity: (u64, u64),
    placement: (u64, u64),
    seed: Hash,
    pub(super) count: u64,
    pub(super) end: u64,
    chain: Hash,
    summary: Hash,
    peaks: forest::Forest,
    indexed_systems: bool,
}

/// Test-only, caller-local counters. RAW bytes exclude receipt serialization,
/// canonical row-image hashing, metadata and SQLite's own page traffic.
#[cfg(test)]
#[derive(Default, Debug)]
pub(crate) struct Work {
    pub passes: u64,
    pub read: u64,
    pub hashed: u64,
    pub points: u64,
    pub siblings: u64,
    pub syncs: u64,
    pub lease: std::time::Duration,
}

#[cfg(test)]
thread_local! {
    pub(crate) static WORK: std::cell::RefCell<Work> = std::cell::RefCell::default();
    pub(crate) static LEGACY_CONTROL: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

fn conflict() -> TranscriptStoreError {
    TranscriptStoreError::conflict("transcript RAW frame or committed frontier changed")
}

fn identity(meta: &std_fs::Metadata) -> (u64, u64) {
    (meta.dev(), meta.ino())
}

fn seed(db: &Connection, cid: &str) -> Result<Hash> {
    let namespace: String = db.query_row(
        "SELECT namespace FROM origin_meta WHERE singleton=1",
        [],
        |r| r.get(0),
    )?;
    Ok(Sha256::new()
        .chain_update(b"mez-raw-frame/1\0")
        .chain_update(cid.as_bytes())
        .chain_update([0])
        .chain_update(namespace.as_bytes())
        .finalize()
        .into())
}

/// Absence is distinct from a producer image. A missing placement or execution
/// descriptor cannot silently turn a producer row into an imported legacy row.
fn frame_hash(
    db: &Connection,
    seed: Hash,
    previous: Hash,
    seq: u64,
    start: u64,
    bytes: &[u8],
) -> Result<Hash> {
    let mut hash = Sha256::new()
        .chain_update(seed)
        .chain_update(previous)
        .chain_update(seq.to_le_bytes())
        .chain_update(start.to_le_bytes());
    let mut query = db.prepare_cached(
        "SELECT o.origin, i.digest, e.origin, e.payload, e.sha256, i.origin
        FROM (SELECT ?1 AS sequence) s LEFT JOIN origins o USING(sequence)
        LEFT JOIN row_digests i USING(sequence) LEFT JOIN execution_sources e USING(sequence)",
    )?;
    let mut rows = query.query([seq.to_string()])?;
    let row = rows.next()?.ok_or_else(conflict)?;
    for column in 0..6 {
        match row.get::<_, Option<String>>(column)? {
            Some(value) => {
                hash.update([1]);
                hash.update((value.len() as u64).to_le_bytes());
                hash.update(value.as_bytes());
            }
            None => hash.update([0]),
        }
    }
    if rows.next()?.is_some() {
        return Err(conflict());
    }
    Ok(hash.chain_update(bytes).finalize().into())
}

/// A rewrite explicitly returns to fully checked v5. This executes inside
/// the edit/resequence transaction, never as a response to failed validation.
pub(crate) fn invalidate(db: &Connection, version: u32) -> Result<()> {
    if version == 6 {
        if suffix::intent(db)?.is_some() {
            return Err(conflict());
        }
        db.execute_batch("DROP TABLE raw_suffix; DROP TABLE raw_nodes; DROP TABLE raw_frames; DROP TABLE raw_frontier; PRAGMA user_version=5;")?;
    }
    Ok(())
}

fn version(db: &Connection) -> Result<u32> {
    let v = db.query_row("PRAGMA user_version", [], |r| r.get::<_, u32>(0))?;
    let tables: u32 = db.query_row("SELECT count(*) FROM sqlite_master WHERE name IN ('raw_frames','raw_frontier','raw_suffix','raw_nodes') AND type='table'", [], |r| r.get(0))?;
    if v > 6 || tables != if v == 6 { 4 } else { 0 } {
        return Err(conflict());
    }
    Ok(v)
}

fn open(directory: &Path) -> Result<Option<Connection>> {
    let path = directory.join("row-origins.sqlite3");
    if !path.try_exists()? {
        let metadata = directory.join(SESSION_METADATA_FILE_NAME);
        if metadata.try_exists()? {
            let record = serde_json::from_slice::<ConversationMetadata>(&std_fs::read(metadata)?)
                .map_err(|_| conflict())?;
            if record.row_origins_required
                || !(1..=SESSION_METADATA_VERSION).contains(&record.version)
            {
                return Err(conflict());
            }
        }
        return Ok(None);
    }
    crate::row_origins::check_ordinary_placement_destination(directory)?;
    let db = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY
            | OpenFlags::SQLITE_OPEN_NO_MUTEX
            | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )?;
    if version(&db)? != 6 {
        return Ok(None);
    }
    AgentTranscriptStore::validate_placement_schema(&db)?;
    Ok(Some(db))
}

fn position(row: &rusqlite::Row<'_>, column: usize) -> rusqlite::Result<u64> {
    let value: i64 = row.get(column)?;
    u64::try_from(value).map_err(|_| rusqlite::Error::IntegralValueOutOfRange(column, value))
}

fn sql_position(value: u64) -> Result<i64> {
    i64::try_from(value).map_err(|_| conflict())
}

impl Cut {
    fn read(db: &Connection, cid: &str, directory: &Path, file: &File) -> Result<Self> {
        let (count, end, chain, summary, proof, peaks, indexed_systems) = db.query_row(
            "SELECT rows, bytes, chain, summary, proof, peaks, indexed_systems FROM raw_frontier WHERE singleton=1",
            [],
            |r| {
                Ok((
                    position(r, 0)?,
                    position(r, 1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get::<_, Hash>(4)?,
                    r.get(5)?,
                    r.get(6)?,
                ))
            },
        )?;
        let cut = Self {
            identity: identity(&file.metadata()?),
            placement: identity(&std_fs::symlink_metadata(
                directory.join("row-origins.sqlite3"),
            )?),
            seed: seed(db, cid)?,
            count,
            end,
            chain,
            summary,
            peaks: forest::Forest::read(peaks, count)?,
            indexed_systems,
        };
        if count == 0 || cut.proof() != proof || file.metadata()?.len() < end {
            return Err(conflict());
        }
        Ok(cut)
    }

    fn proof(&self) -> Hash {
        Sha256::new()
            .chain_update(self.seed)
            .chain_update(self.count.to_le_bytes())
            .chain_update(self.end.to_le_bytes())
            .chain_update(self.chain)
            .chain_update(self.summary)
            .chain_update([u8::from(self.indexed_systems)])
            .chain_update(self.peaks.bytes())
            .finalize()
            .into()
    }

    /// Read exact bounded slices from the retained descriptor. Only the
    /// explicitly selected frame can require more than the active byte cap.
    fn frame(
        &self,
        db: &Connection,
        file: &File,
        seq: u64,
        tail_only: bool,
    ) -> Result<Option<TranscriptEntry>> {
        let Some((_, bytes)) = self.read_frame(db, file, seq, tail_only)? else {
            return Ok(None);
        };
        let row = decode(&bytes, seq)?;
        crate::row_origins::verify_frame_image(db, &row)?;
        Ok(Some(row))
    }

    /// Keep the bytes actually hashed for cursor boundary qualification.
    fn read_frame(
        &self,
        db: &Connection,
        file: &File,
        seq: u64,
        tail_only: bool,
    ) -> Result<Option<(u64, Vec<u8>)>> {
        let (start, end, previous, seal): (u64, u64, Hash, Hash) = db.query_row(
            "SELECT start, end, previous, seal FROM raw_frames WHERE sequence=?1",
            [sql_position(seq)?],
            |r| Ok((position(r, 0)?, position(r, 1)?, r.get(2)?, r.get(3)?)),
        )?;
        if start >= end
            || end > self.end
            || (seq == self.count && (end != self.end || seal != self.chain))
        {
            return Err(conflict());
        }
        if seq == 1 {
            if start != 0 || previous != self.seed {
                return Err(conflict());
            }
        } else {
            let prior: (u64, Hash) = db.query_row(
                "SELECT end,seal FROM raw_frames WHERE sequence=?1",
                [sql_position(seq - 1)?],
                |r| Ok((position(r, 0)?, r.get(1)?)),
            )?;
            if prior != (start, previous) {
                return Err(conflict());
            }
        }
        self.peaks.verify(
            db,
            self.count,
            seq,
            forest::leaf(seq, start, end, previous, seal),
        )?;
        if tail_only && end - start > BYTES {
            return Ok(None);
        }
        let size = usize::try_from(end - start).map_err(|_| conflict())?;
        let mut bytes = Vec::new();
        bytes.try_reserve_exact(size).map_err(|_| conflict())?;
        bytes.resize(size, 0);
        file.read_exact_at(&mut bytes, start)?;
        #[cfg(test)]
        WORK.with_borrow_mut(|w| {
            w.read += size as u64;
            w.hashed += size as u64;
            w.points += 1;
        });
        if frame_hash(db, self.seed, previous, seq, start, &bytes)? != seal {
            return Err(conflict());
        }
        Ok(Some((start, bytes)))
    }

    fn full(&self, db: &Connection, cid: &str, file: &File) -> Result<()> {
        self.scan(db, cid, file, false)
    }

    /// Repair runs inside a rollback transaction and cannot change the
    /// committed cut. Both modes recompute all peaks from the actual frames.
    fn scan(&self, db: &Connection, cid: &str, file: &File, rebuild: bool) -> Result<()> {
        #[cfg(test)]
        WORK.with_borrow_mut(|w| {
            w.passes += 1;
            w.read += self.end;
            w.hashed += self.end;
        });
        let mut previous = self.seed;
        let mut offset = 0;
        let mut peaks = forest::Forest::default();
        let mut frames = db
            .prepare("SELECT sequence,start,end,previous,seal FROM raw_frames ORDER BY sequence")?;
        let mut rows = if rebuild {
            db.execute_batch("DELETE FROM raw_frames; DELETE FROM raw_nodes;")?;
            None
        } else {
            Some(frames.query([])?)
        };
        let mut input = file;
        input.rewind()?;
        let mut reader = BufReader::new(input.take(self.end));
        let mut bytes = Vec::new();
        for seq in 1..=self.count {
            bytes.clear();
            reader.read_until(b'\n', &mut bytes)?;
            let end = offset + bytes.len() as u64;
            let seal = frame_hash(db, self.seed, previous, seq, offset, &bytes)?;
            if let Some(rows) = rows.as_mut() {
                let frame = rows.next()?.ok_or_else(conflict)?;
                if position(frame, 0)? != seq
                    || position(frame, 1)? != offset
                    || position(frame, 2)? != end
                    || frame.get::<_, Hash>(3)? != previous
                    || frame.get::<_, Hash>(4)? != seal
                {
                    return Err(conflict());
                }
            } else {
                db.execute(
                    "INSERT INTO raw_frames VALUES (?1,?2,?3,?4,?5)",
                    params![
                        sql_position(seq)?,
                        sql_position(offset)?,
                        sql_position(end)?,
                        previous,
                        seal
                    ],
                )?;
            }
            // Cold verification recomputes every seal from RAW and placement.
            // Conversion already validated chronology and canonical images;
            // only repair needs to reconstruct those semantics here.
            if !bytes.ends_with(b"\n") {
                return Err(conflict());
            }
            if rebuild {
                let row = decode(&bytes, seq)?;
                if row.conversation_id != cid {
                    return Err(conflict());
                }
                crate::row_origins::verify_frame_image(db, &row)?;
            }
            peaks.push(
                rebuild.then_some(db),
                seq,
                forest::leaf(seq, offset, end, previous, seal),
            )?;
            previous = seal;
            offset = end;
        }
        if rows
            .as_mut()
            .map(|r| r.next())
            .transpose()?
            .flatten()
            .is_some()
            || offset != self.end
            || previous != self.chain
            || peaks != self.peaks
        {
            return Err(conflict());
        }
        Ok(())
    }
}

fn decode(bytes: &[u8], seq: u64) -> Result<TranscriptEntry> {
    let line = std::str::from_utf8(bytes)
        .map_err(|_| conflict())?
        .strip_suffix('\n')
        .ok_or_else(conflict)?;
    let row = decode_archive_transcript_entry(line.trim_end_matches('\r'))?;
    if row.sequence != seq {
        return Err(conflict());
    }
    Ok(row)
}

/// History consumers, cold adoption and restore must not rediscover a legacy
/// duplicate if the sealed directory file disappeared.
pub(crate) fn verify_directory(directory: &Path, cid: &str) -> Result<()> {
    verified_file(directory, cid, false).map(drop)
}

/// Only the recovery owner may examine bytes past the accounted cut. The
/// checked descriptor, not a subsequent open of its pathname, serves readers.
pub(super) fn verified_file(directory: &Path, cid: &str, recovery: bool) -> Result<Option<File>> {
    let Some(db) = open(directory)? else {
        return Ok(None);
    };
    let path = directory.join(SESSION_TRANSCRIPT_FILE_NAME);
    let mut file =
        AgentTranscriptStore::open_checked_raw_transcript(&path, OpenOptions::new().read(true))
            .map_err(|_| conflict())?;
    let before = file.metadata()?;
    let cut = Cut::read(&db, cid, directory, &file)?;
    if cut.end != before.len() && (!recovery || suffix::intent(&db)?.is_none()) {
        return Err(conflict());
    }
    cut.full(&db, cid, &file)?;
    AgentTranscriptStore::check_raw_transcript_at(&path, &file)?;
    if !crate::prefix_seal::raw_observation_unchanged(&before, &file.metadata()?) {
        return Err(conflict());
    }
    file.rewind()?;
    Ok(Some(file))
}

impl AgentTranscriptStore {
    /// Opens only the sealed committed cut after the caller has preflighted
    /// the exact receipt that owns any bytes beyond it, under the same lease.
    pub(crate) fn revalidation_committed_reader(&self, cid: &str) -> Result<std::io::Take<File>> {
        let directory = self.session_dir_for(cid)?;
        let db = open(&directory)?.ok_or_else(conflict)?;
        let file = verified_file(&directory, cid, true)?.ok_or_else(conflict)?;
        let end = Cut::read(&db, cid, &directory, &file)?.end;
        Ok(file.take(end))
    }

    /// Selects a typed replay boundary inside the already authenticated cut.
    /// The caller has checked the interrupted suffix owner under the same lease.
    pub(crate) fn revalidation_archive_boundary(
        &self,
        cid: &str,
        through: u64,
        offset: u64,
    ) -> Result<File> {
        let directory = self.session_dir_for(cid)?;
        let db = open(&directory)?.ok_or_else(conflict)?;
        let file = verified_file(&directory, cid, true)?.ok_or_else(conflict)?;
        let cut = Cut::read(&db, cid, &directory, &file)?;
        let end = if through == 0 {
            0
        } else {
            let (start, bytes) = cut
                .read_frame(&db, &file, through, false)?
                .ok_or_else(conflict)?;
            start.checked_add(bytes.len() as u64).ok_or_else(conflict)?
        };
        if through > cut.count || offset > cut.end || end != offset {
            return Err(conflict());
        }
        Ok(file)
    }

    /// Reconstructs a converted conversation's frame offsets and proof nodes.
    /// Returns false for legacy history. Never repairs or adopts RAW, missing
    /// placement, a lost frontier or an interrupted writer's suffix.
    pub fn rebuild_raw_frame_index(&self, cid: &str) -> Result<bool> {
        let lease = self.acquire_conversation_lock_without_recovery(cid)?;
        let directory = self.session_dir_for(cid)?;
        if open(&directory)?.is_none() {
            return Ok(false);
        }
        let path = self.transcript_path_for(cid)?;
        let file = Self::open_checked_raw_transcript(&path, OpenOptions::new().read(true))?;
        let before = file.metadata()?;
        let mut db = self.open_row_origins_locked(cid)?;
        let tx = db.transaction()?;
        let cut = Cut::read(&tx, cid, &directory, &file)?;
        if suffix::intent(&tx)?.is_some() || before.len() != cut.end {
            return Err(conflict());
        }
        cut.scan(&tx, cid, &file, true)?;
        self.check_selected_raw_transcript(cid, &path, &file)?;
        self.check_acquired_conversation_lock(cid, &lease)?;
        if Cut::read(&tx, cid, &directory, &file)? != cut
            || !crate::prefix_seal::raw_observation_unchanged(&before, &file.metadata()?)
        {
            return Err(conflict());
        }
        tx.commit()?;
        Ok(true)
    }

    /// Look up original sources for a lifecycle control. An absent legacy
    /// reference requires a checked scan; a contradictory one is an error.
    pub(crate) fn sealed_occurrences(
        &self,
        cid: &str,
        requested: &BTreeSet<mez_agent::ContextBlockOccurrenceId>,
    ) -> Result<Option<Vec<TranscriptEntry>>> {
        let Some((_, _, Some(extension))) = self.warm_overlap(cid, &[], true)? else {
            return Ok(None);
        };
        let source = extension.source;
        let cut = source.cut.as_ref().ok_or_else(conflict)?;
        // An unindexed system envelope could repeat a requested occurrence
        // at another sequence. A point proof alone cannot exclude it.
        if !cut.indexed_systems {
            return Ok(None);
        }
        let db = open(&self.session_dir_for(cid)?)?.ok_or_else(conflict)?;
        let mut rows = Vec::new();
        for id in requested {
            let Some(image) = self.indexed_occurrence_reference_locked(cid, *id, 0)? else {
                return Ok(None);
            };
            let row = cut
                .frame(&db, &source.file, image.sequence, false)?
                .ok_or_else(conflict)?;
            if row.conversation_id != cid || self.transcript_entry_revision(&row)? != image.digest {
                return Err(conflict());
            }
            rows.push(row);
        }
        self.check_reconciled_raw_source_locked(cid, &source)?;
        Ok(Some(rows))
    }

    pub(super) fn sealed_next_sequence(&self, cid: &str) -> Result<Option<u64>> {
        let Some((_, _, Some(extension))) = self.warm_overlap(cid, &[], true)? else {
            return Ok(None);
        };
        let cut = extension.source.cut.ok_or_else(conflict)?;
        let db = open(&self.session_dir_for(cid)?)?.ok_or_else(conflict)?;
        let row = cut
            .frame(&db, &extension.source.file, cut.count, false)?
            .ok_or_else(conflict)?;
        if row.conversation_id != cid {
            return Err(conflict());
        }
        Ok(Some(row.sequence.checked_add(1).ok_or_else(conflict)?))
    }

    pub(crate) fn sealed_reader(&self, cid: &str) -> Result<Option<File>> {
        verified_file(&self.session_dir_for(cid)?, cid, false)
    }

    /// A typed cursor may omit its covered history, not the physical frames
    /// supplying its boundary or any row used in the returned window.
    pub(crate) fn visit_sealed_window(
        &self,
        cid: &str,
        through: u64,
        offset: u64,
        anchor_len: u64,
        mut visit: Option<&mut FrameVisitor<'_>>,
    ) -> Result<Option<Vec<u8>>> {
        let Some((_, _, Some(extension))) = self.warm_overlap(cid, &[], true)? else {
            return Ok(None);
        };
        let source = extension.source;
        let cut = source.cut.as_ref().ok_or_else(conflict)?;
        let db = open(&self.session_dir_for(cid)?)?.ok_or_else(conflict)?;
        let before = source.file.metadata()?;
        if through > cut.count || offset > cut.end || (through == 0) != (offset == 0) {
            return Err(conflict());
        }
        let first = offset.saturating_sub(anchor_len);
        let mut boundary = vec![0; (offset - first) as usize];
        let mut end = offset;
        for seq in (1..=through).rev() {
            if end <= first {
                break;
            }
            let (start, bytes) = cut
                .read_frame(&db, &source.file, seq, false)?
                .ok_or_else(conflict)?;
            if start + bytes.len() as u64 != end {
                return Err(conflict());
            }
            let left = start.max(first);
            boundary[(left - first) as usize..(end - first) as usize]
                .copy_from_slice(&bytes[(left - start) as usize..]);
            end = start;
        }
        if end > first {
            return Err(conflict());
        }
        if let Some(visit) = visit.as_mut() {
            end = offset;
            for seq in through + 1..=cut.count {
                let (start, bytes) = cut
                    .read_frame(&db, &source.file, seq, false)?
                    .ok_or_else(conflict)?;
                if start != end {
                    return Err(conflict());
                }
                end += bytes.len() as u64;
                visit(&bytes, end)?;
            }
            if end != cut.end {
                return Err(conflict());
            }
        }
        self.check_reconciled_raw_source_locked(cid, &source)?;
        if before.len() != cut.end
            || !crate::prefix_seal::raw_observation_unchanged(&before, &source.file.metadata()?)
        {
            return Err(conflict());
        }
        Ok(Some(boundary))
    }

    pub(crate) fn history_reader(&self, cid: &str) -> Result<File> {
        if let Some(file) = self.sealed_reader(cid)? {
            return Ok(file);
        }
        File::open(self.selected_raw_path(cid)?).map_err(|error| {
            if error.kind() == std::io::ErrorKind::NotFound {
                TranscriptStoreError::new(
                    TranscriptStoreErrorKind::NotFound,
                    "conversation transcript not found",
                )
            } else {
                error.into()
            }
        })
    }

    pub(crate) fn reconciliation_reader(&self, cid: &str, path: &Path) -> Result<File> {
        if let Some(file) = self.sealed_reader(cid)? {
            self.check_selected_raw_transcript(cid, path, &file)?;
            return Ok(file);
        }
        Self::open_checked_raw_transcript(path, OpenOptions::new().read(true))
    }

    /// Direct imports and custody writes do not publish ordinary accounting.
    /// Verify the complete prior cut before reverting to legacy validation.
    pub(super) fn prepare_unindexed_append(&self, cid: &str) -> Result<()> {
        if verified_file(&self.session_dir_for(cid)?, cid, false)?.is_some() {
            let mut db = self.open_row_origins_locked(cid)?;
            let tx = db.transaction()?;
            invalidate(&tx, version(&tx)?)?;
            tx.commit()?;
        }
        Ok(())
    }

    fn remember_cut(&self, cid: &str, cut: Cut) -> Result<()> {
        let mut cache = self.raw_frontiers.0.lock().map_err(|_| conflict())?;
        if cache.len() >= MAX_HOT && !cache.contains_key(cid) {
            cache.pop_first();
        }
        cache.insert(cid.to_owned(), cut);
        Ok(())
    }

    pub(crate) fn warm_overlap(
        &self,
        cid: &str,
        entries: &[TranscriptEntry],
        capture: bool,
    ) -> Result<Option<(u64, bool, Option<ValidatedRawExtension>)>> {
        let directory = self.session_dir_for(cid)?;
        let Some(db) = open(&directory)? else {
            return Ok(None);
        };
        let path = self.transcript_path_for(cid)?;
        let file = Self::open_checked_raw_transcript(&path, OpenOptions::new().read(true))
            .map_err(|_| conflict())?;
        let before = file.metadata()?;
        let cut = Cut::read(&db, cid, &directory, &file)?;
        if self
            .raw_frontiers
            .0
            .lock()
            .map_err(|_| conflict())?
            .get(cid)
            != Some(&cut)
        {
            cut.full(&db, cid, &file)?;
            self.check_selected_raw_transcript(cid, &path, &file)?;
            if !crate::prefix_seal::raw_observation_unchanged(&before, &file.metadata()?) {
                return Err(conflict());
            }
        }
        // A pending physical suffix belongs exclusively to its original
        // proposal. Even complete visible frames are not accounting evidence.
        let pending = suffix::intent(&db)?;
        if before.len() != cut.end || pending.is_some() {
            cut.full(&db, cid, &file)?;
            let (proof, owner) = pending.ok_or_else(conflict)?;
            suffix::check(&cut, &file, entries, &owner, proof)?;
        }
        let matches = if entries.is_empty() {
            // Cursor/sequence probes need the active seal, not its decoded row.
            cut.read_frame(&db, &file, cut.count, true)?;
            true
        } else {
            cut.verify_span(&db, &file, cid, entries.iter())?
        };
        self.check_selected_raw_transcript(cid, &path, &file)?;
        if !crate::prefix_seal::raw_observation_unchanged(&before, &file.metadata()?) {
            return Err(conflict());
        }
        self.remember_cut(cid, cut.clone())?;
        let count = cut.count;
        let extension = (capture && matches).then(|| ValidatedRawExtension {
            source: ReconciledRawTranscript {
                path,
                file,
                appended_image: None,
                cut: Some(cut),
            },
            committed: count,
            digest: Sha256::new(),
            present: 0,
        });
        Ok(Some((count, matches, extension)))
    }

    /// Publish the frame locators and exact physical hash chain atomically
    /// with placement, after RAW sync. Cold conversion scans once. Never
    /// reseal an already committed prefix from a changed source.
    pub(crate) fn publish_raw_cut(
        &self,
        db: &Connection,
        batch: &crate::TranscriptAppendBatch,
        source: &ReconciledRawTranscript,
        owner: &str,
    ) -> Result<()> {
        let cid = batch.conversation_id();
        let v = version(db)?;
        let file = &source.file;
        let before = file.metadata()?;
        let last = batch.entries().last().ok_or_else(conflict)?.sequence;
        #[cfg(test)]
        if v < 6 && LEGACY_CONTROL.get() {
            return Ok(());
        }
        if v < 6 {
            let through = source.appended_image.ok_or_else(conflict)?.0;
            if (through < ROWS && before.len() < BYTES)
                || self.conversion_has_pending_owner(cid, owner, through)?
            {
                return Ok(());
            }
        }
        let directory = self.session_dir_for(cid)?;
        let mut cut = if v == 6 {
            let old = Cut::read(db, cid, &directory, file)?;
            if source.cut.as_ref() != Some(&old) {
                return Err(conflict());
            }
            if last > old.count {
                let proof = suffix::proof(&old, owner, batch.entries())?;
                if db.execute(
                    "DELETE FROM raw_suffix WHERE singleton=1 AND proof=?1 AND receipt=?2",
                    params![proof, owner],
                )? != 1
                {
                    return Err(conflict());
                }
            } else if suffix::intent(db)?.is_some() || before.len() != old.end {
                return Err(conflict());
            }
            old
        } else {
            if source.cut.is_some() {
                return Err(conflict());
            }
            if v == 4 {
                db.execute_batch("CREATE TABLE execution_sources (origin TEXT PRIMARY KEY, sequence TEXT NOT NULL, payload TEXT NOT NULL, sha256 TEXT NOT NULL);
                    CREATE INDEX execution_sources_sequence ON execution_sources(sequence);")?;
            }
            db.execute_batch("CREATE TABLE raw_suffix(singleton INTEGER PRIMARY KEY CHECK(singleton=1), proof BLOB NOT NULL, receipt TEXT NOT NULL);
                CREATE TABLE raw_frames(sequence INTEGER PRIMARY KEY, start INTEGER NOT NULL, end INTEGER NOT NULL, previous BLOB NOT NULL, seal BLOB NOT NULL);
                CREATE TABLE raw_nodes(height INTEGER NOT NULL, slot INTEGER NOT NULL, hash BLOB NOT NULL, PRIMARY KEY(height,slot)) WITHOUT ROWID;
                CREATE TABLE raw_frontier(singleton INTEGER PRIMARY KEY CHECK(singleton=1), rows INTEGER NOT NULL, bytes INTEGER NOT NULL, chain BLOB NOT NULL, summary BLOB NOT NULL, proof BLOB NOT NULL, peaks BLOB NOT NULL, indexed_systems INTEGER NOT NULL CHECK(indexed_systems IN (0,1)));
                PRAGMA user_version=6;")?;
            let seed = seed(db, cid)?;
            Cut {
                identity: identity(&before),
                placement: identity(&std_fs::symlink_metadata(
                    directory.join("row-origins.sqlite3"),
                )?),
                seed,
                count: 0,
                end: 0,
                chain: seed,
                summary: [0; 32],
                peaks: forest::Forest::default(),
                indexed_systems: true,
            }
        };
        let mut input = file;
        input.seek(SeekFrom::Start(cut.end))?;
        let mut reader = BufReader::new(input.take(before.len() - cut.end));
        let mut bytes = Vec::new();
        let mut insert = db.prepare("INSERT INTO raw_frames VALUES (?1,?2,?3,?4,?5)")?;
        let first = batch.entries()[0].sequence;
        let mut conversion =
            (v < 6).then(|| (Sha256::new(), ConversationSummaryAccumulator::default()));
        while reader.read_until(b'\n', &mut bytes)? != 0 {
            #[cfg(test)]
            WORK.with_borrow_mut(|w| {
                w.read += bytes.len() as u64;
                w.hashed += bytes.len() as u64;
            });
            let seq = cut.count.checked_add(1).ok_or_else(conflict)?;
            let row = decode(&bytes, seq)?;
            if row.conversation_id != cid {
                return Err(conflict());
            }
            if let Some(expected) = seq
                .checked_sub(first)
                .and_then(|i| batch.entries().get(i as usize))
                && (expected != &row
                    || (source.cut.is_some()
                        && bytes != format!("{}\n", encode_transcript_entry(expected)?).as_bytes()))
            {
                return Err(conflict());
            }
            if source.cut.is_some() && (seq < first || seq > last) {
                return Err(conflict());
            }
            if let Some((digest, summary)) = &mut conversion {
                digest.update(&bytes);
                summary.observe(&row);
                if row.role == mez_agent::TranscriptRole::System && cut.indexed_systems {
                    cut.indexed_systems = db.query_row(
                        "SELECT EXISTS(SELECT 1 FROM row_digests WHERE sequence=?1)",
                        [seq.to_string()],
                        |r| r.get(0),
                    )?;
                }
            }
            crate::row_origins::verify_frame_image(db, &row)?;
            let end = cut.end + bytes.len() as u64;
            let seal = frame_hash(db, cut.seed, cut.chain, seq, cut.end, &bytes)?;
            insert.execute(params![
                sql_position(seq)?,
                sql_position(cut.end)?,
                sql_position(end)?,
                cut.chain,
                seal
            ])?;
            cut.peaks.push(
                Some(db),
                seq,
                forest::leaf(seq, cut.end, end, cut.chain, seal),
            )?;
            cut.chain = seal;
            cut.count = seq;
            cut.end = end;
            bytes.clear();
        }
        if cut.count < last
            || cut.end != before.len()
            || !crate::prefix_seal::raw_observation_unchanged(&before, &file.metadata()?)
        {
            return Err(conflict());
        }
        if let Some((digest, summary)) = conversion {
            let actual: Hash = digest.finalize().into();
            if source.appended_image != Some((cut.count, actual)) {
                return Err(conflict());
            }
            let mut summary = summary.finish().ok_or_else(conflict)?;
            summary.project_root = saved_session_project_root(summary.directory.as_deref());
            self.write_summary_sidecar(&summary)?;
        }
        cut.summary = self.summary_seal(cid)?.ok_or_else(conflict)?;
        db.execute(
            "INSERT OR REPLACE INTO raw_frontier VALUES(1,?1,?2,?3,?4,?5,?6,?7)",
            params![
                sql_position(cut.count)?,
                sql_position(cut.end)?,
                cut.chain,
                cut.summary,
                cut.proof(),
                cut.peaks.bytes(),
                cut.indexed_systems
            ],
        )?;
        Ok(())
    }

    fn summary_seal(&self, cid: &str) -> Result<Option<Hash>> {
        Ok(self
            .read_summary_sidecar(cid)?
            .map(|s| Sha256::digest(encode_conversation_summary(&s).as_bytes()).into()))
    }

    pub(super) fn summary_matches_cut(&self, cid: &str, cut: &Cut) -> Result<bool> {
        match self.summary_seal(cid) {
            Ok(image) => Ok(image == Some(cut.summary)),
            // A crash after truncation can leave partial JSON or UTF-8. Only
            // decode errors are repairable; preserve path and I/O refusals.
            Err(error)
                if error.kind() == TranscriptStoreErrorKind::InvalidArgs
                    || error.io_kind() == Some(std::io::ErrorKind::InvalidData) =>
            {
                Ok(false)
            }
            Err(error) => Err(error),
        }
    }

    pub(super) fn repair_sealed_summary(
        &self,
        cid: &str,
        mut file: &File,
        cut: &Cut,
    ) -> Result<()> {
        let db = open(&self.session_dir_for(cid)?)?.ok_or_else(conflict)?;
        file.rewind()?;
        cut.full(&db, cid, file)?;
        file.rewind()?;
        let mut summary = ConversationSummaryAccumulator::default();
        Self::visit_validated_transcript(cid, file.take(cut.end), |row| summary.observe(&row))?;
        let mut summary = summary.finish().ok_or_else(conflict)?;
        summary.project_root = saved_session_project_root(summary.directory.as_deref());
        self.write_summary_sidecar(&summary)
    }

    pub(super) fn verify_warm_settlement(
        &self,
        cid: &str,
        source: &ReconciledRawTranscript,
        entries: &[TranscriptEntry],
        old: &Cut,
        db: &Connection,
    ) -> Result<(u64, bool)> {
        self.check_reconciled_raw_source_locked(cid, source)?;
        let directory = self.session_dir_for(cid)?;
        let file = &source.file;
        let before = file.metadata()?;
        let new = Cut::read(db, cid, &directory, file)?;
        if new.count != old.count.max(entries.last().ok_or_else(conflict)?.sequence)
            || new.end != before.len()
            || new.identity != old.identity
            || new.placement != old.placement
            || new.seed != old.seed
            || !old.verify_span(db, file, cid, entries.iter())?
            || !new.verify_span(db, file, cid, entries.iter())?
            || !crate::prefix_seal::raw_observation_unchanged(&before, &file.metadata()?)
        {
            return Err(conflict());
        }
        let count = new.count;
        self.remember_cut(cid, new)?;
        Ok((count, true))
    }
}

impl Cut {
    fn verify_span<'a>(
        &self,
        db: &Connection,
        file: &File,
        cid: &str,
        entries: impl Iterator<Item = &'a TranscriptEntry>,
    ) -> Result<bool> {
        if self
            .frame(db, file, self.count, true)?
            .is_some_and(|r| r.conversation_id != cid)
        {
            return Err(conflict());
        }
        let mut matches = true;
        for expected in entries.take_while(|row| row.sequence <= self.count) {
            matches &= self.frame(db, file, expected.sequence, false)?.as_ref() == Some(expected);
        }
        Ok(matches)
    }

    pub(super) fn recheck(
        &self,
        store: &AgentTranscriptStore,
        cid: &str,
        file: &File,
        entries: &[&TranscriptEntry],
    ) -> Result<()> {
        let dir = store.session_dir_for(cid)?;
        let db = open(&dir)?.ok_or_else(conflict)?;
        let (proof, owner) = suffix::intent(&db)?.ok_or_else(conflict)?;
        let expected_end = self
            .end
            .checked_add(suffix::check(
                self,
                file,
                entries.iter().copied(),
                &owner,
                proof,
            )?)
            .ok_or_else(conflict)?;
        if file.metadata()?.len() != expected_end
            || Self::read(&db, cid, &dir, file)? != *self
            || !self.verify_span(&db, file, cid, entries.iter().copied())?
        {
            return Err(conflict());
        }
        Ok(())
    }
}
