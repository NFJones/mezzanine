//! Session-isolated active binding checkpoints and conservative legacy import.
//!
//! Older daemons rewrite a shared TSV through a fixed temporary inode without
//! an index lock. New daemons never write that file or its temporary pathname:
//! each Mezzanine session owns a versioned checkpoint under a private namespace.
//! A bounded advisory lock serializes cooperating writers of that checkpoint;
//! exclusive staging prevents inode sharing even across different sessions.
//! Conversation checkpoint locks are acquired before this lock, never inside it.
//!
//! Legacy import validates a stable observed snapshot and leaves the source
//! untouched. Only one terminal standalone bracket after fully valid records is
//! recoverable, after an exact private backup is durable. All other corruption
//! remains an explicit error. Once a scoped checkpoint exists (even empty), it
//! is authoritative and later old-daemon writes cannot replace its bindings.

use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use mez_agent::transcript::AgentSessionMetadata;
use rustix::fs::{FlockOperation, OFlags, flock};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::AgentTranscriptStore;
use super::encoding::{decode_agent_session_metadata, encode_agent_session_metadata};
use crate::error::{Result, TranscriptStoreError, TranscriptStoreErrorKind};

const DIRECTORY: &str = ".active-agent-session-metadata-v1";
const VERSION: u64 = 1;
// Same row framing, but a durable writer ceiling. A reader that does not
// understand this policy must refuse replacement rather than drop the bound.
const NATIVE_VERSION: u64 = 2;
const NATIVE_MAX_BYTES: u64 = 256 * 1024;
const MAX_BYTES: u64 = 64 * 1024 * 1024;
const LOCK_TIMEOUT: Duration = Duration::from_secs(2);
static NEXT_STAGE: AtomicU64 = AtomicU64::new(0);

/// Acquires an owned private file lock with a finite wait. The global ordering
/// is sorted conversation locks, session checkpoint lock, then backup lock.
fn lock_active_metadata_file(path: &Path) -> Result<File> {
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags((OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC).bits() as i32)
        .open(path)?;
    let owned = file.metadata()?;
    if !owned.is_file()
        || owned.nlink() != 1
        || owned.uid() != rustix::process::geteuid().as_raw()
        || owned.mode() & 0o077 != 0
    {
        return Err(TranscriptStoreError::invalid_state(
            "active metadata lock must be an owned private single-link file",
        ));
    }
    let start = Instant::now();
    loop {
        match flock(&file, FlockOperation::NonBlockingLockExclusive) {
            Ok(()) => break,
            Err(error)
                if error == rustix::io::Errno::WOULDBLOCK && start.elapsed() < LOCK_TIMEOUT =>
            {
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(error) if error == rustix::io::Errno::WOULDBLOCK => {
                return Err(TranscriptStoreError::invalid_state(
                    "active metadata lock timed out; another writer still owns the checkpoint or backup",
                ));
            }
            Err(error) => return Err(std::io::Error::from(error).into()),
        }
    }
    let current = fs::symlink_metadata(path)?;
    if owned.dev() != current.dev() || owned.ino() != current.ino() || !current.is_file() {
        return Err(TranscriptStoreError::conflict(
            "active metadata lock pathname changed before ownership",
        ));
    }
    Ok(file)
}

/// Durable provenance for a narrowly recovered legacy fragment.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct LegacyRecovery {
    digest: String,
    line: usize,
}

/// Versioned session checkpoint containing existing validated TSV row contracts.
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Checkpoint {
    version: u64,
    mezzanine_session_id: String,
    rows: Vec<String>,
    legacy_recovery: Option<LegacyRecovery>,
}

/// Whether a failed publication has crossed the authoritative rename boundary.
/// Compound sidecar checkpoints must not roll back captures after publication.
pub(super) struct PublicationFailure {
    pub(super) error: TranscriptStoreError,
    pub(super) published: bool,
}

impl PublicationFailure {
    /// Preserves authoritative-rename uncertainty at public import/save boundaries.
    fn into_error(self) -> TranscriptStoreError {
        if self.published {
            TranscriptStoreError::new(
                self.error.kind(),
                format!(
                    "active binding checkpoint published but durability is uncertain: {}",
                    self.error,
                ),
            )
        } else {
            self.error
        }
    }
}

/// Rejects empty identifiers before deriving private namespace paths.
fn validate_session_id(id: &str) -> Result<()> {
    if id.trim().is_empty() {
        return Err(TranscriptStoreError::invalid_args(
            "mezzanine session id must not be empty",
        ));
    }
    Ok(())
}

/// Domain-separated, path-safe session namespace; original ids remain in data.
fn session_key(id: &str) -> String {
    let mut digest = Sha256::new();
    digest.update(b"mez-active-session-checkpoint-v1\0");
    digest.update(id.as_bytes());
    digest
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// Canonical lowercase content digest for preserved legacy bytes.
fn source_digest(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// Reads a finite, regular, single-link file without following symlinks or
/// blocking on special nodes. Detects observed mutation/path replacement.
fn read_snapshot(path: &Path) -> Result<Option<Vec<u8>>> {
    read_snapshot_with_links(path, false)
}

/// Backup digests also admit an extra staging link left by a crashed publisher.
/// These are immutable audit bytes, checked against the expected digest, not
/// writable checkpoint or lock ownership. No orphaned path is deleted blindly.
fn read_snapshot_with_links(path: &Path, backup: bool) -> Result<Option<Vec<u8>>> {
    read_snapshot_bounded(path, backup, MAX_BYTES)
}

/// Refusal authority uses only owned private files; regularity, links and
/// observed source stability are checked by the bounded snapshot reader.
pub(super) fn read_private_recovery_snapshot(
    path: &Path,
    backup: bool,
    limit: u64,
) -> Result<Option<Vec<u8>>> {
    match fs::symlink_metadata(path) {
        Ok(metadata)
            if metadata.is_file()
                && metadata.uid() == rustix::process::geteuid().as_raw()
                && metadata.mode() & 0o077 == 0 => {}
        Ok(_) => {
            return Err(TranscriptStoreError::conflict(
                "recovery evidence is not an owned private file",
            ));
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    }
    read_snapshot_bounded(path, backup, limit)
}

/// A stricter reader supports native startup without enlarging its input budget.
fn read_snapshot_bounded(path: &Path, backup: bool, limit: u64) -> Result<Option<Vec<u8>>> {
    let mut options = OpenOptions::new();
    options
        .read(true)
        .custom_flags((OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC).bits() as i32);
    let mut file = match options.open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    let before = file.metadata()?;
    if !before.is_file() || (!backup && before.nlink() != 1) || before.len() > limit {
        return Err(TranscriptStoreError::invalid_state(format!(
            "active metadata {} is not a bounded regular single-link file",
            path.display()
        )));
    }
    let mut bytes = Vec::new();
    (&mut file).take(limit + 1).read_to_end(&mut bytes)?;
    let after = file.metadata()?;
    let current = fs::symlink_metadata(path)?;
    let revision = |metadata: &fs::Metadata| {
        (
            metadata.dev(),
            metadata.ino(),
            metadata.len(),
            metadata.mtime(),
            metadata.mtime_nsec(),
            metadata.ctime(),
            metadata.ctime_nsec(),
        )
    };
    if bytes.len() as u64 > limit
        || revision(&before) != revision(&after)
        || revision(&after) != revision(&current)
        || !current.is_file()
    {
        return Err(TranscriptStoreError::conflict(format!(
            "active metadata {} changed during snapshot capture; retry after the writer settles",
            path.display()
        )));
    }
    Ok(Some(bytes))
}

/// Actual private checkpoint observation retained through native qualification.
/// Fields are private so saved metadata cannot manufacture this source owner.
pub struct NativeMetadataOrigin {
    store: AgentTranscriptStore,
    session: String,
    digest: [u8; 32],
    bytes: usize,
    native_writer: bool,
    native_bindings: Vec<(String, String, [u8; 16])>,
}

/// Keeps cooperating metadata writers out through the first registration write.
/// Do not acquire conversation locks or re-enter the metadata store while held.
#[must_use]
pub struct NativeRegistrationGuard {
    _lock: File,
}

impl NativeMetadataOrigin {
    /// Checkpoint owner, validated at capture against every decoded row.
    pub fn session_id(&self) -> &str {
        &self.session
    }

    /// Finite inert (pane, conversation, incarnation) observations from this
    /// exact bounded checkpoint. They cannot on their own restore live identity.
    pub fn native_bindings(&self) -> impl Iterator<Item = (&str, &str, [u8; 16])> + '_ {
        self.native_bindings
            .iter()
            .map(|(pane, conversation, epoch)| (pane.as_str(), conversation.as_str(), *epoch))
    }

    /// Charges retained startup projections without retaining another file copy.
    pub fn metadata_bytes(&self) -> usize {
        self.bytes.saturating_mul(8).saturating_add(4096)
    }
    /// Rechecks the same private source. Missing/changed bytes never become an
    /// empty replacement, a legacy import, or current native restore authority.
    pub fn revalidate(&self) -> Result<()> {
        let _lock = self.store.lock_agent_session_metadata(&self.session)?;
        self.revalidate_locked(&self.store, &self.session)
    }

    /// Registration requires a source already subject to the restart ceiling.
    /// Unpromoted originals are readable only for startup qualification here.
    pub fn lock_for_registration(&self) -> Result<NativeRegistrationGuard> {
        if !self.native_writer {
            return Err(TranscriptStoreError::conflict(
                "native metadata writer policy not established",
            ));
        }
        let lock = self.store.lock_agent_session_metadata(&self.session)?;
        self.revalidate_locked(&self.store, &self.session)?;
        Ok(NativeRegistrationGuard { _lock: lock })
    }

    /// Rechecks under the compound writer's already-owned session lock.
    pub(super) fn revalidate_locked(&self, store: &AgentTranscriptStore, id: &str) -> Result<()> {
        if store.root != self.store.root || id != self.session {
            return Err(TranscriptStoreError::conflict(
                "native metadata publication owner changed",
            ));
        }
        let bytes = read_snapshot_bounded(
            &self
                .store
                .agent_session_metadata_checkpoint_file(&self.session),
            false,
            NATIVE_MAX_BYTES,
        )?
        .ok_or_else(|| {
            TranscriptStoreError::invalid_state("native metadata original is missing")
        })?;
        if <[u8; 32]>::from(Sha256::digest(&bytes)) != self.digest {
            return Err(TranscriptStoreError::conflict(
                "native metadata original changed during startup",
            ));
        }
        Ok(())
    }
}

impl AgentTranscriptStore {
    /// Creates the empty private session source before fresh custody activation.
    /// Existing current or legacy conversation bindings are preserved and refuse
    /// fresh setup; only an absent/empty source can initialize under this lock.
    pub fn initialize_native_session_metadata(&self, id: &str) -> Result<()> {
        let _lock = self.lock_agent_session_metadata(id)?;
        let mut checkpoint =
            match read_checkpoint(&self.agent_session_metadata_checkpoint_file(id), id)? {
                Some(checkpoint) => checkpoint,
                None => self.legacy_checkpoint(id)?,
            };
        if !checkpoint_records(
            &self.agent_session_metadata_checkpoint_file(id),
            &checkpoint,
            id,
        )?
        .is_empty()
        {
            return Err(TranscriptStoreError::conflict(
                "fresh native custody cannot replace active private bindings",
            ));
        }
        checkpoint.version = NATIVE_VERSION;
        self.publish_active_metadata(id, &checkpoint)
            .map_err(PublicationFailure::into_error)?;
        Ok(())
    }

    /// Reads an existing, bounded original active checkpoint for trusted native
    /// startup. No legacy import or empty checkpoint creation can qualify it.
    pub fn capture_native_session_metadata(
        &self,
        id: &str,
    ) -> Result<(NativeMetadataOrigin, Vec<AgentSessionMetadata>)> {
        validate_session_id(id)?;
        let _lock = self.lock_agent_session_metadata(id)?;
        let path = self.agent_session_metadata_checkpoint_file(id);
        let bytes = read_snapshot_bounded(&path, false, NATIVE_MAX_BYTES)?.ok_or_else(|| {
            TranscriptStoreError::invalid_state("native metadata original is missing")
        })?;
        let checkpoint: Checkpoint = serde_json::from_slice(&bytes).map_err(|_| {
            TranscriptStoreError::invalid_state("native metadata checkpoint framing")
        })?;
        let records = checkpoint_records(&path, &checkpoint, id)?;
        let native_bindings = records
            .iter()
            .filter_map(|record| {
                record.native_message_incarnation.map(|epoch| {
                    (
                        record.pane_id.clone(),
                        record.conversation_id.clone(),
                        epoch,
                    )
                })
            })
            .collect();
        Ok((
            NativeMetadataOrigin {
                store: self.clone(),
                session: id.to_string(),
                digest: Sha256::digest(&bytes).into(),
                bytes: bytes.len(),
                native_writer: checkpoint.version == NATIVE_VERSION,
                native_bindings,
            },
            records,
        ))
    }

    /// Bounds a prospective native registration checkpoint before installing a
    /// live binding. Reads at most the native checkpoint budget, matches the
    /// existing recovery framing and does not mutate, lock or publish anything.
    /// The actual writer still revalidates and publishes under its session lock.
    pub fn preflight_native_session_metadata(
        &self,
        id: &str,
        records: &[AgentSessionMetadata],
    ) -> Result<()> {
        validate_session_id(id)?;
        for record in records {
            record.validate()?;
            if record.mezzanine_session_id != id {
                return Err(TranscriptStoreError::invalid_args(
                    "agent session metadata belongs to a different Mezzanine session",
                ));
            }
        }
        let path = self.agent_session_metadata_checkpoint_file(id);
        let legacy_recovery = read_checkpoint_bounded(&path, id, NATIVE_MAX_BYTES)?
            .and_then(|previous| previous.legacy_recovery);
        let checkpoint = Checkpoint {
            version: NATIVE_VERSION,
            mezzanine_session_id: id.to_string(),
            rows: records
                .iter()
                .map(encode_agent_session_metadata)
                .collect::<Result<Vec<_>>>()?,
            legacy_recovery,
        };
        let bytes = serde_json::to_vec(&checkpoint).map_err(|_| {
            TranscriptStoreError::invalid_state("active metadata checkpoint encoding failed")
        })?;
        if bytes.len() as u64 > NATIVE_MAX_BYTES {
            return Err(TranscriptStoreError::invalid_args(
                "native active metadata candidate exceeds its finite size bound",
            ));
        }
        Ok(())
    }
}

/// Produces content-free row diagnostics, never the rejected field values.
fn row_error(
    path: &Path,
    line: usize,
    row: &str,
    kind: TranscriptStoreErrorKind,
) -> TranscriptStoreError {
    let marker = row.split('\t').next().unwrap_or_default();
    let version = marker
        .strip_prefix("mez-agent-session-metadata/")
        .and_then(|value| value.parse::<u64>().ok())
        .map_or_else(|| "unrecognized".to_string(), |version| version.to_string());
    TranscriptStoreError::new(
        kind,
        format!(
            "active metadata {} line {line}: invalid record (version={version}, fields={}); source was not modified",
            path.display(),
            row.split('\t').count(),
        ),
    )
}

/// Parses existing row versions while binding every row to its checkpoint owner.
fn decode_legacy_bindings(
    path: &Path,
    bytes: &[u8],
) -> Result<(Vec<AgentSessionMetadata>, Option<usize>)> {
    let text = std::str::from_utf8(bytes).map_err(|_| {
        TranscriptStoreError::invalid_args(format!(
            "active metadata {} is not UTF-8; source was not modified",
            path.display()
        ))
    })?;
    let mut rows = text
        .lines()
        .enumerate()
        .filter(|(_, row)| !row.trim().is_empty())
        .peekable();
    let mut records = Vec::new();
    while let Some((index, row)) = rows.next() {
        match decode_agent_session_metadata(row) {
            Ok(record) => records.push(record),
            Err(_)
                if row == "]"
                    && rows.peek().is_none()
                    && !records.is_empty()
                    && bytes.ends_with(b"]\n") =>
            {
                return Ok((records, Some(index + 1)));
            }
            Err(error) => return Err(row_error(path, index + 1, row, error.kind())),
        }
    }
    Ok((records, None))
}

/// Parses existing row versions while binding every row to its checkpoint owner.
fn checkpoint_records(
    path: &Path,
    checkpoint: &Checkpoint,
    id: &str,
) -> Result<Vec<AgentSessionMetadata>> {
    if !matches!(checkpoint.version, VERSION | NATIVE_VERSION) {
        return Err(TranscriptStoreError::invalid_args(format!(
            "active metadata {}: unsupported checkpoint version={}",
            path.display(),
            checkpoint.version
        )));
    }
    if checkpoint.mezzanine_session_id != id {
        return Err(TranscriptStoreError::invalid_args(format!(
            "active metadata {} has mismatched session ownership",
            path.display()
        )));
    }
    checkpoint
        .rows
        .iter()
        .enumerate()
        .map(|(index, row)| {
            let record = decode_agent_session_metadata(row)
                .map_err(|error| row_error(path, index + 1, row, error.kind()))?;
            if record.mezzanine_session_id != id {
                return Err(TranscriptStoreError::conflict(format!(
                    "active metadata {} row {} belongs to a different session",
                    path.display(),
                    index + 1
                )));
            }
            Ok(record)
        })
        .collect()
}

/// Validates the complete decoded envelope and any preserved legacy provenance.
fn validate_checkpoint(path: &Path, checkpoint: &Checkpoint, id: &str) -> Result<()> {
    checkpoint_records(path, checkpoint, id)?;
    if let Some(recovery) = &checkpoint.legacy_recovery
        && (recovery.line == 0
            || recovery.digest.len() != 64
            || !recovery
                .digest
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte)))
    {
        return Err(TranscriptStoreError::invalid_args(format!(
            "active metadata {}: invalid legacy recovery provenance",
            path.display()
        )));
    }
    if let Some(recovery) = &checkpoint.legacy_recovery {
        let directory = path.parent().ok_or_else(|| {
            TranscriptStoreError::invalid_state("active metadata checkpoint has no parent")
        })?;
        let backup = directory.join(format!("legacy-{}.tsv", recovery.digest));
        let bytes = read_snapshot_with_links(&backup, true)?.ok_or_else(|| {
            TranscriptStoreError::invalid_state("active metadata legacy recovery backup is missing")
        })?;
        if source_digest(&bytes) != recovery.digest {
            return Err(TranscriptStoreError::conflict(
                "active metadata legacy recovery backup bytes changed",
            ));
        }
    }
    Ok(())
}

/// Decodes a bounded current envelope with the same recovery checks as writers.
fn read_checkpoint_bounded(path: &Path, id: &str, limit: u64) -> Result<Option<Checkpoint>> {
    let Some(bytes) = read_snapshot_bounded(path, false, limit)? else {
        return Ok(None);
    };
    let checkpoint: Checkpoint = serde_json::from_slice(&bytes).map_err(|error| {
        TranscriptStoreError::invalid_args(format!(
            "active metadata {}: malformed checkpoint envelope at JSON line {} column {}",
            path.display(),
            error.line(),
            error.column()
        ))
    })?;
    validate_checkpoint(path, &checkpoint, id)?;
    Ok(Some(checkpoint))
}

/// Decodes a current envelope without exposing JSON payloads in errors.
fn read_checkpoint(path: &Path, id: &str) -> Result<Option<Checkpoint>> {
    read_checkpoint_bounded(path, id, MAX_BYTES)
}

/// Transaction-owned staging inode, removed on prepublication error only.
pub(super) struct Stage {
    pub(super) path: PathBuf,
    pub(super) file: File,
}

impl Stage {
    /// Allocates a private exclusive inode; existing names are never truncated.
    pub(super) fn create(directory: &Path) -> Result<Self> {
        for _ in 0..32 {
            let sequence = NEXT_STAGE.fetch_add(1, Ordering::Relaxed);
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos();
            let path = directory.join(format!(".stage-{}-{nanos}-{sequence}", std::process::id()));
            let file = OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .custom_flags((OFlags::NOFOLLOW | OFlags::CLOEXEC).bits() as i32)
                .open(&path);
            match file {
                Ok(file) => return Ok(Self { path, file }),
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(error) => return Err(error.into()),
            }
        }
        Err(TranscriptStoreError::invalid_state(
            "active metadata staging name allocation exhausted",
        ))
    }
}

impl Drop for Stage {
    /// Cleans only the owned inode, never a colliding/replaced staging pathname.
    fn drop(&mut self) {
        if let (Ok(owned), Ok(current)) = (self.file.metadata(), fs::symlink_metadata(&self.path))
            && owned.dev() == current.dev()
            && owned.ino() == current.ino()
            && current.is_file()
        {
            let _ = fs::remove_file(&self.path);
        }
    }
}

impl AgentTranscriptStore {
    /// Injects one exact local I/O phase failure without global test coupling.
    #[cfg(any(test, feature = "test-support"))]
    pub fn fail_active_metadata_phase_for_tests(&self, phase: u8) {
        self.active_metadata_fault.store(phase, Ordering::SeqCst);
    }

    /// Consumes only the armed publication/recovery phase fault.
    #[cfg(any(test, feature = "test-support"))]
    pub(super) fn check_active_metadata_fault(&self, phase: u8) -> Result<()> {
        if self
            .active_metadata_fault
            .compare_exchange(phase, 0, Ordering::SeqCst, Ordering::SeqCst)
            .is_ok()
        {
            return Err(TranscriptStoreError::invalid_state(format!(
                "injected active metadata phase {phase} failure"
            )));
        }
        Ok(())
    }
    /// Path to the authoritative versioned checkpoint for one Mezzanine session.
    /// Derivation performs no I/O and grants no session/conversation authority.
    pub fn agent_session_metadata_checkpoint_file(&self, id: &str) -> PathBuf {
        self.root
            .join(DIRECTORY)
            .join(format!("{}.json", session_key(id)))
    }

    /// Creates the private namespace without changing legacy files or modes.
    fn prepare_active_metadata_directory(&self) -> Result<PathBuf> {
        self.ensure_store_dir()?;
        let directory = self.root.join(DIRECTORY);
        match fs::DirBuilder::new().mode(0o700).create(&directory) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error.into()),
        }
        let metadata = fs::symlink_metadata(&directory)?;
        if !metadata.is_dir()
            || metadata.uid() != rustix::process::geteuid().as_raw()
            || metadata.mode() & 0o077 != 0
        {
            return Err(TranscriptStoreError::invalid_state(
                "active metadata namespace must be an owned private directory",
            ));
        }
        // A failed creator or another process may have left an unsynced entry.
        // AlreadyExists is not proof that this namespace survived publication.
        #[cfg(any(test, feature = "test-support"))]
        self.check_active_metadata_fault(6)?;
        File::open(&self.root)?.sync_all()?;
        Ok(directory)
    }

    /// Owns one session's metadata mutation for at most a bounded lock wait.
    /// Callers holding conversation locks must acquire this lock afterward.
    pub(super) fn lock_agent_session_metadata(&self, id: &str) -> Result<File> {
        validate_session_id(id)?;
        let directory = self.prepare_active_metadata_directory()?;
        let path = directory.join(format!("{}.lock", session_key(id)));
        lock_active_metadata_file(&path)
    }

    /// Publishes a checked refusal state beside its previous generation. The
    /// atomic rename is the only transition that can release a refusal.
    pub(super) fn publish_startup_refusal_state(&self, path: &Path, bytes: &[u8]) -> Result<()> {
        let directory = path.parent().ok_or_else(|| {
            TranscriptStoreError::invalid_state("startup refusal state has no parent")
        })?;
        let mut stage = Stage::create(directory)?;
        stage.file.write_all(bytes)?;
        stage.file.sync_all()?;
        #[cfg(any(test, feature = "test-support"))]
        self.check_active_metadata_fault(8)?;
        let owned = stage.file.metadata()?;
        let selected = fs::symlink_metadata(&stage.path)?;
        if owned.dev() != selected.dev() || owned.ino() != selected.ino() || !selected.is_file() {
            return Err(TranscriptStoreError::conflict(
                "startup refusal staging inode changed",
            ));
        }
        fs::rename(&stage.path, path)?;
        let sync = || -> Result<()> {
            #[cfg(any(test, feature = "test-support"))]
            self.check_active_metadata_fault(9)?;
            File::open(directory)?.sync_all()?;
            Ok(())
        };
        sync().map_err(|error| TranscriptStoreError::invalid_state(format!(
            "startup refusal state was published but durability is uncertain; revalidate again: {error}"
        )))
    }

    /// Validates the preserved ordinary checkpoint and the current scoped
    /// checkpoint under the caller's session lock. Omission is authoritative
    /// for bindings, not permission to lower a saved history obligation.
    pub(super) fn check_startup_revalidation_checkpoint(
        &self,
        id: &str,
        conversation: &str,
        digest: &str,
    ) -> Result<u64> {
        if digest.len() != 64
            || !digest
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        {
            return Err(TranscriptStoreError::invalid_args(
                "expected the exact lowercase checkpoint digest",
            ));
        }
        let backup = self
            .root
            .join(DIRECTORY)
            .join(format!("startup-refusal-{}-{digest}.json", session_key(id)));
        let bytes = read_private_recovery_snapshot(&backup, true, MAX_BYTES)?.ok_or_else(|| {
            TranscriptStoreError::conflict("original startup refusal checkpoint is missing")
        })?;
        if source_digest(&bytes) != digest {
            return Err(TranscriptStoreError::conflict(
                "original startup refusal checkpoint bytes changed",
            ));
        }
        let current_path = self.agent_session_metadata_checkpoint_file(id);
        let current_bytes = read_private_recovery_snapshot(&current_path, false, MAX_BYTES)?
            .ok_or_else(|| {
                TranscriptStoreError::conflict("authoritative session checkpoint is missing")
            })?;
        let decode = |path: &Path, bytes: &[u8]| -> Result<Vec<AgentSessionMetadata>> {
            let checkpoint: Checkpoint = serde_json::from_slice(bytes).map_err(|_| {
                TranscriptStoreError::invalid_state(
                    "invalid startup revalidation checkpoint envelope",
                )
            })?;
            if checkpoint.version != VERSION {
                return Err(TranscriptStoreError::conflict(
                    "native checkpoints are not eligible for ordinary revalidation",
                ));
            }
            validate_checkpoint(path, &checkpoint, id)?;
            checkpoint_records(path, &checkpoint, id)
        };
        let original = decode(&backup, &bytes)?;
        let current = decode(&current_path, &current_bytes)?;
        let mut sources = original
            .iter()
            .filter(|row| row.conversation_id == conversation);
        let source = sources.next().ok_or_else(|| {
            TranscriptStoreError::conflict(
                "conversation is absent from the original refusal checkpoint",
            )
        })?;
        if sources.next().is_some() || source.persistent_subagent_owned {
            return Err(TranscriptStoreError::conflict(
                "ambiguous or dependent checkpoint ownership cannot be revalidated",
            ));
        }
        if current
            .iter()
            .any(|row| row.conversation_id == conversation && row != source)
        {
            return Err(TranscriptStoreError::conflict(
                "current checkpoint conflicts with the original conversation binding",
            ));
        }
        if self.has_foreign_startup_checkpoint(id, conversation, true)? {
            return Err(TranscriptStoreError::conflict(
                "another session checkpoint still claims this conversation",
            ));
        }
        Ok(source.transcript_entries)
    }

    /// Reads the current local obligation under the conversation lease, which
    /// fences cooperating checkpoint writers that include this conversation.
    pub(super) fn startup_checkpoint_frontier(
        &self,
        session: &str,
        conversation: &str,
    ) -> Result<Option<u64>> {
        let path = self.agent_session_metadata_checkpoint_file(session);
        if let Some(checkpoint) = read_checkpoint(&path, session)? {
            return Ok(checkpoint_records(&path, &checkpoint, session)?
                .iter()
                .filter(|row| row.conversation_id == conversation)
                .map(|row| row.transcript_entries)
                .max());
        }
        let legacy = self.agent_session_metadata_file();
        let Some(bytes) = read_snapshot(&legacy)? else {
            return Ok(None);
        };
        Ok(decode_legacy_bindings(&legacy, &bytes)?
            .0
            .into_iter()
            .filter(|row| {
                row.mezzanine_session_id == session && row.conversation_id == conversation
            })
            .map(|row| row.transcript_entries)
            .max())
    }

    /// A foreign checkpoint containing this subject can only be published under
    /// the conversation lease we already hold. Removals are safe to observe
    /// conservatively; no foreign checkpoint lock is needed.
    pub(super) fn has_foreign_startup_checkpoint(
        &self,
        session: &str,
        conversation: &str,
        operator: bool,
    ) -> Result<bool> {
        self.has_startup_checkpoint_claim_locked(conversation, Some(session), operator, |_| true)
    }

    /// Explicit adoption cannot truncate any extant checkpoint for the source.
    /// The caller owns the same lease required to publish a new binding.
    pub(super) fn has_checkpoint_beyond_resume_locked(
        &self,
        conversation: &str,
        committed: u64,
    ) -> Result<bool> {
        self.has_startup_checkpoint_claim_locked(conversation, None, false, |count| {
            count > committed
        })
    }

    /// Checks scoped claims and legacy claims not superseded by a scoped file.
    fn has_startup_checkpoint_claim_locked(
        &self,
        conversation: &str,
        except: Option<&str>,
        operator: bool,
        matches_frontier: impl Fn(u64) -> bool,
    ) -> Result<bool> {
        let current = except.map(|session| self.agent_session_metadata_checkpoint_file(session));
        let legacy = self.agent_session_metadata_file();
        let mut unscoped = std::collections::BTreeSet::new();
        if let Some(bytes) = read_snapshot(&legacy)? {
            for record in decode_legacy_bindings(&legacy, &bytes)?.0 {
                if Some(record.mezzanine_session_id.as_str()) != except
                    && record.conversation_id == conversation
                    && matches_frontier(record.transcript_entries)
                {
                    unscoped.insert(session_key(&record.mezzanine_session_id));
                }
            }
        }
        let mut budget = 128 * 1024 * 1024;
        let mut checkpoints = 0;
        let directory = match fs::read_dir(self.root.join(DIRECTORY)) {
            Ok(directory) => directory,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(!unscoped.is_empty());
            }
            Err(error) => return Err(error.into()),
        };
        for entry in directory {
            let path = entry?.path();
            if current.as_ref() == Some(&path)
                || path.extension().is_none_or(|extension| extension != "json")
            {
                continue;
            }
            let Some(key) = path.file_stem().and_then(|stem| stem.to_str()) else {
                continue;
            };
            if key.len() != 64
                || !key
                    .bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
            {
                continue;
            }
            checkpoints += 1;
            if operator && checkpoints > 4096 {
                return Err(TranscriptStoreError::conflict(
                    "checkpoint inventory exceeds revalidation bound",
                ));
            }
            let limit = if operator {
                MAX_BYTES.min(budget)
            } else {
                MAX_BYTES
            };
            let Some(bytes) = read_private_recovery_snapshot(&path, false, limit)? else {
                continue;
            };
            if operator {
                budget -= bytes.len() as u64;
            }
            let checkpoint: Checkpoint = serde_json::from_slice(&bytes).map_err(|_| {
                TranscriptStoreError::invalid_state(
                    "cannot rule out competing ownership in malformed checkpoint",
                )
            })?;
            let owner = &checkpoint.mezzanine_session_id;
            if session_key(owner) != key {
                return Err(TranscriptStoreError::conflict(
                    "competing checkpoint pathname does not match its owner",
                ));
            }
            if checkpoint_records(&path, &checkpoint, owner)?
                .iter()
                .any(|row| {
                    row.conversation_id == conversation && matches_frontier(row.transcript_entries)
                })
            {
                return Ok(true);
            }
            // An observed scoped checkpoint, including an empty one, is
            // authoritative over this owner's legacy rows.
            unscoped.remove(key);
        }
        Ok(!unscoped.is_empty())
    }

    /// Preserves complete legacy source durably under its exact content digest.
    /// Exclusive creation is atomic; a reused backup must match every byte.
    fn preserve_legacy_metadata(&self, bytes: &[u8], line: usize) -> Result<LegacyRecovery> {
        let directory = self.root.join(DIRECTORY);
        let digest = source_digest(bytes);
        let _backup_lock =
            lock_active_metadata_file(&directory.join(format!("legacy-{digest}.lock")))?;
        let backup = directory.join(format!("legacy-{digest}.tsv"));
        let mut stage = Stage::create(&directory)?;
        stage.file.write_all(bytes)?;
        stage.file.sync_all()?;
        match fs::hard_link(&stage.path, &backup) {
            Ok(()) => {
                #[cfg(any(test, feature = "test-support"))]
                self.check_active_metadata_fault(5)?;
                // Retire our extra link before readers require single-link evidence.
                fs::remove_file(&stage.path)?;
                File::open(&directory)?.sync_all()?;
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                if read_snapshot_with_links(&backup, true)?.as_deref() != Some(bytes) {
                    return Err(TranscriptStoreError::conflict(
                        "active metadata recovery backup conflicts with source bytes",
                    ));
                }
                File::open(&directory)?.sync_all()?;
            }
            Err(error) => return Err(error.into()),
        }
        Ok(LegacyRecovery { digest, line })
    }

    /// Imports only validated bindings from a stable captured legacy snapshot.
    /// A terminal bracket is quarantined only after a durable full-byte backup.
    fn legacy_checkpoint(&self, id: &str) -> Result<Checkpoint> {
        let path = self.agent_session_metadata_file();
        let Some(bytes) = read_snapshot(&path)? else {
            return Ok(Checkpoint {
                version: VERSION,
                mezzanine_session_id: id.to_string(),
                rows: Vec::new(),
                legacy_recovery: None,
            });
        };
        let (records, fragment) = decode_legacy_bindings(&path, &bytes)?;
        let recovery = fragment
            .map(|line| self.preserve_legacy_metadata(&bytes, line))
            .transpose()?;
        let rows = records
            .into_iter()
            .filter(|record| record.mezzanine_session_id == id)
            .map(|record| encode_agent_session_metadata(&record))
            .collect::<Result<Vec<_>>>()?;
        Ok(Checkpoint {
            version: VERSION,
            mezzanine_session_id: id.to_string(),
            rows,
            legacy_recovery: recovery,
        })
    }

    /// Publishes an already validated envelope while retaining publication phase
    /// on error. No old fixed temporary filename is read, written or removed.
    fn publish_active_metadata(
        &self,
        id: &str,
        checkpoint: &Checkpoint,
    ) -> std::result::Result<usize, PublicationFailure> {
        let mut published = false;
        let result = (|| -> Result<usize> {
            checkpoint_records(
                &self.agent_session_metadata_checkpoint_file(id),
                checkpoint,
                id,
            )?;
            let bytes = serde_json::to_vec(checkpoint).map_err(|_| {
                TranscriptStoreError::invalid_state("active metadata checkpoint encoding failed")
            })?;
            let limit = if checkpoint.version == NATIVE_VERSION {
                NATIVE_MAX_BYTES
            } else {
                MAX_BYTES
            };
            if bytes.len() as u64 > limit {
                return Err(TranscriptStoreError::invalid_args(
                    "active metadata checkpoint exceeds its finite size bound",
                ));
            }
            let directory = self.root.join(DIRECTORY);
            let mut stage = Stage::create(&directory)?;
            stage.file.write_all(&bytes)?;
            #[cfg(any(test, feature = "test-support"))]
            self.check_active_metadata_fault(1)?;
            stage.file.sync_all()?;
            #[cfg(any(test, feature = "test-support"))]
            self.check_active_metadata_fault(2)?;
            let owned = stage.file.metadata()?;
            let current = fs::symlink_metadata(&stage.path)?;
            if owned.dev() != current.dev() || owned.ino() != current.ino() || !current.is_file() {
                return Err(TranscriptStoreError::conflict(
                    "active metadata staging inode changed before publication",
                ));
            }
            fs::rename(&stage.path, self.agent_session_metadata_checkpoint_file(id))?;
            published = true;
            #[cfg(any(test, feature = "test-support"))]
            self.check_active_metadata_fault(3)?;
            File::open(&directory)?.sync_all()?;
            #[cfg(any(test, feature = "test-support"))]
            self.check_active_metadata_fault(4)?;
            Ok(checkpoint.rows.len())
        })();
        result.map_err(|error| PublicationFailure { error, published })
    }

    /// Loads one authoritative namespace or performs a checked one-time import.
    /// An empty scoped checkpoint is authoritative, never a legacy fallback.
    pub fn load_agent_session_metadata(&self, id: &str) -> Result<Vec<AgentSessionMetadata>> {
        let _lock = self.lock_agent_session_metadata(id)?;
        let path = self.agent_session_metadata_checkpoint_file(id);
        let checkpoint = match read_checkpoint(&path, id)? {
            Some(checkpoint) => checkpoint,
            None => {
                let checkpoint = self.legacy_checkpoint(id)?;
                self.publish_active_metadata(id, &checkpoint)
                    .map_err(PublicationFailure::into_error)?;
                checkpoint
            }
        };
        checkpoint_records(&path, &checkpoint, id)
    }

    /// Preserves the complete original binding checkpoint before startup skips
    /// a refused conversation. The content-addressed private backup survives
    /// later normal checkpoints and grants no live/native restoration authority.
    /// A concurrent checkpoint change refuses isolation rather than backing up
    /// a different source from the runtime's captured records.
    pub fn preserve_refused_startup_metadata(
        &self,
        id: &str,
        records: &[AgentSessionMetadata],
        refused: &std::collections::BTreeSet<&str>,
    ) -> Result<PathBuf> {
        let _conversations = refused
            .iter()
            .map(|id| self.acquire_conversation_lock_without_recovery(id))
            .collect::<Result<Vec<_>>>()?;
        let _lock = self.lock_agent_session_metadata(id)?;
        let path = self.agent_session_metadata_checkpoint_file(id);
        let bytes = read_snapshot(&path)?.ok_or_else(|| {
            TranscriptStoreError::conflict(
                "startup recovery checkpoint disappeared before preservation",
            )
        })?;
        let checkpoint: Checkpoint = serde_json::from_slice(&bytes).map_err(|_| {
            TranscriptStoreError::invalid_state("startup recovery checkpoint cannot be decoded")
        })?;
        if checkpoint_records(&path, &checkpoint, id)? != records {
            return Err(TranscriptStoreError::conflict(
                "startup recovery checkpoint changed before preservation",
            ));
        }
        let directory = self.root.join(DIRECTORY);
        let digest = source_digest(&bytes);
        let backup = directory.join(format!("startup-refusal-{}-{digest}.json", session_key(id)));
        let mut stage = Stage::create(&directory)?;
        stage.file.write_all(&bytes)?;
        stage.file.sync_all()?;
        match fs::hard_link(&stage.path, &backup) {
            Ok(()) => fs::remove_file(&stage.path)?,
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                if read_snapshot_with_links(&backup, true)?.as_deref() != Some(bytes.as_slice()) {
                    return Err(TranscriptStoreError::conflict(
                        "startup recovery backup changed",
                    ));
                }
            }
            Err(error) => return Err(error.into()),
        }
        File::open(&directory)?.sync_all()?;
        for &conversation in refused {
            self.bind_startup_refusal_locked(
                id,
                conversation,
                &digest,
                records,
                checkpoint.version == VERSION,
            )?;
        }
        Ok(backup)
    }

    /// Replaces only this session's bindings. Other sessions and legacy writers
    /// use independent files, so no shared read/merge can lose their updates.
    pub fn save_agent_session_metadata(
        &self,
        id: &str,
        records: &[AgentSessionMetadata],
    ) -> Result<usize> {
        // Match compound publication: conversation custody precedes the session
        // checkpoint lock, including direct writers and empty replacements.
        let subjects = records
            .iter()
            .map(|record| record.conversation_id.as_str())
            .collect::<std::collections::BTreeSet<_>>();
        let _conversations = subjects
            .into_iter()
            .map(|id| self.acquire_conversation_lock(id))
            .collect::<Result<Vec<_>>>()?;
        let _lock = self.lock_agent_session_metadata(id)?;
        self.save_agent_session_metadata_locked(id, records, false)
            .map_err(PublicationFailure::into_error)
    }

    /// Compound checkpoint entry while the caller owns its session lock.
    pub(super) fn save_agent_session_metadata_locked(
        &self,
        id: &str,
        records: &[AgentSessionMetadata],
        native_startup: bool,
    ) -> std::result::Result<usize, PublicationFailure> {
        let result = (|| -> Result<Checkpoint> {
            validate_session_id(id)?;
            for record in records {
                record.validate()?;
                self.validate_budget_checkpoint_locked(record)?;
                if record.mezzanine_session_id != id {
                    return Err(TranscriptStoreError::invalid_args(
                        "agent session metadata belongs to a different Mezzanine session",
                    ));
                }
            }
            #[cfg(any(test, feature = "test-support"))]
            if self
                .fail_agent_session_metadata_write
                .swap(false, Ordering::SeqCst)
            {
                return Err(TranscriptStoreError::invalid_state(
                    "injected agent session metadata write failure",
                ));
            }
            let previous =
                match read_checkpoint(&self.agent_session_metadata_checkpoint_file(id), id)? {
                    Some(checkpoint) => checkpoint,
                    None => self.legacy_checkpoint(id)?,
                };
            let original = checkpoint_records(
                &self.agent_session_metadata_checkpoint_file(id),
                &previous,
                id,
            )?;
            for record in records {
                if record.budget_reference.is_none()
                    && original.iter().any(|old| {
                        old.conversation_id == record.conversation_id
                            && old.budget_reference.is_some()
                    })
                {
                    return Err(TranscriptStoreError::conflict(
                        "original budget checkpoint reference cannot be removed",
                    ));
                }
            }
            Ok(Checkpoint {
                // Only checked startup can promote an existing v1 source.
                // Ordinary saves preserve the policy, even for empty rows.
                version: if native_startup {
                    NATIVE_VERSION
                } else {
                    previous.version
                },
                mezzanine_session_id: id.to_string(),
                rows: records
                    .iter()
                    .map(encode_agent_session_metadata)
                    .collect::<Result<Vec<_>>>()?,
                legacy_recovery: previous.legacy_recovery,
            })
        })();
        let checkpoint = result.map_err(|error| PublicationFailure {
            error,
            published: false,
        })?;
        self.publish_active_metadata(id, &checkpoint)
    }

    /// Returns an actionable content-free notice for preserved legacy damage.
    /// The backup must still match the captured bytes before recovery is reported.
    pub fn agent_session_metadata_recovery_notice(&self, id: &str) -> Result<Option<String>> {
        let _lock = self.lock_agent_session_metadata(id)?;
        let Some(checkpoint) =
            read_checkpoint(&self.agent_session_metadata_checkpoint_file(id), id)?
        else {
            return Ok(None);
        };
        let Some(recovery) = checkpoint.legacy_recovery else {
            return Ok(None);
        };
        let backup = self
            .root
            .join(DIRECTORY)
            .join(format!("legacy-{}.tsv", recovery.digest));
        let bytes = read_snapshot_with_links(&backup, true)?.ok_or_else(|| {
            TranscriptStoreError::invalid_state("active metadata legacy recovery backup is missing")
        })?;
        if source_digest(&bytes) != recovery.digest {
            return Err(TranscriptStoreError::conflict(
                "active metadata legacy recovery backup bytes changed",
            ));
        }
        Ok(Some(format!(
            "agent: imported validated legacy bindings; quarantined a trailing fragment at {} line {}; exact source preserved at {}; legacy file left unchanged",
            self.agent_session_metadata_file().display(),
            recovery.line,
            backup.display()
        )))
    }
}
