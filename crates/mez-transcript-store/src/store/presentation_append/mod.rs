//! Exact image qualification for an interrupted ordinary presentation append.
//! A decoded record or a matching image is not publication authority. The
//! caller must separately qualify the selected destination and own its lease.

use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::error::{Result, TranscriptStoreError, TranscriptStoreErrorKind};

use super::{AgentPresentationEntry, AgentTranscriptStore, PresentationPrefixObservation};

pub(super) mod head;
use head::Head;

#[cfg(test)]
mod tests;

#[cfg(test)]
#[derive(Clone, Copy, PartialEq, Eq)]
enum RecordSyncFault {
    BeforeRename,
    Session,
    Root,
    Retirement,
}

#[cfg(test)]
thread_local! {
    static RECORD_SYNC_FAULT: std::cell::Cell<Option<RecordSyncFault>> =
        const { std::cell::Cell::new(None) };
}

#[cfg(test)]
fn fail_record_sync_at(point: RecordSyncFault) -> Result<()> {
    RECORD_SYNC_FAULT.with(|fault| {
        if fault.get() == Some(point) {
            fault.set(None);
            return Err(std::io::Error::other("injected presentation record sync failure").into());
        }
        Ok(())
    })
}

const VERSION: u8 = 1;
const MAX_HEADER_BYTES: u64 = 4096;
pub(super) const MAX_BATCH_BYTES: usize = 64 * 1024 * 1024;
pub(super) const MAX_ENCODED_ROW_BYTES: usize = 1024 * 1024;
pub(super) const MAX_ROWS: usize = 1024;

// The generation belongs to the file, not its reusable name or the receipt.
// Recorded destinations require descriptor attributes on the backing filesystem.
#[cfg(target_os = "linux")]
const TAIL_GENERATION: &str = "user.mez.presentation-generation";
#[cfg(target_os = "macos")]
const TAIL_GENERATION: &str = "org.mezzanine.presentation-generation";

fn tail_generation(tail: &File) -> Result<Option<[u8; 16]>> {
    #[cfg(target_os = "linux")]
    const MISSING: rustix::io::Errno = rustix::io::Errno::NODATA;
    #[cfg(target_os = "macos")]
    const MISSING: rustix::io::Errno = rustix::io::Errno::NOATTR;

    let mut generation = [0; 16];
    match rustix::fs::fgetxattr(tail, TAIL_GENERATION, &mut generation[..]) {
        Ok(16) if generation != [0; 16] => Ok(Some(generation)),
        Ok(_) => Err(TranscriptStoreError::conflict(
            "presentation tail generation is malformed",
        )),
        Err(error) if error == MISSING => Ok(None),
        Err(error) => Err(std::io::Error::from(error).into()),
    }
}

/// Called by the original writer under its conversation lease, never by a
/// recovery reader. Sync the tail before publishing evidence that names it.
fn ensure_tail_generation(tail: &File) -> Result<[u8; 16]> {
    let generation = if let Some(generation) = tail_generation(tail)? {
        generation
    } else {
        let mut generation = [0; 16];
        File::open("/dev/urandom")?.read_exact(&mut generation)?;
        if generation == [0; 16] {
            return Err(TranscriptStoreError::invalid_state(
                "presentation tail generation is empty",
            ));
        }
        rustix::fs::fsetxattr(
            tail,
            TAIL_GENERATION,
            &generation,
            rustix::fs::XattrFlags::CREATE,
        )
        .map_err(std::io::Error::from)?;
        generation
    };
    tail.sync_all()?;
    Ok(generation)
}

/// The exact encoded batch follows this header, without another encoding layer.
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct Header {
    version: u8,
    conversation_id: String,
    generation: [u8; 16],
    prior_frontier: u64,
    tail_offset: u64,
    prefix_digest: [u8; 32],
    // Earlier records could only qualify a destination without an archive.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    compressed_prefix: Option<CompressedPrefix>,
    batch_digest: [u8; 32],
    batch_bytes: usize,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(super) struct CompressedPrefix {
    bytes: u64,
    digest: [u8; 32],
}

pub(super) struct AppendRecord {
    header: Header,
    batch: Vec<u8>,
    last: AgentPresentationEntry,
}

/// A record selected within one open session directory. The lease belongs to
/// the caller; the descriptors keep the live selection check independent of
/// whether another file has since appeared at either name.
pub(super) struct PublishedRecord {
    directory: File,
    file: File,
    path: PathBuf,
    header: Header,
}

/// In-process identity of one recorded writer's published batch and original
/// append destination. This token is not an acknowledgment and cannot authorize
/// a new append. Its descriptors prevent inode reuse while it is retained.
#[derive(Clone)]
pub struct PendingRecordedPresentation(Arc<PendingRecordedPresentationInner>);

/// Shared with the physical owner before dispatch. The writer captures a
/// descriptor-bound receipt on successful rename, before sync or row issuance.
#[derive(Clone, Debug, Default)]
pub struct PresentationAttempt(
    Arc<std::sync::OnceLock<PendingRecordedPresentation>>,
    Arc<std::sync::OnceLock<UnpublishedPresentation>>,
    bool,
);

#[derive(Clone, Debug)]
pub struct UnpublishedPresentation(Arc<FirstIssue>);

#[derive(Debug)]
struct FirstIssue {
    directory: File,
    tail: File,
    path: PathBuf,
    generation: [u8; 16],
    rows: [u8; 32],
    receipt: Arc<std::sync::OnceLock<PendingRecordedPresentation>>,
}

impl PartialEq for UnpublishedPresentation {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}
impl Eq for UnpublishedPresentation {}

fn row_digest(entries: &[AgentPresentationEntry]) -> Result<[u8; 32]> {
    let mut hash = Sha256::new();
    for row in entries {
        let mut row = row.normalize_recorded_append(MAX_ENCODED_ROW_BYTES)?;
        row.sequence = 1;
        hash.update(row.encode()?.as_bytes());
        hash.update(b"\n");
    }
    Ok(hash.finalize().into())
}

impl UnpublishedPresentation {
    /// While holding the lease, recheck the original destination. Once any
    /// publication was possible, even a lost recovery return is proof-only.
    pub(super) fn settle(
        &self,
        store: &AgentTranscriptStore,
        entries: &[AgentPresentationEntry],
    ) -> Result<bool> {
        let first = entries.first().ok_or_else(head::changed)?;
        let cid = &first.conversation_id;
        let original = &self.0;
        if !store.records_presentation_batch(entries)
            || store.presentation_path_for(cid)? != original.path
            || row_digest(entries)? != original.rows
        {
            return Err(head::changed());
        }
        let lease = store.acquire_conversation_lock_without_recovery(cid)?;
        if let Some(pending) = original.receipt.get() {
            drop(lease);
            return store.settle_recorded_presentation(pending, entries);
        }
        let directory = store.session_dir_for(cid)?;
        check_directory_selection(&directory, &original.directory)?;
        AgentTranscriptStore::check_selected_presentation_tail(&original.path, &original.tail)?;
        if tail_generation(&original.tail)? != Some(original.generation)
            || Head::read(&directory, cid)?.is_none()
            || store.startup_refusal_is_retained(cid)?
            || store.fork_target_recovery_artifacts_exist(cid)?
        {
            return Err(head::changed());
        }
        store.check_public_presentation_append_locked(cid)?;
        if path_present(&store.presentation_compaction_witness_path_for(cid)?)? {
            store.recover_presentation_compaction(cid)?;
        }
        let mut writer = store.clone();
        writer.presentation_attempt = Some(PresentationAttempt(
            original.receipt.clone(),
            Default::default(),
            false,
        ));
        writer
            .append_presentation_many_locked_observed(entries, Some(MAX_BATCH_BYTES as u64))
            .map(|_| true)
            .map_err(super::PresentationAppendFailure::into_error)
    }
}

impl PresentationAttempt {
    pub fn parked() -> Self {
        Self(Default::default(), Default::default(), true)
    }
    pub(super) fn is_parked(&self) -> bool {
        self.2
    }

    pub(super) fn bind_if_needed(
        &self,
        store: &AgentTranscriptStore,
        entries: &[AgentPresentationEntry],
    ) -> Result<()> {
        if self.1.get().is_none() {
            self.bind(store, entries)?;
        }
        Ok(())
    }

    pub(super) fn bind(
        &self,
        store: &AgentTranscriptStore,
        entries: &[AgentPresentationEntry],
    ) -> Result<()> {
        let cid = &entries.first().ok_or_else(head::changed)?.conversation_id;
        let directory = store.session_dir_for(cid)?;
        if Head::read(&directory, cid)?.is_none() {
            return Ok(());
        }
        let path = store.presentation_path_for(cid)?;
        let tail = AgentTranscriptStore::open_checked_presentation_tail(
            &path,
            OpenOptions::new().read(true),
        )?;
        let generation = tail_generation(&tail)?.ok_or_else(head::changed)?;
        let proof = FirstIssue {
            directory: File::open(directory)?,
            tail,
            path,
            generation,
            rows: row_digest(entries)?,
            receipt: self.0.clone(),
        };
        self.1
            .set(UnpublishedPresentation(Arc::new(proof)))
            .map_err(|_| head::changed())
    }

    pub(super) fn unpublished(
        &self,
        error: TranscriptStoreError,
    ) -> super::PresentationAppendFailure {
        match self.1.get() {
            Some(original) => {
                super::PresentationAppendFailure::Unpublished(error, original.clone())
            }
            None => super::PresentationAppendFailure::NotIssued(error),
        }
    }

    pub fn pending(&self) -> Option<PendingRecordedPresentation> {
        self.0.get().cloned()
    }
}

struct PendingRecordedPresentationInner {
    record: PublishedRecord,
    tail: File,
    captured: bool,
}

impl PendingRecordedPresentation {
    pub(super) fn new(record: PublishedRecord, tail: File) -> Self {
        Self(Arc::new(PendingRecordedPresentationInner {
            record,
            tail,
            captured: false,
        }))
    }
}

impl PartialEq for PendingRecordedPresentation {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

impl Eq for PendingRecordedPresentation {}

impl std::fmt::Debug for PendingRecordedPresentation {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("PendingRecordedPresentation")
            .finish_non_exhaustive()
    }
}

impl PublishedRecord {
    #[cfg(test)]
    fn publish(root: &Path, directory: &Path, record: &AppendRecord) -> Result<Self> {
        Self::publish_image(root, directory, &record.header, &record.batch, None)
    }

    /// Publish an already checked image without overwriting an older owner.
    /// Both directory syncs are needed when the session directory is new.
    fn publish_image(
        root: &Path,
        directory: &Path,
        header: &Header,
        batch: &[u8],
        capture: Option<(&PresentationAttempt, &File)>,
    ) -> Result<Self> {
        let selected = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
            .open(directory)?;
        let path = directory.join("presentation-append.pending");
        let mut stage = crate::active_metadata::Stage::create(directory)?;
        stage
            .file
            .set_permissions(fs::Permissions::from_mode(0o600))?;
        let encoded_header = serde_json::to_vec(header).map_err(|error| {
            TranscriptStoreError::invalid_state(format!(
                "presentation append record header encode failed: {error}"
            ))
        })?;
        if encoded_header.len() as u64 >= MAX_HEADER_BYTES {
            return Err(TranscriptStoreError::invalid_state(
                "presentation append record header exceeds encoded size bound",
            ));
        }
        stage.file.write_all(&encoded_header)?;
        stage.file.write_all(b"\n")?;
        stage.file.write_all(batch)?;
        stage.file.sync_all()?;
        check_directory_selection(directory, &selected)?;
        AgentTranscriptStore::check_selected_presentation_tail(&stage.path, &stage.file)?;
        let prepared = if let Some((capture, tail)) = capture {
            if capture.pending().is_some() {
                return Err(head::changed());
            }
            let file = AgentTranscriptStore::open_checked_presentation_tail(
                &stage.path,
                OpenOptions::new().read(true),
            )?;
            AgentTranscriptStore::check_selected_presentation_tail(&stage.path, &stage.file)?;
            let record = Self {
                directory: selected.try_clone()?,
                file,
                path: path.clone(),
                header: header.clone(),
            };
            Some((
                capture,
                PendingRecordedPresentation(Arc::new(PendingRecordedPresentationInner {
                    record,
                    tail: tail.try_clone()?,
                    captured: true,
                })),
            ))
        } else {
            None
        };
        #[cfg(test)]
        fail_record_sync_at(RecordSyncFault::BeforeRename)?;
        rustix::fs::renameat_with(
            &selected,
            stage.path.file_name().ok_or_else(|| {
                TranscriptStoreError::invalid_state("presentation append stage has no filename")
            })?,
            &selected,
            "presentation-append.pending",
            rustix::fs::RenameFlags::NOREPLACE,
        )
        .map_err(|error| {
            if error == rustix::io::Errno::EXIST {
                TranscriptStoreError::conflict("presentation append record already exists")
            } else {
                std::io::Error::from(error).into()
            }
        })?;
        // No fallible work between successful rename and capture. A failed
        // rename leaves the original first-issue slot available under lease.
        if let Some((capture, receipt)) = prepared {
            capture.0.set(receipt).map_err(|_| head::changed())?;
        }
        sync_record_publication(root, &selected)?;
        check_directory_selection(directory, &selected)?;
        AgentTranscriptStore::check_selected_presentation_tail(&path, &stage.file)?;
        Ok(Self {
            directory: selected,
            file: stage.file.try_clone()?,
            path,
            header: header.clone(),
        })
    }

    /// Reopen only the selected regular record, then verify its exact contents.
    fn reopen(
        directory: &Path,
        conversation_id: &str,
        tail: &File,
    ) -> Result<(Self, AppendRecord)> {
        let generation = tail_generation(tail)?.ok_or_else(|| {
            TranscriptStoreError::conflict("presentation tail has no recorded generation")
        })?;
        let selected = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
            .open(directory)?;
        let path = directory.join("presentation-append.pending");
        let file = AgentTranscriptStore::open_checked_presentation_tail(
            &path,
            OpenOptions::new().read(true),
        )?;
        let record = AppendRecord::read(BufReader::new(&file), conversation_id, generation)?;
        check_directory_selection(directory, &selected)?;
        AgentTranscriptStore::check_selected_presentation_tail(&path, &file)?;
        Ok((
            Self {
                directory: selected,
                file,
                path,
                header: record.header.clone(),
            },
            record,
        ))
    }

    /// Only the exact selected owner can retire the record. The caller must
    /// have durably settled the underlying payload before invoking this step.
    pub(super) fn retire(&self) -> Result<()> {
        let directory = self.path.parent().ok_or_else(|| {
            TranscriptStoreError::invalid_state("presentation append record has no parent")
        })?;
        check_directory_selection(directory, &self.directory)?;
        AgentTranscriptStore::check_selected_presentation_tail(&self.path, &self.file)?;
        rustix::fs::unlinkat(
            &self.directory,
            "presentation-append.pending",
            rustix::fs::AtFlags::empty(),
        )
        .map_err(std::io::Error::from)?;
        #[cfg(test)]
        fail_record_sync_at(RecordSyncFault::Retirement)?;
        self.directory.sync_all()?;
        check_directory_selection(directory, &self.directory)
    }
}

/// A visible record may have reached rename but not both directory syncs.
/// Establish durable custody before either the writer or recovery adds rows.
fn sync_record_publication(root: &Path, directory: &File) -> Result<()> {
    #[cfg(test)]
    fail_record_sync_at(RecordSyncFault::Session)?;
    directory.sync_all()?;
    #[cfg(test)]
    fail_record_sync_at(RecordSyncFault::Root)?;
    File::open(root)?.sync_all()?;
    Ok(())
}

fn check_directory_selection(path: &Path, directory: &File) -> Result<()> {
    let selected = fs::symlink_metadata(path)?;
    let opened = directory.metadata()?;
    if !selected.is_dir() || (selected.dev(), selected.ino()) != (opened.dev(), opened.ino()) {
        return Err(TranscriptStoreError::conflict(
            "presentation append directory selection changed",
        ));
    }
    Ok(())
}

/// Byte observation only, relative to a record already selected by the caller.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum TailImage {
    Absent,
    Partial { bytes: usize },
    Complete,
    Divergent,
}

impl AppendRecord {
    /// Reads a private record with bounded header and payload allocations.
    /// The generation is provided by the destination owner, not inferred from rows.
    pub(super) fn read(
        mut source: impl BufRead,
        conversation_id: &str,
        generation: [u8; 16],
    ) -> Result<Self> {
        let mut header_bytes = Vec::new();
        (&mut source)
            .take(MAX_HEADER_BYTES + 1)
            .read_until(b'\n', &mut header_bytes)?;
        if header_bytes.len() as u64 > MAX_HEADER_BYTES || !header_bytes.ends_with(b"\n") {
            return Err(TranscriptStoreError::invalid_state(
                "invalid presentation append record header length",
            ));
        }
        let header: Header = serde_json::from_slice(&header_bytes).map_err(|error| {
            TranscriptStoreError::invalid_state(format!(
                "presentation append record header decode failed: {error}"
            ))
        })?;
        if !matches!(header.version, VERSION | 2 | 3)
            || (header.version >= 2 && header.compressed_prefix.is_none())
            || header.conversation_id != conversation_id
            || header.generation != generation
            || header.batch_bytes == 0
            || header.batch_bytes > MAX_BATCH_BYTES
            || header
                .tail_offset
                .checked_add(header.batch_bytes as u64)
                .is_none()
        {
            return Err(TranscriptStoreError::conflict(
                "presentation append record does not match the destination or bounds",
            ));
        }
        let mut batch = Vec::new();
        source
            .take(header.batch_bytes as u64 + 1)
            .read_to_end(&mut batch)?;
        let last = Self::validate_batch(&header, &batch)?;
        Ok(Self {
            header,
            batch,
            last,
        })
    }

    /// Validate the exact recorded image without taking ownership of its bytes.
    fn validate_batch(header: &Header, batch: &[u8]) -> Result<AgentPresentationEntry> {
        if batch.is_empty()
            || batch.len() > MAX_BATCH_BYTES
            || batch.len() != header.batch_bytes
            || !batch.ends_with(b"\n")
            || <[u8; 32]>::from(Sha256::digest(batch)) != header.batch_digest
        {
            return Err(TranscriptStoreError::conflict(
                "presentation append record payload changed",
            ));
        }
        let text = std::str::from_utf8(batch).map_err(|_| {
            TranscriptStoreError::invalid_state("presentation append record payload is not UTF-8")
        })?;
        let mut previous = header.prior_frontier;
        let mut last = None;
        for (index, line) in text[..text.len() - 1].split('\n').enumerate() {
            if index >= MAX_ROWS {
                return Err(TranscriptStoreError::invalid_state(
                    "presentation append record has too many rows",
                ));
            }
            if line.len() > MAX_ENCODED_ROW_BYTES {
                return Err(TranscriptStoreError::invalid_state(
                    "presentation append record row exceeds encoded size bound",
                ));
            }
            let row = AgentPresentationEntry::decode_append_record_row(line)?;
            if row.conversation_id != header.conversation_id
                || if header.version == 3 {
                    row.sequence <= previous
                } else {
                    previous.checked_add(1) != Some(row.sequence)
                        || !AgentTranscriptStore::ordinary_index_settlement_row(&row)
                }
            {
                return Err(TranscriptStoreError::conflict(
                    "presentation append record has foreign or unordered rows",
                ));
            }
            row.validate()?;
            previous = row.sequence;
            last = Some(row);
        }
        last.ok_or_else(|| {
            TranscriptStoreError::invalid_state("presentation append record has no rows")
        })
    }

    /// Match the original order and assigned sequences without allocating a
    /// second batch or accepting a matching subset of the recorded rows.
    fn matches_retained_entries(&self, entries: &[AgentPresentationEntry]) -> Result<bool> {
        if entries.is_empty() || entries.len() > MAX_ROWS {
            return Ok(false);
        }
        let mut recorded = self.batch.split_inclusive(|&byte| byte == b'\n');
        let mut sequence = self.header.prior_frontier;
        for entry in entries {
            let (Some(expected), Some(assigned)) = (recorded.next(), sequence.checked_add(1))
            else {
                return Ok(false);
            };
            if entry.conversation_id != self.header.conversation_id
                || !AgentTranscriptStore::ordinary_index_settlement_row(entry)
            {
                return Ok(false);
            }
            let mut entry = entry.normalize_recorded_append(MAX_ENCODED_ROW_BYTES)?;
            entry.sequence = assigned;
            let encoded = entry.encode()?;
            if expected.strip_suffix(b"\n") != Some(encoded.as_bytes()) {
                return Ok(false);
            }
            sequence = assigned;
        }
        Ok(recorded.next().is_none())
    }

    /// Compare the entire captured prefix and then the exact bytes issued so
    /// far. A framed row boundary is deliberately irrelevant to a partial match.
    pub(super) fn observe_tail(&self, mut tail: impl Read, length: u64) -> Result<TailImage> {
        let Some(suffix_bytes) = length.checked_sub(self.header.tail_offset) else {
            return Ok(TailImage::Divergent);
        };
        if suffix_bytes > self.batch.len() as u64 {
            return Ok(TailImage::Divergent);
        }
        let mut digest = Sha256::new();
        let mut scratch = [0; 8192];
        let mut prefix = (&mut tail).take(self.header.tail_offset);
        loop {
            let count = prefix.read(&mut scratch)?;
            if count == 0 {
                break;
            }
            digest.update(&scratch[..count]);
        }
        if prefix.limit() != 0 || <[u8; 32]>::from(digest.finalize()) != self.header.prefix_digest {
            return Ok(TailImage::Divergent);
        }
        let suffix_bytes = suffix_bytes as usize;
        for expected in self.batch[..suffix_bytes].chunks(scratch.len()) {
            let actual = &mut scratch[..expected.len()];
            match tail.read_exact(actual) {
                Ok(()) if actual == expected => {}
                Ok(()) => return Ok(TailImage::Divergent),
                Err(error) if error.kind() == std::io::ErrorKind::UnexpectedEof => {
                    return Ok(TailImage::Divergent);
                }
                Err(error) => return Err(error.into()),
            }
        }
        if tail.read(&mut scratch[..1])? != 0 {
            return Ok(TailImage::Divergent);
        }
        Ok(match suffix_bytes {
            0 => TailImage::Absent,
            length if length == self.batch.len() => TailImage::Complete,
            bytes => TailImage::Partial { bytes },
        })
    }
}

impl AgentTranscriptStore {
    /// Select once at installation, never as a fallback after an attempted
    /// write. The probe is a private disposable inode, not a user row.
    pub fn with_recorded_presentation(mut self) -> Result<Self> {
        self.ensure_store_dir()?;
        let stage = crate::active_metadata::Stage::create(&self.root)?;
        match ensure_tail_generation(&stage.file) {
            Ok(generation) if tail_generation(&stage.file)? == Some(generation) => {
                self.presentation_root = Some(ensure_tail_generation(&File::open(&self.root)?)?);
                self.recorded_presentation = true;
            }
            Err(error) if error.io_kind() == Some(std::io::ErrorKind::Unsupported) => (),
            Err(error) => return Err(error),
            _ => return Err(head::changed()),
        }
        Ok(self)
    }

    pub(super) fn check_presentation_root(&self) -> Result<()> {
        if let Some(expected) = self.presentation_root
            && tail_generation(&File::open(&self.root)?)? != Some(expected)
        {
            return Err(head::changed());
        }
        Ok(())
    }

    /// Explicit cold migration for a selected live conversation, never a
    /// fallback for an issued batch.
    pub fn prepare_recorded_presentation(&self, cid: &str) -> Result<()> {
        if !self.recorded_presentation {
            return Ok(());
        }
        let _lease = self.acquire_conversation_lock_without_recovery(cid)?;
        self.check_public_presentation_append_locked(cid)?;
        self.prepare_legacy_presentation_locked(cid)
    }

    /// Pure batch key used by actor and worker. Special receipt owners never
    /// borrow an ordinary batch's recovery evidence.
    pub fn records_presentation_batch(&self, entries: &[AgentPresentationEntry]) -> bool {
        self.recorded_presentation && entries.iter().all(Self::ordinary_index_settlement_row)
    }

    /// Reserve the worst-case sequence width before making a row visible.
    /// Escaping, wrap expansion and the delimiter are part of the charge.
    pub fn presentation_record_charge(&self, entry: &AgentPresentationEntry) -> Result<usize> {
        if !self.records_presentation_batch(std::slice::from_ref(entry)) {
            return Ok(0);
        }
        let mut normalized = entry.normalize_recorded_append(MAX_ENCODED_ROW_BYTES)?;
        normalized.sequence = u64::MAX;
        normalized.validate()?;
        let bytes = normalized.encode()?.len();
        if bytes > MAX_ENCODED_ROW_BYTES {
            return Err(TranscriptStoreError::invalid_args(
                "presentation row exceeds recorded capacity before installation",
            ));
        }
        Ok(bytes + 1)
    }

    /// A recorded append cannot supersede another physical history owner.
    pub(super) fn check_recorded_presentation_owners(&self, conversation_id: &str) -> Result<()> {
        if self.fork_target_recovery_artifacts_exist(conversation_id)?
            || path_present(&self.presentation_compaction_witness_path_for(conversation_id)?)?
            || path_present(&self.presentation_retiring_path_for(conversation_id)?)?
        {
            return Err(TranscriptStoreError::conflict(
                "presentation append has another lifecycle or compaction owner",
            ));
        }
        Ok(())
    }

    /// Bound the prefix before decoding it and keep its original descriptor
    /// pinned through selection of the append descriptor.
    pub(super) fn observe_recorded_presentation_prefix(
        path: &Path,
        conversation_id: &str,
        tail_bound: u64,
    ) -> Result<PresentationPrefixObservation> {
        let mut digest = Sha256::new();
        let file = match Self::open_checked_presentation_tail(path, OpenOptions::new().read(true)) {
            Ok(file) => file,
            Err(error) if error.io_kind() == Some(std::io::ErrorKind::NotFound) => {
                return Ok(PresentationPrefixObservation {
                    sequence: 0,
                    digest: digest.finalize().into(),
                    length: 0,
                    tail: None,
                });
            }
            Err(error) => return Err(error),
        };
        let length = file.metadata()?.len();
        if length > tail_bound {
            return Err(TranscriptStoreError::conflict(
                "presentation append prefix exceeds the recovery bound",
            ));
        }
        let mut prefix = BufReader::new((&file).take(length));
        let sequence = recovery_prefix_frontier(&mut prefix, conversation_id, Some(&mut digest))?;
        if prefix.get_ref().limit() != 0 || file.metadata()?.len() != length {
            return Err(TranscriptStoreError::conflict(
                "presentation append prefix length changed during qualification",
            ));
        }
        Ok(PresentationPrefixObservation {
            sequence,
            digest: digest.finalize().into(),
            length,
            tail: Some(file),
        })
    }

    /// Publish exact bytes already assigned by the writer. The caller must
    /// hold the conversation lease and have qualified the bounded prefix.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn publish_presentation_append_record(
        &self,
        conversation_id: &str,
        tail: &File,
        tail_offset: u64,
        prefix_digest: [u8; 32],
        frontier: u64,
        batch: &[u8],
        version: u8,
    ) -> Result<PublishedRecord> {
        if tail_offset > MAX_BATCH_BYTES as u64
            || tail_offset.checked_add(batch.len() as u64).is_none()
        {
            return Err(TranscriptStoreError::conflict(
                "presentation append prefix exceeds the recovery bound",
            ));
        }
        let directory = self.session_dir_for(conversation_id)?;
        let head = Head::read(&directory, conversation_id)?.ok_or_else(head::changed)?;
        head.check_tail(tail)?;
        if head.sequence != frontier
            || head.tail_bytes != tail_offset
            || head.tail_hash != prefix_digest
        {
            return Err(head::changed());
        }
        let compressed_prefix = Some(head.binding(conversation_id));
        if head.bytes != 0
            && self.read_bounded_presentation_index(conversation_id)? != Some((frontier, true))
        {
            return Err(TranscriptStoreError::conflict(
                "recorded append requires a qualified index at the compressed history frontier",
            ));
        }
        let path = self.presentation_path_for(conversation_id)?;
        Self::check_selected_presentation_tail(&path, tail)?;
        if tail.metadata()?.len() != tail_offset {
            return Err(TranscriptStoreError::conflict(
                "presentation append tail length changed",
            ));
        }
        let generation = ensure_tail_generation(tail)?;
        let header = Header {
            version,
            conversation_id: conversation_id.to_owned(),
            generation,
            prior_frontier: frontier,
            tail_offset,
            prefix_digest,
            compressed_prefix,
            batch_digest: Sha256::digest(batch).into(),
            batch_bytes: batch.len(),
        };
        AppendRecord::validate_batch(&header, batch)?;
        PublishedRecord::publish_image(
            &self.root,
            &directory,
            &header,
            batch,
            self.presentation_attempt
                .as_ref()
                .map(|attempt| (attempt, tail)),
        )
    }

    /// Models interruption after record publication, leaving only the first
    /// byte of the assigned row on the original tail for a startup fixture.
    #[cfg(any(test, feature = "test-support"))]
    pub fn stage_torn_presentation_append_for_tests(
        &self,
        row: &AgentPresentationEntry,
    ) -> Result<()> {
        let cid = &row.conversation_id;
        let _lease = self.acquire_conversation_lock_without_recovery(cid)?;
        self.check_public_presentation_append_locked(cid)?;
        let directory = self.ensure_session_dir(cid)?;
        let path = self.presentation_path_for(cid)?;
        let prefix = Self::observe_presentation_prefix(&path, cid)?;
        let frontier = self.presentation_sequence_with_tail(cid, prefix.sequence)?;
        let compressed_prefix =
            observe_compressed_prefix(&self.presentation_compressed_path_for(cid)?)?;
        if compressed_prefix.is_some()
            && self.read_presentation_index(cid)? != Some((frontier, true))
        {
            return Err(TranscriptStoreError::conflict(
                "recorded append requires a qualified index at the compressed history frontier",
            ));
        }
        let mut tail = Self::open_presentation_tail_for_append(&path)?;
        let mut row = row.normalized_for_agent_log_wrap();
        row.sequence = Self::presentation_sequence_successor(frontier)?;
        let mut batch = row.encode()?.into_bytes();
        batch.push(b'\n');
        let generation = ensure_tail_generation(&tail)?;
        let header = Header {
            version: VERSION,
            conversation_id: cid.clone(),
            generation,
            prior_frontier: frontier,
            tail_offset: prefix.length,
            prefix_digest: prefix.digest,
            compressed_prefix,
            batch_digest: Sha256::digest(&batch).into(),
            batch_bytes: batch.len(),
        };
        AppendRecord::validate_batch(&header, &batch)?;
        let _published =
            PublishedRecord::publish_image(&self.root, &directory, &header, &batch, None)?;
        tail.write_all(&batch[..1])?;
        tail.sync_all()?;
        Ok(())
    }

    /// Settles one existing ordinary append record on its original active
    /// cleartext tail. Returns false if no record exists. A conflict retains
    /// the record; a successful repair does not acknowledge any runtime attempt.
    /// This operation does not run compaction or recover provider/action work.
    pub fn recover_pending_presentation_append(&self, conversation_id: &str) -> Result<bool> {
        self.recover_presentation_append(conversation_id, false, None)?
    }

    /// Settles only the exact published batch from the original live writer.
    /// An absent record is not an acknowledgment. The caller must separately
    /// correlate a positive result to its original runtime attempts.
    pub fn settle_recorded_presentation(
        &self,
        pending: &PendingRecordedPresentation,
        entries: &[AgentPresentationEntry],
    ) -> Result<bool> {
        self.recover_presentation_append(
            &pending.0.record.header.conversation_id,
            true,
            Some((&pending.0, entries)),
        )?
    }

    /// Runs ordinary startup repair, returning a local evidence refusal separately
    /// from lease, routing, I/O, and publication errors that must stop startup.
    pub fn recover_pending_presentation_append_for_startup(
        &self,
        conversation_id: &str,
    ) -> Result<Option<TranscriptStoreError>> {
        match self.recover_presentation_append(conversation_id, true, None)? {
            Err(error) => Ok(Some(error)),
            Ok(_) => Ok(self.prepare_recorded_presentation(conversation_id).err()),
        }
    }

    fn recover_presentation_append(
        &self,
        conversation_id: &str,
        startup: bool,
        live: Option<(&PendingRecordedPresentationInner, &[AgentPresentationEntry])>,
    ) -> Result<Result<bool>> {
        use std::io::{Seek, SeekFrom};

        let _lease = self.acquire_conversation_lock_without_recovery(conversation_id)?;
        if startup && self.startup_refusal_is_retained(conversation_id)? {
            return Ok(Err(TranscriptStoreError::conflict(
                "conversation startup recovery was refused; repair the saved source and clear its startup refusal before resuming",
            )));
        }
        let directory = self.session_dir_for(conversation_id)?;
        let pending_path = directory.join("presentation-append.pending");
        if !path_present(&pending_path)? {
            if let Some((original, entries)) = live {
                // Absence alone proves nothing. A detached physical writer
                // may have retired its exact record before losing the ACK.
                if !original.captured {
                    return Ok(Ok(false));
                }
                let path = self.presentation_path_for(conversation_id)?;
                check_directory_selection(&directory, &original.record.directory)?;
                Self::check_selected_presentation_tail(&path, &original.tail)?;
                self.check_recorded_presentation_owners(conversation_id)?;
                let mut source = &original.record.file;
                source.rewind()?;
                let record = AppendRecord::read(
                    BufReader::new(source),
                    conversation_id,
                    original.record.header.generation,
                )?;
                let Some(head) = Head::read(&directory, conversation_id)? else {
                    return Ok(Ok(false));
                };
                if record.header != original.record.header
                    || !record.matches_retained_entries(entries)?
                    || head.sequence != record.last.sequence
                    || self.read_bounded_presentation_index(conversation_id)?
                        != Some((head.sequence, true))
                {
                    return Ok(Ok(false));
                }
                Head::prior(&directory, &record, &original.tail)?;
                let mut input = &original.tail;
                input.rewind()?;
                if record.observe_tail(input, head.tail_bytes)? != TailImage::Complete {
                    return Ok(Ok(false));
                }
                original.record.directory.sync_all()?;
                Self::check_selected_presentation_tail(&path, &original.tail)?;
                return Ok(Ok(true));
            }
            if live.is_none() && Head::read(&directory, conversation_id)?.is_some() {
                if self.fork_target_recovery_artifacts_exist(conversation_id)?
                    || path_present(&self.presentation_retiring_path_for(conversation_id)?)?
                {
                    return Ok(Err(head::changed()));
                }
                if path_present(&self.presentation_compaction_witness_path_for(conversation_id)?)? {
                    if self
                        .read_presentation_compaction_witness(conversation_id)?
                        .is_none()
                    {
                        return Ok(Err(head::changed()));
                    }
                    self.recover_presentation_compaction(conversation_id)?;
                }
                if let Err(error) = Head::verify_active(&directory, conversation_id, None) {
                    return Ok(Err(error));
                }
            }
            return Ok(Ok(false));
        }
        if self.fork_target_recovery_artifacts_exist(conversation_id)?
            || path_present(&self.presentation_compaction_witness_path_for(conversation_id)?)?
            || path_present(&self.presentation_retiring_path_for(conversation_id)?)?
        {
            return Ok(Err(TranscriptStoreError::conflict(
                "presentation append recovery has another lifecycle or compaction owner",
            )));
        }
        let path = self.presentation_path_for(conversation_id)?;
        // An exact partial record may end inside a row. Do not use the normal
        // append opener, which correctly requires complete framing. Only absence
        // of this already-routed tail (not of some other input) is local here.
        let mut tail = match Self::open_checked_presentation_tail(
            &path,
            OpenOptions::new().read(true).append(true),
        ) {
            Ok(tail) => tail,
            Err(error)
                if error.kind() == TranscriptStoreErrorKind::Conflict
                    || error.io_kind() == Some(std::io::ErrorKind::NotFound) =>
            {
                return Ok(Err(error));
            }
            Err(error) => return Err(error),
        };
        let prepared = (|| {
            let (published, record) = PublishedRecord::reopen(&directory, conversation_id, &tail)?;
            if let Some((original, entries)) = live {
                if published.path != original.record.path || record.header != original.record.header
                {
                    return Err(TranscriptStoreError::conflict(
                        "presentation recovery record does not match the live writer",
                    ));
                }
                check_directory_selection(&directory, &original.record.directory)?;
                Self::check_selected_presentation_tail(&published.path, &original.record.file)?;
                Self::check_selected_presentation_tail(&path, &original.tail)?;
                if !record.matches_retained_entries(entries)? {
                    return Err(TranscriptStoreError::conflict(
                        "presentation recovery rows do not match the live writer",
                    ));
                }
            }
            let length = tail.metadata()?.len();
            if record.header.tail_offset > MAX_BATCH_BYTES as u64 {
                return Err(TranscriptStoreError::conflict(
                    "presentation recovery prefix exceeds the cleartext bound",
                ));
            }
            let written = match record.observe_tail(&mut tail, length)? {
                TailImage::Absent => 0,
                TailImage::Partial { bytes } => bytes,
                TailImage::Complete => record.batch.len(),
                TailImage::Divergent => {
                    return Err(TranscriptStoreError::conflict(
                        "presentation recovery tail differs from the original append record",
                    ));
                }
            };
            tail.seek(SeekFrom::Start(0))?;
            let mut prefix = BufReader::new((&tail).take(record.header.tail_offset));
            let prefix_sequence = recovery_prefix_frontier(&mut prefix, conversation_id, None)?;
            if prefix.get_ref().limit() != 0 {
                return Err(TranscriptStoreError::conflict(
                    "presentation recovery prefix shortened during verification",
                ));
            }
            Ok((published, record, length, written, prefix_sequence))
        })();
        let (published, record, length, written, prefix_sequence) = match prepared {
            Ok(prepared) => prepared,
            Err(error)
                if matches!(
                    error.kind(),
                    TranscriptStoreErrorKind::Conflict
                        | TranscriptStoreErrorKind::InvalidArgs
                        | TranscriptStoreErrorKind::InvalidState
                ) || error.io_kind() == Some(std::io::ErrorKind::InvalidData) =>
            {
                return Ok(Err(error));
            }
            Err(error) => return Err(error),
        };
        let compressed_path = self.presentation_compressed_path_for(conversation_id)?;
        let prior_head = if record.header.version >= 2 {
            match Head::prior(&directory, &record, &tail) {
                Ok(head) => Some(head),
                Err(error) => return Ok(Err(error)),
            }
        } else {
            if Head::read(&directory, conversation_id)?.is_some() {
                return Ok(Err(head::changed()));
            }
            None
        };
        let compressed = if let Some(head) = &prior_head {
            Some(head.binding(conversation_id))
        } else {
            match observe_compressed_prefix(&compressed_path) {
                Ok(compressed) => compressed,
                Err(error) if error.kind() == TranscriptStoreErrorKind::Conflict => {
                    return Ok(Err(error));
                }
                Err(error) => return Err(error),
            }
        };
        if compressed != record.header.compressed_prefix {
            return Ok(Err(TranscriptStoreError::conflict(
                "presentation recovery compressed history differs from the original append record",
            )));
        }
        let indexed = self.read_bounded_presentation_index(conversation_id)?;
        let index = indexed.map_or(0, |(sequence, _)| sequence);
        let prior = record.header.prior_frontier;
        let already_indexed = written == record.batch.len() && index == record.last.sequence;
        // A cleartext row can mask a regressed index in the effective frontier.
        // When a compressed prefix exists, qualify the index independently.
        if compressed.as_ref().is_some_and(|p| p.bytes != 0)
            && indexed != Some((prior, true))
            && !(already_indexed && indexed == Some((record.last.sequence, true)))
        {
            return Ok(Err(TranscriptStoreError::conflict(
                "presentation recovery qualified index differs from the original compressed history frontier",
            )));
        }
        if prefix_sequence > prior || (!already_indexed && index.max(prefix_sequence) != prior) {
            return Ok(Err(TranscriptStoreError::conflict(
                "presentation recovery frontier differs from the original append record",
            )));
        }
        let catalog = super::catalog::record_for_mutation(self, conversation_id)?;
        if catalog
            .as_ref()
            .is_some_and(|row| row.session.archived_at_unix_seconds.is_some())
        {
            return Ok(Err(TranscriptStoreError::conflict(
                "presentation recovery destination is archived",
            )));
        }
        Self::check_selected_presentation_tail(&path, &tail)?;
        if tail.metadata()?.len() != length {
            return Err(TranscriptStoreError::conflict(
                "presentation recovery tail length changed",
            ));
        }
        sync_record_publication(&self.root, &published.directory)?;
        if written < record.batch.len() {
            tail.write_all(&record.batch[written..])?;
        }
        tail.sync_all()?;
        Self::check_selected_presentation_tail(&path, &tail)?;
        if tail.metadata()?.len() != record.header.tail_offset + record.batch.len() as u64 {
            return Err(TranscriptStoreError::conflict(
                "presentation recovery tail length changed",
            ));
        }
        self.write_presentation_index(conversation_id, record.last.sequence)?;
        self.publish_presentation_catalog(&record.last, catalog)?;
        Self::check_selected_presentation_tail(&path, &tail)?;
        if prior_head.is_some() {
            published.commit_head(&tail, record.last.sequence)?;
        }
        published.retire()?;
        Ok(Ok(true))
    }
}

/// Limit allocation before reading each line and avoid display normalization.
fn recovery_prefix_frontier(
    mut prefix: impl BufRead,
    conversation_id: &str,
    mut digest: Option<&mut Sha256>,
) -> Result<u64> {
    let mut line = String::new();
    let mut frontier = 0;
    loop {
        line.clear();
        if (&mut prefix)
            .take(MAX_ENCODED_ROW_BYTES as u64 + 1)
            .read_line(&mut line)?
            == 0
        {
            return Ok(frontier);
        }
        let row = line.strip_suffix('\n').ok_or_else(|| {
            TranscriptStoreError::conflict(
                "presentation recovery prefix row is unterminated or exceeds encoded size bound",
            )
        })?;
        if let Some(digest) = digest.as_deref_mut() {
            digest.update(line.as_bytes());
        }
        if row.trim().is_empty() {
            continue;
        }
        let entry =
            AgentPresentationEntry::decode_append_recovery_prefix_row(row.trim_end_matches('\r'))?;
        if entry.conversation_id != conversation_id {
            return Err(TranscriptStoreError::conflict(
                "presentation recovery prefix has foreign rows",
            ));
        }
        frontier = frontier.max(entry.sequence);
    }
}

/// Hash only the settled compressed bytes; never decompress to qualify an
/// append. This storage observation bound is separate from runtime admission.
fn observe_compressed_prefix(path: &Path) -> Result<Option<CompressedPrefix>> {
    let mut file = match AgentTranscriptStore::open_checked_presentation_tail(
        path,
        OpenOptions::new().read(true),
    ) {
        Ok(file) => file,
        Err(error) if error.io_kind() == Some(std::io::ErrorKind::NotFound) => return Ok(None),
        Err(error) => return Err(error),
    };
    let bytes = file.metadata()?.len();
    if bytes > MAX_BATCH_BYTES as u64 {
        return Err(TranscriptStoreError::conflict(
            "presentation recovery compressed history exceeds the observation bound",
        ));
    }
    let mut remaining = bytes;
    let mut digest = Sha256::new();
    let mut scratch = [0; 8192];
    while remaining != 0 {
        let count = remaining.min(scratch.len() as u64) as usize;
        file.read_exact(&mut scratch[..count])?;
        digest.update(&scratch[..count]);
        remaining -= count as u64;
    }
    AgentTranscriptStore::check_selected_presentation_tail(path, &file)?;
    if file.metadata()?.len() != bytes {
        return Err(TranscriptStoreError::conflict(
            "presentation recovery compressed history length changed",
        ));
    }
    Ok(Some(CompressedPrefix {
        bytes,
        digest: digest.finalize().into(),
    }))
}

fn path_present(path: &Path) -> Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error.into()),
    }
}
