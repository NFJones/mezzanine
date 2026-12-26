//! Crash-safe tar+zstd lifecycle storage for saved agent conversations.
//!
//! Archives live beneath the private transcript root and contain exactly one
//! top-level conversation directory. A compact sidecar carries the bounded
//! catalog projection so healthy discovery and rebuilds never decompress every
//! archive. Extraction validates every entry before installing an active
//! payload and never delegates path creation to the tar implementation.
//! New forks reuse the existing uncommitted active-delete recovery intent as a
//! provisional-target fence. Only a proven absent target may acquire that intent;
//! retained journals, staging payloads, or partial archives belong to their prior
//! lifecycle owner and must never be overwritten by fork compensation.

use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};

use mez_agent::AgentConversationKind;
use mez_agent::transcript::{ConversationSummary, validate_conversation_id};
use rustix::fs::{FlockOperation, flock};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::error::{Result, TranscriptStoreError};

use super::catalog::{self, CatalogCandidate, CatalogPayloadLayout};
use super::types::AgentTranscriptStore;
use crate::permissions::{set_private_dir_permissions, set_private_file_permissions};

pub(super) const ARCHIVE_DIRECTORY_NAME: &str = "archived";
const ARCHIVE_MANIFEST_FILE_NAME: &str = "archive-manifest.json";
const ARCHIVE_FORMAT_VERSION: u64 = 1;
const ARCHIVE_RECOVERY_DIRECTORY_NAME: &str = ".archive-recovery";
const ARCHIVE_RECOVERY_VERSION: u64 = 1;
const MAX_ARCHIVE_ENTRIES: usize = 100_000;
const MAX_ARCHIVE_UNCOMPRESSED_BYTES: u64 = 1024 * 1024 * 1024;

#[cfg(test)]
thread_local! {
    pub(super) static FAIL_PRESENTATION_DELETE_RETIREMENT_SYNC: std::cell::Cell<bool> =
        const { std::cell::Cell::new(false) };
}

/// A lock leaf must be a regular file with no other directory entry.
fn check_conversation_lock_file(metadata: &fs::Metadata) -> Result<()> {
    if !metadata.is_file() || metadata.nlink() != 1 {
        return Err(TranscriptStoreError::conflict(
            "conversation lock must be a regular file with exactly one link",
        ));
    }
    Ok(())
}

/// Bounded metadata describing one installed archived session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArchivedSessionInfo {
    /// Durable conversation identity.
    pub conversation_id: String,
    /// Time at which archival completed.
    pub archived_at_unix_seconds: u64,
    /// Installed compressed archive size.
    pub compressed_bytes: u64,
    /// Lowercase SHA-256 digest of the compressed archive.
    pub sha256: String,
    /// Bounded discovery summary retained without archive decompression.
    pub summary: ConversationSummary,
    /// Durable user-assigned display name, when present.
    pub name: Option<String>,
    /// Durable root/subagent classification.
    pub conversation_kind: AgentConversationKind,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct ArchiveManifest {
    version: u64,
    conversation_id: String,
    archived_at_unix_seconds: u64,
    entries: usize,
    first_created_at_unix_seconds: u64,
    last_created_at_unix_seconds: u64,
    last_turn_id: String,
    agent_id: String,
    pane_id: String,
    directory: Option<String>,
    #[serde(default)]
    project_root: Option<String>,
    initial_prompt: Option<String>,
    latest_user_prompt: Option<String>,
    name: Option<String>,
    named_at_unix_seconds: Option<u64>,
    conversation_kind: String,
    has_transcript: bool,
    has_presentation: bool,
    payload_layout: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct ArchiveSidecar {
    version: u64,
    archive_compressed_bytes: u64,
    archive_sha256: String,
    manifest: ArchiveManifest,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub(super) enum ArchiveRecoveryOperation {
    Archive,
    Restore,
    Delete,
    DeleteActive,
    PromoteLegacy,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct ArchiveRecoveryJournal {
    version: u64,
    conversation_id: String,
    operation: ArchiveRecoveryOperation,
    payload_layout: String,
    #[serde(default)]
    delete_committed: bool,
}

enum StagedActivePayload {
    Directory {
        staged: PathBuf,
        active: PathBuf,
        legacy_staged: PathBuf,
        legacy_active: PathBuf,
    },
    Legacy {
        staged: PathBuf,
        active: PathBuf,
        sidecar_staged: PathBuf,
        sidecar_active: PathBuf,
    },
}

impl AgentTranscriptStore {
    /// Installs one real test row to append after restart replay adoption.
    #[cfg(any(test, feature = "test-support"))]
    pub fn set_restart_intervening_append_for_tests(&self, entry: mez_agent::TranscriptEntry) {
        *self.restart_intervening_append.lock().unwrap() = Some(entry);
    }

    /// Executes the owned fixture write without sleeps or scheduler assumptions.
    /// The caller has released its replay lease, so this uses ordinary append.
    #[cfg(any(test, feature = "test-support"))]
    pub fn run_restart_intervening_append_for_tests(&self) -> Result<()> {
        let entry = self
            .restart_intervening_append
            .lock()
            .map_err(|_| TranscriptStoreError::invalid_state("restart append test probe poisoned"))?
            .take();
        if let Some(entry) = entry {
            self.append(&entry)?;
        }
        Ok(())
    }

    /// Enables an actual competing-writer lock check at restart adoption.
    /// This observes native exclusion without threads or timing assumptions.
    #[cfg(any(test, feature = "test-support"))]
    pub fn require_restart_replay_lease_for_tests(&self) {
        self.check_restart_replay_lease
            .store(true, std::sync::atomic::Ordering::SeqCst);
    }

    /// Rejects test restoration when an independent writer could enter before
    /// the captured replay state is installed. Production has no probe or flag.
    #[cfg(any(test, feature = "test-support"))]
    pub fn verify_restart_replay_lease_for_tests(&self, conversation_id: &str) -> Result<()> {
        if !self
            .check_restart_replay_lease
            .load(std::sync::atomic::Ordering::SeqCst)
        {
            return Ok(());
        }
        let competing_writer = self.open_conversation_lock(conversation_id)?;
        match flock(&competing_writer, FlockOperation::NonBlockingLockExclusive) {
            Err(rustix::io::Errno::WOULDBLOCK) => Ok(()),
            Err(error) => Err(std::io::Error::from(error).into()),
            Ok(()) => Err(TranscriptStoreError::invalid_state(
                "restart replay released its mutation lease before adoption",
            )),
        }
    }

    /// Acquires the exclusive advisory lock shared by one conversation's mutations.
    pub(super) fn acquire_conversation_lock(&self, conversation_id: &str) -> Result<File> {
        let file = self.acquire_conversation_lock_without_recovery(conversation_id)?;
        self.recover_replay_raw_revision_locked(conversation_id)?;
        self.recover_row_origins_rewrite_locked(conversation_id)?;
        Ok(file)
    }

    /// Owns only the original mutation lock, without inspecting or recovering
    /// source. Refusal publication needs this even when recovery itself fails.
    /// Callers must not use this lease to adopt or mutate transcript history.
    pub(super) fn acquire_conversation_lock_without_recovery(
        &self,
        conversation_id: &str,
    ) -> Result<File> {
        let file = self.open_conversation_lock(conversation_id)?;
        #[cfg(test)]
        let start = std::time::Instant::now();
        flock(&file, FlockOperation::LockExclusive).map_err(std::io::Error::from)?;
        #[cfg(test)]
        crate::store::raw_frontier::WORK.with_borrow_mut(|w| w.lease += start.elapsed());
        self.check_acquired_conversation_lock(conversation_id, &file)?;
        Ok(file)
    }

    /// Tries the original lock once for a read-only receipt check. Contention
    /// does not authorize recovery, a write, or waiting on the writer lane.
    pub(super) fn try_acquire_conversation_lock_without_recovery(
        &self,
        conversation_id: &str,
    ) -> Result<File> {
        let file = self.open_conversation_lock(conversation_id)?;
        flock(&file, FlockOperation::NonBlockingLockExclusive).map_err(std::io::Error::from)?;
        self.check_acquired_conversation_lock(conversation_id, &file)?;
        Ok(file)
    }

    /// Observes the first kernel-refused fork lock acquisition for this source.
    #[cfg(any(test, feature = "test-support"))]
    pub fn observe_fork_lock_contention_for_tests(
        &self,
        conversation_id: &str,
    ) -> std::sync::mpsc::Receiver<()> {
        let (send, receive) = std::sync::mpsc::channel();
        *self.fork_lock_contention.lock().unwrap() = Some((conversation_id.into(), send));
        receive
    }

    /// Acquires ordinary mutation ownership for a cancellable fork worker. The
    /// deadline owner sets cancellation; no store-specific deadline is extended.
    pub(super) fn acquire_fork_conversation_lock(
        &self,
        conversation_id: &str,
        cancelled: &[&std::sync::atomic::AtomicBool],
    ) -> Result<File> {
        self.acquire_cancellable_conversation_lock(
            conversation_id,
            || {
                cancelled
                    .iter()
                    .any(|flag| flag.load(std::sync::atomic::Ordering::Acquire))
            },
            "saved fork worker cancelled before publication",
            false,
        )
    }

    /// Acquires the original conversation lock without touching archive or
    /// identity evidence before the operator's checkpoint is qualified.
    pub(super) fn acquire_startup_revalidation_lock(&self, conversation: &str) -> Result<File> {
        let file = self.open_conversation_lock(conversation)?;
        let start = std::time::Instant::now();
        loop {
            match flock(&file, FlockOperation::NonBlockingLockExclusive) {
                Ok(()) => {
                    self.check_acquired_conversation_lock(conversation, &file)?;
                    return Ok(file);
                }
                Err(rustix::io::Errno::WOULDBLOCK) if start.elapsed().as_secs() < 2 => {
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
                Err(rustix::io::Errno::WOULDBLOCK) => {
                    return Err(TranscriptStoreError::conflict(
                        "startup revalidation conversation lock timed out",
                    ));
                }
                Err(error) => return Err(std::io::Error::from(error).into()),
            }
        }
    }

    /// Interruptible acquisition only; once held, recovery and the checked
    /// read run under the original lease without interruption.
    pub(super) fn acquire_cancellable_conversation_lock(
        &self,
        conversation_id: &str,
        cancelled: impl Fn() -> bool,
        cancellation_message: &'static str,
        allow_uncontended_on_stop: bool,
    ) -> Result<File> {
        let file = self.open_conversation_lock(conversation_id)?;
        let mut waiting = false;
        loop {
            if (!allow_uncontended_on_stop || waiting) && cancelled() {
                return Err(TranscriptStoreError::invalid_state(cancellation_message));
            }
            match flock(&file, FlockOperation::NonBlockingLockExclusive)
                .map_err(std::io::Error::from)
            {
                Ok(()) => {
                    self.check_acquired_conversation_lock(conversation_id, &file)?;
                    self.recover_replay_raw_revision_locked(conversation_id)?;
                    self.recover_row_origins_rewrite_locked(conversation_id)?;
                    return Ok(file);
                }
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    waiting = true;
                    #[cfg(any(test, feature = "test-support"))]
                    {
                        let mut observation = self.fork_lock_contention.lock().unwrap();
                        if observation
                            .as_ref()
                            .is_some_and(|(id, _)| id == conversation_id)
                        {
                            let (_, send) = observation.take().unwrap();
                            let _ = send.send(());
                        }
                    }
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
                Err(error) => return Err(error.into()),
            }
        }
    }

    /// Opens the private lock without following a final symlink or accepting a
    /// multiply linked file. Permission repair and flock use the same file.
    /// This does not pin parent directories or prevent lock replacement.
    fn open_conversation_lock(&self, conversation_id: &str) -> Result<File> {
        validate_conversation_id(conversation_id)?;
        fs::create_dir_all(&self.root)?;
        set_private_dir_permissions(&self.root)?;
        let lock_directory = self.root.join(".conversation-locks");
        // Refuse a pre-existing alias before the pathname-based mode repair.
        // Keep repair possible for an owned directory without read access;
        // this inspection does not pin the directory against replacement.
        match fs::symlink_metadata(&lock_directory) {
            Ok(metadata) if metadata.is_dir() => {}
            Ok(_) => {
                return Err(TranscriptStoreError::conflict(
                    "conversation lock directory is not a real directory",
                ));
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
        fs::create_dir_all(&lock_directory)?;
        set_private_dir_permissions(&lock_directory)?;
        let path = lock_directory.join(format!("{conversation_id}.lock"));
        // Classify even aliases whose target is not writable. The opened
        // descriptor is checked again before changing its permissions.
        match fs::symlink_metadata(&path) {
            Ok(metadata) => check_conversation_lock_file(&metadata)?,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
        let file = match OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(path)
        {
            Ok(file) => file,
            Err(error) if matches!(error.raw_os_error(), Some(libc::ELOOP | libc::EISDIR)) => {
                return Err(TranscriptStoreError::conflict(
                    "conversation lock path is not a regular file",
                ));
            }
            Err(error) => return Err(error.into()),
        };
        check_conversation_lock_file(&file.metadata()?)?;
        file.set_permissions(fs::Permissions::from_mode(0o600))?;
        Ok(file)
    }

    /// Requalifies the selected leaf after acquiring the lease or resuming
    /// after receipt inventory. Another worker could otherwise lock a
    /// replacement while this worker owns the old descriptor. This does not
    /// pin the namespace against later edits.
    pub(super) fn check_acquired_conversation_lock(
        &self,
        conversation_id: &str,
        file: &File,
    ) -> Result<()> {
        let directory = self.root.join(".conversation-locks");
        let changed =
            || TranscriptStoreError::conflict("conversation lock changed during acquisition");
        match fs::symlink_metadata(&directory) {
            Ok(metadata) if metadata.is_dir() => {}
            Ok(_) => return Err(changed()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Err(changed()),
            Err(error) => return Err(error.into()),
        }
        let path = directory.join(format!("{conversation_id}.lock"));
        let selected = match fs::symlink_metadata(path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Err(changed()),
            Err(error) => return Err(error.into()),
        };
        let acquired = file.metadata()?;
        check_conversation_lock_file(&selected)?;
        check_conversation_lock_file(&acquired)?;
        if (selected.dev(), selected.ino()) != (acquired.dev(), acquired.ino()) {
            return Err(changed());
        }
        Ok(())
    }

    /// Creates the private archive directory when a lifecycle mutation needs it.
    fn ensure_archive_directory(&self) -> Result<()> {
        fs::create_dir_all(&self.root)?;
        set_private_dir_permissions(&self.root)?;
        let directory = archive_directory(self);
        fs::create_dir_all(&directory)?;
        set_private_dir_permissions(&directory)
    }

    /// Returns a directory-shaped source, normalizing a legacy root TSV when needed.
    fn prepare_archive_source(
        &self,
        conversation_id: &str,
        layout: CatalogPayloadLayout,
    ) -> Result<PathBuf> {
        match layout {
            CatalogPayloadLayout::Directory => {
                let source = self.session_dir_path(conversation_id)?;
                if !source.is_dir() {
                    return Err(TranscriptStoreError::new(
                        crate::error::TranscriptStoreErrorKind::NotFound,
                        "active saved-conversation directory is missing",
                    ));
                }
                Ok(source)
            }
            CatalogPayloadLayout::LegacyTsv => {
                let legacy = self.legacy_transcript_path(conversation_id)?;
                if !legacy.is_file() {
                    return Err(TranscriptStoreError::new(
                        crate::error::TranscriptStoreErrorKind::NotFound,
                        "legacy saved-conversation transcript is missing",
                    ));
                }
                let source = self.root.join(format!(".archive-source-{conversation_id}"));
                if source.exists() {
                    fs::remove_dir_all(&source)?;
                }
                fs::create_dir_all(&source)?;
                set_private_dir_permissions(&source)?;
                let sidecar_directory = self.session_dir_path(conversation_id)?;
                if sidecar_directory.is_dir() {
                    copy_archive_source_tree(&sidecar_directory, &source)?;
                }
                let target = source.join("history.tsv");
                fs::copy(legacy, &target)?;
                set_private_file_permissions(&target)?;
                Ok(source)
            }
        }
    }

    /// Atomically moves the active payload aside before installing archive metadata.
    fn stage_active_payload(
        &self,
        conversation_id: &str,
        layout: CatalogPayloadLayout,
    ) -> Result<StagedActivePayload> {
        match layout {
            CatalogPayloadLayout::Directory => {
                let active = self.session_dir_path(conversation_id)?;
                let staged = self.root.join(format!(".archive-stage-{conversation_id}"));
                let legacy_active = self.legacy_transcript_path(conversation_id)?;
                let legacy_staged = self
                    .root
                    .join(format!(".archive-stage-{conversation_id}.tsv"));
                remove_if_exists(&staged)?;
                remove_if_exists(&legacy_staged)?;
                fs::rename(&active, &staged)?;
                if legacy_active.exists()
                    && let Err(error) = fs::rename(&legacy_active, &legacy_staged)
                {
                    let _ = fs::rename(&staged, &active);
                    return Err(error.into());
                }
                Ok(StagedActivePayload::Directory {
                    staged,
                    active,
                    legacy_staged,
                    legacy_active,
                })
            }
            CatalogPayloadLayout::LegacyTsv => {
                let active = self.legacy_transcript_path(conversation_id)?;
                let staged = self
                    .root
                    .join(format!(".archive-stage-{conversation_id}.tsv"));
                let sidecar_active = self.session_dir_path(conversation_id)?;
                let sidecar_staged = self.root.join(format!(".archive-stage-{conversation_id}"));
                remove_if_exists(&staged)?;
                remove_if_exists(&sidecar_staged)?;
                fs::rename(&active, &staged)?;
                if sidecar_active.exists()
                    && let Err(error) = fs::rename(&sidecar_active, &sidecar_staged)
                {
                    let _ = fs::rename(&staged, &active);
                    return Err(error.into());
                }
                Ok(StagedActivePayload::Legacy {
                    staged,
                    active,
                    sidecar_staged,
                    sidecar_active,
                })
            }
        }
    }

    /// Returns the active directory path without exposing store internals publicly.
    pub(super) fn session_dir_path(&self, conversation_id: &str) -> Result<PathBuf> {
        validate_conversation_id(conversation_id)?;
        Ok(self.root.join(conversation_id))
    }

    /// Returns the legacy root-level transcript path used by old payload layouts.
    fn legacy_transcript_path(&self, conversation_id: &str) -> Result<PathBuf> {
        self.legacy_transcript_path_for(conversation_id)
    }

    /// Rebuilds the active catalog row after a verified restore is installed.
    fn upsert_catalog_from_active_files(&self, conversation_id: &str) -> Result<()> {
        if self.upsert_catalog_from_files(conversation_id, None)? {
            Ok(())
        } else {
            Err(TranscriptStoreError::invalid_state(
                "restored saved conversation did not produce catalog metadata",
            ))
        }
    }

    /// Removes retained naming metadata during archived-session deletion.
    fn remove_archived_session_name(&self, conversation_id: &str) -> Result<()> {
        let _ = self.remove_named_session(conversation_id)?;
        // The objective title mirror is a display cache: an unreadable index
        // must never fail an archived-session delete.
        let _ = self.remove_session_objective_mirror(conversation_id);
        Ok(())
    }

    /// Compresses one active session and moves it into the archived lifecycle.
    pub fn archive_session(
        &self,
        conversation_id: &str,
        archived_at_unix_seconds: u64,
    ) -> Result<ArchivedSessionInfo> {
        validate_conversation_id(conversation_id)?;
        if archived_at_unix_seconds == 0 {
            return Err(TranscriptStoreError::invalid_args(
                "archive timestamp must be greater than zero",
            ));
        }
        let _lock = self.acquire_conversation_lock(conversation_id)?;
        self.require_no_pending_presentation_append_locked(conversation_id)?;
        self.prepare_presentation_archive(conversation_id)?;
        crate::store::raw_frontier::verify_directory(
            &self.session_dir_path(conversation_id)?,
            conversation_id,
        )?;
        self.ensure_archive_directory()?;
        if archive_path(self, conversation_id).is_file()
            || archive_sidecar_path(self, conversation_id).is_file()
        {
            return Err(TranscriptStoreError::conflict(
                "saved conversation is already archived",
            ));
        }

        // The catalog is a rebuildable index, and older rows can classify a
        // split root TSV plus sidecar directory as a directory payload. Repair
        // this exact row while holding the conversation lock before selecting
        // the source and staging strategy for the archive transaction.
        self.upsert_catalog_from_files(conversation_id, None)?;
        let record = catalog::record_for_mutation(self, conversation_id)?.ok_or_else(|| {
            TranscriptStoreError::new(
                crate::error::TranscriptStoreErrorKind::NotFound,
                "saved conversation not found",
            )
        })?;
        if record.session.archived_at_unix_seconds.is_some() {
            return Err(TranscriptStoreError::conflict(
                "saved conversation is already archived",
            ));
        }
        let payload_layout = if !record.has_transcript && !record.has_presentation {
            CatalogPayloadLayout::Directory
        } else {
            record.payload_layout
        };
        self.write_archive_recovery_journal(
            conversation_id,
            ArchiveRecoveryOperation::Archive,
            payload_layout,
        )?;
        let source = self.prepare_archive_source(conversation_id, payload_layout)?;
        let named_at_unix_seconds = self.archive_named_at_unix_seconds(conversation_id)?;
        if record.session.name.is_some() && named_at_unix_seconds.is_none() {
            return Err(TranscriptStoreError::invalid_state(
                "named saved conversation is missing durable naming metadata",
            ));
        }
        let manifest =
            manifest_from_record(&record, archived_at_unix_seconds, named_at_unix_seconds);
        let temporary_archive = temporary_archive_path(self, conversation_id);
        remove_if_exists(&temporary_archive)?;
        build_archive(&source, conversation_id, &manifest, &temporary_archive)?;
        let (compressed_bytes, sha256) = archive_digest(&temporary_archive)?;
        // Verify the packed bytes, not just the input tree inspected before
        // packing. Keep the original until extraction and validation succeed.
        let verification = restore_temporary_path(self, conversation_id);
        fs::create_dir(&verification)?;
        let checked = (|| -> Result<()> {
            set_private_dir_permissions(&verification)?;
            validate_archive(
                &temporary_archive,
                conversation_id,
                Some(&manifest),
                true,
                Some(&verification),
            )?;
            let extracted = verification.join(conversation_id);
            crate::store::raw_frontier::verify_directory(&extracted, conversation_id)?;
            crate::store::restore_presentation_generation(&extracted, conversation_id)?;
            for name in ["presentation.head", "presentation.owner"] {
                if source.join(name).try_exists()?
                    && fs::read(source.join(name))? != fs::read(extracted.join(name))?
                {
                    return Err(TranscriptStoreError::conflict(
                        "packed presentation authority changed",
                    ));
                }
            }
            Ok(())
        })();
        fs::remove_dir_all(&verification)?;
        checked?;
        let sidecar = ArchiveSidecar {
            version: ARCHIVE_FORMAT_VERSION,
            archive_compressed_bytes: compressed_bytes,
            archive_sha256: sha256.clone(),
            manifest: manifest.clone(),
        };
        let temporary_sidecar = temporary_sidecar_path(self, conversation_id);
        write_sidecar(&temporary_sidecar, &sidecar)?;

        let staged = self.stage_active_payload(conversation_id, payload_layout)?;
        let install_result = (|| {
            fs::rename(&temporary_archive, archive_path(self, conversation_id))?;
            set_private_file_permissions(&archive_path(self, conversation_id))?;
            fs::rename(
                &temporary_sidecar,
                archive_sidecar_path(self, conversation_id),
            )?;
            set_private_file_permissions(&archive_sidecar_path(self, conversation_id))?;
            catalog::mark_archived(
                self,
                conversation_id,
                archived_at_unix_seconds,
                compressed_bytes,
                &sha256,
            )?;
            Ok(())
        })();
        if let Err(error) = install_result {
            let _ = remove_if_exists(&archive_path(self, conversation_id));
            let _ = remove_if_exists(&archive_sidecar_path(self, conversation_id));
            let _ = restore_staged_payload(&staged);
            return Err(error);
        }
        remove_staged_payload(&staged)?;
        if source != self.session_dir_path(conversation_id)? {
            let _ = fs::remove_dir_all(source);
        }
        // Archive installation and the catalog transition have committed. A
        // retained journal is safe: startup replay validates the installed
        // archive and completes this cleanup idempotently.
        let _ = self.remove_archive_recovery_journal(conversation_id);
        Ok(info_from_sidecar(sidecar))
    }

    /// Restores one verified archive into the active session directory.
    pub fn restore_archived_session(&self, conversation_id: &str) -> Result<ArchivedSessionInfo> {
        validate_conversation_id(conversation_id)?;
        let _lock = self.acquire_conversation_lock(conversation_id)?;
        let sidecar = read_sidecar(self, conversation_id)?;
        verify_installed_archive(self, conversation_id, &sidecar)?;
        let active = self.session_dir_path(conversation_id)?;
        let legacy = self.legacy_transcript_path(conversation_id)?;
        if active.exists() || legacy.exists() {
            return Err(TranscriptStoreError::conflict(
                "active saved conversation already exists; archived duplicate retained",
            ));
        }
        self.write_archive_recovery_journal(
            conversation_id,
            ArchiveRecoveryOperation::Restore,
            CatalogPayloadLayout::Directory,
        )?;
        let extraction_root = restore_temporary_path(self, conversation_id);
        if extraction_root.exists() {
            fs::remove_dir_all(&extraction_root)?;
        }
        fs::create_dir_all(&extraction_root)?;
        set_private_dir_permissions(&extraction_root)?;
        validate_archive(
            &archive_path(self, conversation_id),
            conversation_id,
            Some(&sidecar.manifest),
            true,
            Some(&extraction_root),
        )?;
        let extracted = extraction_root.join(conversation_id);
        if !extracted.is_dir() {
            return Err(TranscriptStoreError::invalid_args(
                "session archive did not contain its conversation directory",
            ));
        }
        crate::store::raw_frontier::verify_directory(&extracted, conversation_id)?;
        crate::store::restore_presentation_generation(&extracted, conversation_id)?;
        sync_extracted_directories(&extracted)?;
        fs::rename(&extracted, &active)?;
        set_private_dir_permissions(&active)?;
        File::open(&extraction_root)?.sync_all()?;
        File::open(&self.root)?.sync_all()?;
        let _ = fs::remove_dir_all(&extraction_root);
        self.upsert_catalog_from_active_files(conversation_id)?;
        remove_if_exists(&archive_path(self, conversation_id))?;
        remove_if_exists(&archive_sidecar_path(self, conversation_id))?;
        // The active payload and catalog are now durable. Leave a journal for
        // startup recovery rather than reporting a failed completed restore.
        let _ = self.remove_archive_recovery_journal(conversation_id);
        Ok(info_from_sidecar(sidecar))
    }

    /// Deletes one archived payload, sidecar, name record, and catalog row.
    pub fn delete_archived_session(&self, conversation_id: &str) -> Result<bool> {
        validate_conversation_id(conversation_id)?;
        let _lock = self.acquire_conversation_lock(conversation_id)?;
        let archive = archive_path(self, conversation_id);
        let sidecar = archive_sidecar_path(self, conversation_id);
        let existed = archive.exists() || sidecar.exists();
        if !existed {
            return Ok(false);
        }
        self.write_archive_recovery_journal(
            conversation_id,
            ArchiveRecoveryOperation::Delete,
            CatalogPayloadLayout::Directory,
        )?;
        remove_if_exists(&archive)?;
        remove_if_exists(&sidecar)?;
        if self.session_dir_path(conversation_id)?.is_dir()
            || self.legacy_transcript_path(conversation_id)?.is_file()
        {
            self.upsert_catalog_from_active_files(conversation_id)?;
        } else {
            self.remove_archived_session_name(conversation_id)?;
            let _ = self.remove_session_title_mirror(conversation_id);
            self.note_session_title_mirror_deleted(conversation_id);
            catalog::delete(self, conversation_id)?;
        }
        // Archive deletion and its catalog transition are durable. Recovery
        // can safely replay a retained journal if best-effort cleanup fails.
        let _ = self.remove_archive_recovery_journal(conversation_id);
        Ok(existed)
    }

    /// Reads bounded archived-session metadata without decompressing the archive.
    #[allow(
        dead_code,
        reason = "bounded archive details are consumed by the dependent resume browser work"
    )]
    pub fn inspect_archived_session(
        &self,
        conversation_id: &str,
    ) -> Result<Option<ArchivedSessionInfo>> {
        validate_conversation_id(conversation_id)?;
        let sidecar_path = archive_sidecar_path(self, conversation_id);
        if !sidecar_path.is_file() {
            return Ok(None);
        }
        read_sidecar(self, conversation_id)
            .map(info_from_sidecar)
            .map(Some)
    }

    /// Updates mutable naming metadata in one installed archive sidecar.
    pub(super) fn update_archived_session_name(
        &self,
        conversation_id: &str,
        name: Option<(&str, u64)>,
    ) -> Result<()> {
        validate_conversation_id(conversation_id)?;
        let sidecar_path = archive_sidecar_path(self, conversation_id);
        if !sidecar_path.is_file() {
            return Ok(());
        }
        let mut sidecar = read_sidecar(self, conversation_id)?;
        let (name, named_at_unix_seconds) = name
            .map(|(name, named_at)| (Some(name.to_string()), Some(named_at)))
            .unwrap_or((None, None));
        sidecar.manifest.name = name;
        sidecar.manifest.named_at_unix_seconds = named_at_unix_seconds;
        let temporary = temporary_sidecar_path(self, conversation_id);
        write_sidecar(&temporary, &sidecar)?;
        fs::rename(&temporary, &sidecar_path)?;
        set_private_file_permissions(&sidecar_path)
    }

    /// Repairs only operations named by the bounded recovery-journal directory.
    pub(super) fn recover_archive_transactions(&self) -> Result<()> {
        let recovery_directory = archive_recovery_directory(self);
        if !recovery_directory.is_dir() {
            return Ok(());
        }
        let mut journals = fs::read_dir(&recovery_directory)?
            .map(|entry| entry.map(|entry| entry.path()))
            .collect::<std::io::Result<Vec<_>>>()?;
        journals.sort();
        for path in journals {
            if path.extension().and_then(|value| value.to_str()) != Some("json") {
                continue;
            }
            let journal = read_archive_recovery_journal(self, &path)?;
            #[cfg(any(test, feature = "test-support"))]
            if let Some(barrier) = self
                .archive_recovery_read_barrier
                .lock()
                .map_err(|_| {
                    TranscriptStoreError::invalid_state("archive recovery test barrier poisoned")
                })?
                .take()
            {
                barrier.observed.send(()).map_err(|_| {
                    TranscriptStoreError::invalid_state(
                        "archive recovery test observer disconnected",
                    )
                })?;
                barrier
                    .resume
                    .recv_timeout(std::time::Duration::from_secs(10))
                    .map_err(|error| {
                        TranscriptStoreError::invalid_state(format!(
                            "archive recovery test barrier failed: {error}"
                        ))
                    })?;
            }
            let _lock = self.acquire_conversation_lock(&journal.conversation_id)?;
            // A live fork may have completed while recovery waited for this
            // conversation. Never replay the pre-lock compensation snapshot.
            if !path.exists() {
                continue;
            }
            let journal = read_archive_recovery_journal(self, &path)?;
            self.recover_archive_transaction(&journal)?;
            remove_if_exists(&path)?;
        }
        Ok(())
    }

    fn recover_archive_transaction(&self, journal: &ArchiveRecoveryJournal) -> Result<()> {
        let conversation_id = journal.conversation_id.as_str();
        match journal.operation {
            ArchiveRecoveryOperation::Archive => {
                let layout = payload_layout_from_name(&journal.payload_layout)?;
                let staged = staged_active_payload(self, conversation_id, layout)?;
                if let Ok(sidecar) = validate_installed_archive_payload(self, conversation_id) {
                    remove_staged_payload(&staged)?;
                    let candidate = candidate_from_sidecar(
                        sidecar,
                        self.archive_name_preferred(conversation_id)?,
                    );
                    catalog::upsert(
                        self,
                        &candidate,
                        candidate.archived_at_unix_seconds.unwrap_or_default(),
                    )?;
                } else {
                    remove_if_exists(&archive_path(self, conversation_id))?;
                    remove_if_exists(&archive_sidecar_path(self, conversation_id))?;
                    restore_staged_payload(&staged)?;
                    self.upsert_catalog_from_active_files(conversation_id)?;
                }
                remove_if_exists(&temporary_archive_path(self, conversation_id))?;
                remove_if_exists(&temporary_sidecar_path(self, conversation_id))?;
                remove_if_exists(&restore_temporary_path(self, conversation_id))?;
                remove_if_exists(&self.root.join(format!(".archive-source-{conversation_id}")))?;
            }
            ArchiveRecoveryOperation::Restore => {
                let active_exists = self.session_dir_path(conversation_id)?.is_dir()
                    || self.legacy_transcript_path(conversation_id)?.is_file();
                if active_exists {
                    crate::store::raw_frontier::verify_directory(
                        &self.session_dir_path(conversation_id)?,
                        conversation_id,
                    )?;
                    self.require_no_pending_presentation_append_locked(conversation_id)?;
                    // The restore journal still owns this destination. A restored
                    // image must already be settled, not acquire a new writer.
                    self.verify_restored_presentation(conversation_id)?;
                    File::open(&self.root)?.sync_all()?;
                    self.upsert_catalog_from_active_files(conversation_id)?;
                    let archive = archive_path(self, conversation_id);
                    let sidecar = archive_sidecar_path(self, conversation_id);
                    remove_if_exists(&archive)?;
                    remove_if_exists(&sidecar)?;
                }
                remove_if_exists(&restore_temporary_path(self, conversation_id))?;
            }
            ArchiveRecoveryOperation::Delete => {
                remove_if_exists(&archive_path(self, conversation_id))?;
                remove_if_exists(&archive_sidecar_path(self, conversation_id))?;
                if self.session_dir_path(conversation_id)?.is_dir()
                    || self.legacy_transcript_path(conversation_id)?.is_file()
                {
                    self.upsert_catalog_from_active_files(conversation_id)?;
                } else {
                    self.remove_archived_session_name(conversation_id)?;
                    let _ = self.remove_session_title_mirror(conversation_id);
                    self.note_session_title_mirror_deleted(conversation_id);
                    catalog::delete(self, conversation_id)?;
                }
            }
            ArchiveRecoveryOperation::DeleteActive => {
                remove_if_exists(&self.session_dir_path(conversation_id)?)?;
                remove_if_exists(&self.legacy_transcript_path(conversation_id)?)?;
                self.remove_archived_session_name(conversation_id)?;
                let _ = self.remove_session_title_mirror(conversation_id);
                self.note_session_title_mirror_deleted(conversation_id);
                catalog::delete(self, conversation_id)?;
                self.retire_deleted_startup_refusal_locked(conversation_id)?;
            }
            ArchiveRecoveryOperation::PromoteLegacy => {
                self.upsert_catalog_from_active_files(conversation_id)?;
            }
        }
        Ok(())
    }

    /// Begins a lifecycle mutation under its caller's conversation lock. Native
    /// staging/final owners must settle before deletion, archive, restore or
    /// legacy promotion can change the original physical destination.
    pub(super) fn write_archive_recovery_journal(
        &self,
        conversation_id: &str,
        operation: ArchiveRecoveryOperation,
        payload_layout: CatalogPayloadLayout,
    ) -> Result<()> {
        self.require_no_pending_presentation_append_locked(conversation_id)?;
        self.ensure_custody_receipts_settled_locked(conversation_id)?;
        let directory = archive_recovery_directory(self);
        fs::create_dir_all(&directory)?;
        set_private_dir_permissions(&directory)?;
        let journal = ArchiveRecoveryJournal {
            version: ARCHIVE_RECOVERY_VERSION,
            conversation_id: conversation_id.to_string(),
            operation,
            payload_layout: payload_layout.as_str().to_string(),
            delete_committed: false,
        };
        self.write_archive_recovery_journal_record(&journal)
    }

    /// Marks an active-delete journal replayable only as a completed tombstone.
    pub(super) fn mark_active_delete_journal_committed(&self, conversation_id: &str) -> Result<()> {
        let path = archive_recovery_journal_path(self, conversation_id);
        let mut journal = read_archive_recovery_journal(self, &path)?;
        if journal.operation != ArchiveRecoveryOperation::DeleteActive {
            return Err(TranscriptStoreError::invalid_state(
                "active deletion journal changed before commit",
            ));
        }
        journal.delete_committed = true;
        self.write_archive_recovery_journal_record(&journal)
    }

    /// Atomically writes one validated recovery journal record.
    fn write_archive_recovery_journal_record(
        &self,
        journal: &ArchiveRecoveryJournal,
    ) -> Result<()> {
        let directory = archive_recovery_directory(self);
        fs::create_dir_all(&directory)?;
        set_private_dir_permissions(&directory)?;
        let path = archive_recovery_journal_path(self, &journal.conversation_id);
        let temporary = path.with_extension("json.tmp");
        let bytes = serde_json::to_vec(&journal).map_err(|error| {
            TranscriptStoreError::invalid_args(format!(
                "archive recovery journal encode failed: {error}"
            ))
        })?;
        remove_if_exists(&temporary)?;
        let mut file = OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&temporary)?;
        file.write_all(&bytes)?;
        file.write_all(b"\n")?;
        file.sync_all()?;
        set_private_file_permissions(&temporary)?;
        fs::rename(&temporary, &path)?;
        set_private_file_permissions(&path)
    }

    pub(super) fn remove_archive_recovery_journal(&self, conversation_id: &str) -> Result<()> {
        #[cfg(any(test, feature = "test-support"))]
        if self
            .fail_archive_recovery_journal_removal
            .swap(false, std::sync::atomic::Ordering::SeqCst)
        {
            return Err(TranscriptStoreError::invalid_state(
                "injected archive recovery journal removal failure",
            ));
        }
        remove_if_exists(&archive_recovery_journal_path(self, conversation_id))
    }

    /// Rejects any retained lifecycle ownership before creating a fresh fork.
    /// Unlike healthy archived-session lookup, even a single corrupt archive,
    /// staging payload, or unresolved journal reserves this identity. This read
    /// runs under target ownership and precedes the fork compensation boundary.
    pub(super) fn fork_target_recovery_artifacts_exist(
        &self,
        conversation_id: &str,
    ) -> Result<bool> {
        validate_conversation_id(conversation_id)?;
        for path in [
            archive_recovery_journal_path(self, conversation_id),
            archive_recovery_journal_path(self, conversation_id).with_extension("json.tmp"),
            archive_path(self, conversation_id),
            archive_sidecar_path(self, conversation_id),
            temporary_archive_path(self, conversation_id),
            temporary_sidecar_path(self, conversation_id),
            restore_temporary_path(self, conversation_id),
            self.root.join(format!(".archive-stage-{conversation_id}")),
            self.root
                .join(format!(".archive-stage-{conversation_id}.tsv")),
            self.root.join(format!(".archive-source-{conversation_id}")),
        ] {
            match fs::symlink_metadata(path) {
                Ok(_) => return Ok(true),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(error.into()),
            }
        }
        Ok(false)
    }

    /// Reports an unfinished active deletion or provisional new-fork target.
    /// A fork writes this existing rollback intent only after proving target
    /// absence under its mutation lock. Until durable completion retires it,
    /// discovery and active replay must not expose the provisional payload.
    pub(super) fn active_delete_pending(&self, conversation_id: &str) -> Result<bool> {
        let path = archive_recovery_journal_path(self, conversation_id);
        Ok(
            read_optional_archive_recovery_journal(self, &path)?.is_some_and(|journal| {
                journal.operation == ArchiveRecoveryOperation::DeleteActive
                    && !journal.delete_committed
            }),
        )
    }

    /// Durably records compensation intent for an exclusively owned new target.
    /// The existing recovery owner deletes an interrupted fork; no new journal
    /// representation, source mutation, or historical effect replay is needed.
    pub(super) fn begin_fork_publication(&self, conversation_id: &str) -> Result<()> {
        self.write_archive_recovery_journal(
            conversation_id,
            ArchiveRecoveryOperation::DeleteActive,
            CatalogPayloadLayout::Directory,
        )?;
        File::open(archive_recovery_directory(self))?.sync_all()?;
        File::open(&self.root)?.sync_all()?;
        Ok(())
    }

    /// Makes a fully validated target durable before retiring its rollback fence.
    /// Callers still own the conversation lock and publish discovery metadata
    /// afterwards. A failure is compensated as a failed, newly owned fork.
    pub(super) fn complete_fork_publication(&self, conversation_id: &str) -> Result<()> {
        File::open(self.session_dir_path(conversation_id)?)?.sync_all()?;
        File::open(&self.root)?.sync_all()?;
        self.remove_archive_recovery_journal(conversation_id)?;
        File::open(archive_recovery_directory(self))?.sync_all()?;
        Ok(())
    }

    /// Retires a committed active-delete tombstone before a new payload reuses its id.
    ///
    /// Recovery journals are keyed by conversation id. Once a later write starts
    /// a new generation for that id, replaying the older delete would destroy the
    /// replacement payload. Other operation journals retain their ordinary
    /// recovery semantics until their own transaction completes.
    pub(super) fn retire_stale_active_delete_journal(&self, conversation_id: &str) -> Result<()> {
        let path = archive_recovery_journal_path(self, conversation_id);
        let Some(journal) = read_optional_archive_recovery_journal(self, &path)? else {
            return Ok(());
        };
        if journal.operation == ArchiveRecoveryOperation::DeleteActive && journal.delete_committed {
            fs::remove_file(&path)?;
        }
        Ok(())
    }

    /// Before writing replacement presentation rows, make an older delete's
    /// retirement durable. The caller holds the conversation lease. Sync even
    /// when the leaf is absent: an earlier attempt may have unlinked it but
    /// failed to sync. An unfinished fork intent is not retired here.
    pub(super) fn retire_active_delete_before_presentation(
        &self,
        conversation_id: &str,
    ) -> Result<()> {
        let directory = match OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
            .open(archive_recovery_directory(self))
        {
            Ok(directory) => directory,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(error.into()),
        };
        self.retire_stale_active_delete_journal(conversation_id)?;
        #[cfg(test)]
        if FAIL_PRESENTATION_DELETE_RETIREMENT_SYNC.with(|fail| fail.replace(false)) {
            return Err(std::io::Error::other(
                "injected presentation delete retirement sync failure",
            )
            .into());
        }
        directory.sync_all()?;
        Ok(())
    }
}

pub(super) fn archived_catalog_candidates(
    store: &AgentTranscriptStore,
) -> Result<Vec<CatalogCandidate>> {
    let directory = archive_directory(store);
    if !directory.is_dir() {
        return Ok(Vec::new());
    }
    let mut paths = fs::read_dir(directory)?
        .map(|entry| entry.map(|entry| entry.path()))
        .collect::<std::io::Result<Vec<_>>>()?;
    paths.sort();
    let mut candidates = Vec::new();
    for path in paths
        .into_iter()
        .filter(|path| path.extension().and_then(|value| value.to_str()) == Some("json"))
    {
        let Some(conversation_id) = path.file_stem().and_then(|value| value.to_str()) else {
            continue;
        };
        if validate_conversation_id(conversation_id).is_err()
            || store.root.join(conversation_id).is_dir()
            || store.legacy_transcript_path_for(conversation_id)?.is_file()
        {
            continue;
        }
        let sidecar = read_sidecar_path(store, &path)?;
        let archive = archive_path(store, &sidecar.manifest.conversation_id);
        if !archive.is_file() {
            continue;
        }
        if archive.metadata()?.len() != sidecar.archive_compressed_bytes {
            return Err(TranscriptStoreError::invalid_state(
                "session archive compressed size does not match its sidecar",
            ));
        }
        let name_preferred = store.archive_name_preferred(&sidecar.manifest.conversation_id)?;
        candidates.push(candidate_from_sidecar(sidecar, name_preferred));
    }
    Ok(candidates)
}

pub(super) fn archived_catalog_candidate(
    store: &AgentTranscriptStore,
    conversation_id: &str,
) -> Result<Option<CatalogCandidate>> {
    if !archived_payloads_exist(store, conversation_id)? {
        return Ok(None);
    }
    let name_preferred = store.archive_name_preferred(conversation_id)?;
    validate_installed_archive_payload(store, conversation_id)
        .map(|sidecar| candidate_from_sidecar(sidecar, name_preferred))
        .map(Some)
}

/// Returns whether one archived catalog row still has both authoritative files.
pub(super) fn archived_payloads_exist(
    store: &AgentTranscriptStore,
    conversation_id: &str,
) -> Result<bool> {
    validate_conversation_id(conversation_id)?;
    let archive = archive_path(store, conversation_id);
    let sidecar_path = archive_sidecar_path(store, conversation_id);
    if !archive.is_file() || !sidecar_path.is_file() {
        return Ok(false);
    }
    let sidecar = read_sidecar_path(store, &sidecar_path)?;
    Ok(archive.metadata()?.len() == sidecar.archive_compressed_bytes)
}

/// Fully verifies one installed archive when repair or crash recovery requires it.
fn validate_installed_archive_payload(
    store: &AgentTranscriptStore,
    conversation_id: &str,
) -> Result<ArchiveSidecar> {
    let sidecar = read_sidecar(store, conversation_id)?;
    verify_installed_archive(store, conversation_id, &sidecar)?;
    validate_archive(
        &archive_path(store, conversation_id),
        conversation_id,
        Some(&sidecar.manifest),
        false,
        None,
    )?;
    Ok(sidecar)
}

fn archive_directory(store: &AgentTranscriptStore) -> PathBuf {
    store.root.join(ARCHIVE_DIRECTORY_NAME)
}

fn archive_recovery_directory(store: &AgentTranscriptStore) -> PathBuf {
    store.root.join(ARCHIVE_RECOVERY_DIRECTORY_NAME)
}

fn archive_recovery_journal_path(store: &AgentTranscriptStore, conversation_id: &str) -> PathBuf {
    archive_recovery_directory(store).join(format!("{conversation_id}.json"))
}

/// An unexpected lookup or read error must not grant permission to write.
fn read_optional_archive_recovery_journal(
    store: &AgentTranscriptStore,
    path: &Path,
) -> Result<Option<ArchiveRecoveryJournal>> {
    match read_archive_recovery_journal(store, path) {
        Ok(journal) => Ok(Some(journal)),
        Err(error) if error.io_kind() == Some(std::io::ErrorKind::NotFound) => Ok(None),
        Err(error) => Err(error),
    }
}

fn read_archive_recovery_journal(
    store: &AgentTranscriptStore,
    path: &Path,
) -> Result<ArchiveRecoveryJournal> {
    let mut file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    if !file.metadata()?.is_file() {
        return Err(TranscriptStoreError::conflict(
            "archive recovery journal must be a regular file",
        ));
    }
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    let journal: ArchiveRecoveryJournal = serde_json::from_slice(&bytes).map_err(|error| {
        TranscriptStoreError::invalid_args(format!(
            "archive recovery journal decode failed: {error}"
        ))
    })?;
    if journal.version != ARCHIVE_RECOVERY_VERSION {
        return Err(TranscriptStoreError::invalid_args(
            "unsupported archive recovery journal version",
        ));
    }
    validate_conversation_id(&journal.conversation_id)?;
    payload_layout_from_name(&journal.payload_layout)?;
    if path != archive_recovery_journal_path(store, &journal.conversation_id) {
        return Err(TranscriptStoreError::invalid_args(
            "archive recovery journal filename does not match conversation id",
        ));
    }
    Ok(journal)
}

fn archive_path(store: &AgentTranscriptStore, conversation_id: &str) -> PathBuf {
    archive_directory(store).join(format!("{conversation_id}.tar.zst"))
}

fn archive_sidecar_path(store: &AgentTranscriptStore, conversation_id: &str) -> PathBuf {
    archive_directory(store).join(format!("{conversation_id}.json"))
}

fn temporary_archive_path(store: &AgentTranscriptStore, conversation_id: &str) -> PathBuf {
    archive_directory(store).join(format!(".{conversation_id}.tar.zst.tmp"))
}

fn temporary_sidecar_path(store: &AgentTranscriptStore, conversation_id: &str) -> PathBuf {
    archive_directory(store).join(format!(".{conversation_id}.json.tmp"))
}

fn restore_temporary_path(store: &AgentTranscriptStore, conversation_id: &str) -> PathBuf {
    store
        .root
        .join(format!(".archive-restore-{conversation_id}"))
}

fn staged_active_payload(
    store: &AgentTranscriptStore,
    conversation_id: &str,
    layout: CatalogPayloadLayout,
) -> Result<StagedActivePayload> {
    Ok(match layout {
        CatalogPayloadLayout::Directory => StagedActivePayload::Directory {
            staged: store.root.join(format!(".archive-stage-{conversation_id}")),
            active: store.root.join(conversation_id),
            legacy_staged: store
                .root
                .join(format!(".archive-stage-{conversation_id}.tsv")),
            legacy_active: store.legacy_transcript_path_for(conversation_id)?,
        },
        CatalogPayloadLayout::LegacyTsv => StagedActivePayload::Legacy {
            staged: store
                .root
                .join(format!(".archive-stage-{conversation_id}.tsv")),
            active: store.legacy_transcript_path_for(conversation_id)?,
            sidecar_staged: store.root.join(format!(".archive-stage-{conversation_id}")),
            sidecar_active: store.root.join(conversation_id),
        },
    })
}

fn manifest_from_record(
    record: &catalog::CatalogRecord,
    archived_at_unix_seconds: u64,
    named_at_unix_seconds: Option<u64>,
) -> ArchiveManifest {
    let session = &record.session;
    let summary = &session.summary;
    ArchiveManifest {
        version: ARCHIVE_FORMAT_VERSION,
        conversation_id: summary.conversation_id.clone(),
        archived_at_unix_seconds,
        entries: summary.entries,
        first_created_at_unix_seconds: summary.first_created_at_unix_seconds,
        last_created_at_unix_seconds: summary.last_created_at_unix_seconds,
        last_turn_id: summary.last_turn_id.clone(),
        agent_id: summary.agent_id.clone(),
        pane_id: summary.pane_id.clone(),
        directory: summary.directory.clone(),
        project_root: summary.project_root.clone(),
        initial_prompt: summary.initial_prompt.clone(),
        latest_user_prompt: summary.latest_user_prompt.clone(),
        name: session.name.clone(),
        named_at_unix_seconds,
        conversation_kind: conversation_kind_name(session.conversation_kind).to_string(),
        has_transcript: record.has_transcript,
        has_presentation: record.has_presentation,
        payload_layout: record.payload_layout.as_str().to_string(),
    }
}

fn candidate_from_sidecar(sidecar: ArchiveSidecar, name_preferred: bool) -> CatalogCandidate {
    let manifest = sidecar.manifest;
    CatalogCandidate {
        summary: summary_from_manifest(&manifest),
        name: manifest.name,
        named_at_unix_seconds: manifest.named_at_unix_seconds,
        name_preferred,
        conversation_kind: conversation_kind_from_name(&manifest.conversation_kind)
            .unwrap_or(AgentConversationKind::Root),
        has_transcript: manifest.has_transcript,
        has_presentation: manifest.has_presentation,
        payload_layout: payload_layout_from_name(&manifest.payload_layout)
            .unwrap_or(CatalogPayloadLayout::Directory),
        archived_at_unix_seconds: Some(manifest.archived_at_unix_seconds),
        archive_compressed_bytes: Some(sidecar.archive_compressed_bytes),
        archive_sha256: Some(sidecar.archive_sha256),
    }
}

fn info_from_sidecar(sidecar: ArchiveSidecar) -> ArchivedSessionInfo {
    let manifest = sidecar.manifest;
    ArchivedSessionInfo {
        conversation_id: manifest.conversation_id.clone(),
        archived_at_unix_seconds: manifest.archived_at_unix_seconds,
        compressed_bytes: sidecar.archive_compressed_bytes,
        sha256: sidecar.archive_sha256,
        summary: summary_from_manifest(&manifest),
        name: manifest.name,
        conversation_kind: conversation_kind_from_name(&manifest.conversation_kind)
            .unwrap_or(AgentConversationKind::Root),
    }
}

fn summary_from_manifest(manifest: &ArchiveManifest) -> ConversationSummary {
    ConversationSummary {
        conversation_id: manifest.conversation_id.clone(),
        entries: manifest.entries,
        first_created_at_unix_seconds: manifest.first_created_at_unix_seconds,
        last_created_at_unix_seconds: manifest.last_created_at_unix_seconds,
        last_turn_id: manifest.last_turn_id.clone(),
        agent_id: manifest.agent_id.clone(),
        pane_id: manifest.pane_id.clone(),
        directory: manifest.directory.clone(),
        project_root: manifest
            .project_root
            .clone()
            .or_else(|| super::store::saved_session_project_root(manifest.directory.as_deref())),
        initial_prompt: manifest.initial_prompt.clone(),
        latest_user_prompt: manifest.latest_user_prompt.clone(),
    }
}

fn conversation_kind_name(kind: AgentConversationKind) -> &'static str {
    match kind {
        AgentConversationKind::Root => "root",
        AgentConversationKind::Subagent => "subagent",
    }
}

fn conversation_kind_from_name(value: &str) -> Result<AgentConversationKind> {
    match value {
        "root" => Ok(AgentConversationKind::Root),
        "subagent" => Ok(AgentConversationKind::Subagent),
        _ => Err(TranscriptStoreError::invalid_args(
            "archive sidecar has invalid conversation kind",
        )),
    }
}

fn payload_layout_from_name(value: &str) -> Result<CatalogPayloadLayout> {
    match value {
        "directory" => Ok(CatalogPayloadLayout::Directory),
        "legacy-tsv" => Ok(CatalogPayloadLayout::LegacyTsv),
        _ => Err(TranscriptStoreError::invalid_args(
            "archive sidecar has invalid payload layout",
        )),
    }
}

fn read_sidecar(store: &AgentTranscriptStore, conversation_id: &str) -> Result<ArchiveSidecar> {
    read_sidecar_path(store, &archive_sidecar_path(store, conversation_id))
}

fn read_sidecar_path(store: &AgentTranscriptStore, path: &Path) -> Result<ArchiveSidecar> {
    let bytes = fs::read(path)?;
    let sidecar: ArchiveSidecar = serde_json::from_slice(&bytes).map_err(|error| {
        TranscriptStoreError::invalid_args(format!("archive sidecar decode failed: {error}"))
    })?;
    validate_sidecar(store, path, &sidecar)?;
    Ok(sidecar)
}

fn validate_sidecar(
    store: &AgentTranscriptStore,
    path: &Path,
    sidecar: &ArchiveSidecar,
) -> Result<()> {
    if sidecar.version != ARCHIVE_FORMAT_VERSION
        || sidecar.manifest.version != ARCHIVE_FORMAT_VERSION
    {
        return Err(TranscriptStoreError::invalid_args(
            "unsupported session archive version",
        ));
    }
    validate_conversation_id(&sidecar.manifest.conversation_id)?;
    if sidecar.manifest.archived_at_unix_seconds == 0
        || sidecar.archive_compressed_bytes == 0
        || !valid_sha256(&sidecar.archive_sha256)
    {
        return Err(TranscriptStoreError::invalid_args(
            "archive sidecar lifecycle metadata is invalid",
        ));
    }
    conversation_kind_from_name(&sidecar.manifest.conversation_kind)?;
    payload_layout_from_name(&sidecar.manifest.payload_layout)?;
    let expected = archive_sidecar_path(store, &sidecar.manifest.conversation_id);
    if path != expected {
        return Err(TranscriptStoreError::invalid_args(
            "archive sidecar filename does not match conversation id",
        ));
    }
    Ok(())
}

fn write_sidecar(path: &Path, sidecar: &ArchiveSidecar) -> Result<()> {
    remove_if_exists(path)?;
    let bytes = serde_json::to_vec(sidecar).map_err(|error| {
        TranscriptStoreError::invalid_args(format!("archive sidecar encode failed: {error}"))
    })?;
    let mut file = OpenOptions::new().create_new(true).write(true).open(path)?;
    file.write_all(&bytes)?;
    file.write_all(b"\n")?;
    file.sync_all()?;
    set_private_file_permissions(path)
}

fn build_archive(
    source: &Path,
    conversation_id: &str,
    manifest: &ArchiveManifest,
    output: &Path,
) -> Result<()> {
    let file = OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(output)?;
    set_private_file_permissions(output)?;
    let encoder = zstd::stream::Encoder::new(file, 3).map_err(|error| {
        TranscriptStoreError::invalid_state(format!("archive compression failed: {error}"))
    })?;
    let mut builder = tar::Builder::new(encoder);
    append_directory_header(&mut builder, Path::new(conversation_id))?;
    let mut entries = 1usize;
    let mut bytes = 0u64;
    append_source_tree(
        &mut builder,
        source,
        source,
        conversation_id,
        &mut entries,
        &mut bytes,
    )?;
    let manifest_bytes = serde_json::to_vec(manifest).map_err(|error| {
        TranscriptStoreError::invalid_args(format!("archive manifest encode failed: {error}"))
    })?;
    entries = entries.saturating_add(1);
    bytes = bytes.saturating_add(u64::try_from(manifest_bytes.len()).unwrap_or(u64::MAX));
    enforce_archive_bounds(entries, bytes)?;
    append_bytes(
        &mut builder,
        &Path::new(conversation_id).join(ARCHIVE_MANIFEST_FILE_NAME),
        &manifest_bytes,
    )?;
    let encoder = builder.into_inner().map_err(|error| {
        TranscriptStoreError::invalid_state(format!("archive tar finalization failed: {error}"))
    })?;
    let file = encoder.finish().map_err(|error| {
        TranscriptStoreError::invalid_state(format!(
            "archive compression finalization failed: {error}"
        ))
    })?;
    file.sync_all()?;
    Ok(())
}

fn append_source_tree<W: Write>(
    builder: &mut tar::Builder<W>,
    root: &Path,
    directory: &Path,
    conversation_id: &str,
    entries: &mut usize,
    bytes: &mut u64,
) -> Result<()> {
    let mut children = fs::read_dir(directory)?
        .map(|entry| entry.map(|entry| entry.path()))
        .collect::<std::io::Result<Vec<_>>>()?;
    children.sort();
    for path in children {
        let metadata = fs::symlink_metadata(&path)?;
        let relative = path.strip_prefix(root).map_err(|_| {
            TranscriptStoreError::invalid_state("archive source escaped its conversation directory")
        })?;
        if relative == Path::new(ARCHIVE_MANIFEST_FILE_NAME) {
            return Err(TranscriptStoreError::conflict(
                "active session contains reserved archive manifest filename",
            ));
        }
        let archive_path = Path::new(conversation_id).join(relative);
        *entries = entries.saturating_add(1);
        if metadata.is_dir() {
            enforce_archive_bounds(*entries, *bytes)?;
            append_directory_header(builder, &archive_path)?;
            append_source_tree(builder, root, &path, conversation_id, entries, bytes)?;
        } else if metadata.is_file() {
            *bytes = bytes.saturating_add(metadata.len());
            enforce_archive_bounds(*entries, *bytes)?;
            let mut file = File::open(&path)?;
            append_reader(builder, &archive_path, metadata.len(), &mut file)?;
        } else {
            return Err(TranscriptStoreError::invalid_args(
                "session archive source contains a link or special file",
            ));
        }
    }
    Ok(())
}

fn append_directory_header<W: Write>(builder: &mut tar::Builder<W>, path: &Path) -> Result<()> {
    let mut header = tar::Header::new_gnu();
    header.set_entry_type(tar::EntryType::Directory);
    header.set_size(0);
    header.set_mode(0o700);
    header.set_mtime(0);
    header.set_uid(0);
    header.set_gid(0);
    header.set_cksum();
    builder.append_data(&mut header, path, std::io::empty())?;
    Ok(())
}

fn append_bytes<W: Write>(builder: &mut tar::Builder<W>, path: &Path, bytes: &[u8]) -> Result<()> {
    let mut reader = bytes;
    append_reader(
        builder,
        path,
        u64::try_from(bytes.len()).unwrap_or(u64::MAX),
        &mut reader,
    )
}

fn append_reader<W: Write, R: Read>(
    builder: &mut tar::Builder<W>,
    path: &Path,
    size: u64,
    reader: &mut R,
) -> Result<()> {
    let mut header = tar::Header::new_gnu();
    header.set_entry_type(tar::EntryType::Regular);
    header.set_size(size);
    header.set_mode(0o600);
    header.set_mtime(0);
    header.set_uid(0);
    header.set_gid(0);
    header.set_cksum();
    builder.append_data(&mut header, path, reader)?;
    Ok(())
}

fn validate_archive(
    path: &Path,
    conversation_id: &str,
    expected_manifest: Option<&ArchiveManifest>,
    extract: bool,
    extraction_root: Option<&Path>,
) -> Result<()> {
    let file = File::open(path)?;
    let decoder = zstd::stream::read::Decoder::new(file).map_err(|error| {
        TranscriptStoreError::invalid_args(format!("archive decompression failed: {error}"))
    })?;
    let mut archive = tar::Archive::new(decoder);
    let mut entry_count = 0usize;
    let mut total_bytes = 0u64;
    let mut manifest = None;
    for entry in archive.entries()? {
        let mut entry = entry?;
        entry_count = entry_count.saturating_add(1);
        let size = entry.header().size()?;
        total_bytes = total_bytes.saturating_add(size);
        enforce_archive_bounds(entry_count, total_bytes)?;
        let entry_path = entry.path()?.into_owned();
        validate_archive_path(&entry_path, conversation_id)?;
        let entry_type = entry.header().entry_type();
        if !entry_type.is_dir() && !entry_type.is_file() {
            return Err(TranscriptStoreError::invalid_args(
                "session archive contains a link or special entry",
            ));
        }
        let manifest_path = Path::new(conversation_id).join(ARCHIVE_MANIFEST_FILE_NAME);
        if entry_path == manifest_path {
            if manifest.is_some() || !entry_type.is_file() {
                return Err(TranscriptStoreError::invalid_args(
                    "session archive manifest is invalid",
                ));
            }
            let mut bytes = Vec::new();
            entry.take(1024 * 1024).read_to_end(&mut bytes)?;
            manifest = Some(serde_json::from_slice::<ArchiveManifest>(&bytes).map_err(
                |error| {
                    TranscriptStoreError::invalid_args(format!(
                        "archive manifest decode failed: {error}"
                    ))
                },
            )?);
            continue;
        }
        if extract {
            let root = extraction_root.ok_or_else(|| {
                TranscriptStoreError::invalid_state("archive extraction root is missing")
            })?;
            install_archive_entry(root, &entry_path, entry_type, &mut entry)?;
        }
    }
    let manifest = manifest
        .ok_or_else(|| TranscriptStoreError::invalid_args("session archive manifest is missing"))?;
    if manifest.version != ARCHIVE_FORMAT_VERSION
        || manifest.conversation_id != conversation_id
        || expected_manifest
            .is_some_and(|expected| !archive_payload_manifests_match(expected, &manifest))
    {
        return Err(TranscriptStoreError::invalid_args(
            "session archive manifest does not match sidecar",
        ));
    }
    Ok(())
}

/// Compares immutable payload metadata while allowing names to change after archival.
fn archive_payload_manifests_match(left: &ArchiveManifest, right: &ArchiveManifest) -> bool {
    let mut left = left.clone();
    let mut right = right.clone();
    left.name = None;
    left.named_at_unix_seconds = None;
    right.name = None;
    right.named_at_unix_seconds = None;
    left == right
}

/// Extracted files have already been synced. Persist every containing name
/// before the active replacement can displace the only retained archive.
fn sync_extracted_directories(directory: &Path) -> Result<()> {
    for entry in fs::read_dir(directory)? {
        let entry = entry?;
        if entry.file_type()?.is_dir() {
            sync_extracted_directories(&entry.path())?;
        }
    }
    File::open(directory)?.sync_all()?;
    Ok(())
}

fn install_archive_entry<R: Read>(
    root: &Path,
    entry_path: &Path,
    entry_type: tar::EntryType,
    reader: &mut R,
) -> Result<()> {
    let destination = root.join(entry_path);
    if entry_type.is_dir() {
        fs::create_dir_all(&destination)?;
        set_private_dir_permissions(&destination)?;
        return Ok(());
    }
    let parent = destination
        .parent()
        .ok_or_else(|| TranscriptStoreError::invalid_args("archive entry has no parent"))?;
    fs::create_dir_all(parent)?;
    set_private_dir_permissions(parent)?;
    let mut output = OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(&destination)?;
    std::io::copy(reader, &mut output)?;
    output.sync_all()?;
    set_private_file_permissions(&destination)
}

pub(super) fn validate_archive_path(path: &Path, conversation_id: &str) -> Result<()> {
    if path.is_absolute() {
        return Err(TranscriptStoreError::invalid_args(
            "session archive contains an absolute path",
        ));
    }
    let mut components = path.components();
    match components.next() {
        Some(Component::Normal(value)) if value == conversation_id => {}
        _ => {
            return Err(TranscriptStoreError::invalid_args(
                "session archive has an unexpected top-level directory",
            ));
        }
    }
    if components.any(|component| !matches!(component, Component::Normal(_))) {
        return Err(TranscriptStoreError::invalid_args(
            "session archive contains path traversal",
        ));
    }
    Ok(())
}

fn enforce_archive_bounds(entries: usize, bytes: u64) -> Result<()> {
    if entries > MAX_ARCHIVE_ENTRIES {
        return Err(TranscriptStoreError::invalid_args(
            "session archive has too many entries",
        ));
    }
    if bytes > MAX_ARCHIVE_UNCOMPRESSED_BYTES {
        return Err(TranscriptStoreError::invalid_args(
            "session archive exceeds the uncompressed size limit",
        ));
    }
    Ok(())
}

fn archive_digest(path: &Path) -> Result<(u64, String)> {
    let mut file = File::open(path)?;
    let mut digest = Sha256::new();
    let mut buffer = [0u8; 64 * 1024];
    let mut bytes = 0u64;
    loop {
        let read = file.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        bytes = bytes.saturating_add(u64::try_from(read).unwrap_or(u64::MAX));
        digest.update(&buffer[..read]);
    }
    let sha256 = digest
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    Ok((bytes, sha256))
}

fn verify_installed_archive(
    store: &AgentTranscriptStore,
    conversation_id: &str,
    sidecar: &ArchiveSidecar,
) -> Result<()> {
    let path = archive_path(store, conversation_id);
    let (bytes, digest) = archive_digest(&path)?;
    if bytes != sidecar.archive_compressed_bytes || digest != sidecar.archive_sha256 {
        return Err(TranscriptStoreError::invalid_args(
            "session archive digest verification failed",
        ));
    }
    Ok(())
}

fn valid_sha256(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
}

fn restore_staged_payload(staged: &StagedActivePayload) -> Result<()> {
    match staged {
        StagedActivePayload::Directory {
            staged,
            active,
            legacy_staged,
            legacy_active,
        } => {
            if staged.exists() && !active.exists() {
                fs::rename(staged, active)?;
            }
            if legacy_staged.exists() && !legacy_active.exists() {
                fs::rename(legacy_staged, legacy_active)?;
            }
        }
        StagedActivePayload::Legacy {
            staged,
            active,
            sidecar_staged,
            sidecar_active,
        } => {
            if staged.exists() && !active.exists() {
                fs::rename(staged, active)?;
            }
            if sidecar_staged.exists() && !sidecar_active.exists() {
                fs::rename(sidecar_staged, sidecar_active)?;
            }
        }
    }
    Ok(())
}

fn remove_staged_payload(staged: &StagedActivePayload) -> Result<()> {
    match staged {
        StagedActivePayload::Directory {
            staged,
            legacy_staged,
            ..
        } => {
            if staged.exists() {
                fs::remove_dir_all(staged)?;
            }
            remove_if_exists(legacy_staged)?;
        }
        StagedActivePayload::Legacy {
            staged,
            sidecar_staged,
            ..
        } => {
            remove_if_exists(staged)?;
            remove_if_exists(sidecar_staged)?;
        }
    }
    Ok(())
}

/// Copies one existing session-sidecar tree into a temporary archive source.
fn copy_archive_source_tree(source: &Path, destination: &Path) -> Result<()> {
    for entry in fs::read_dir(source)? {
        let entry = entry?;
        let path = entry.path();
        let target = destination.join(entry.file_name());
        let metadata = fs::symlink_metadata(&path)?;
        if metadata.is_dir() {
            fs::create_dir(&target)?;
            set_private_dir_permissions(&target)?;
            copy_archive_source_tree(&path, &target)?;
        } else if metadata.is_file() {
            fs::copy(&path, &target)?;
            set_private_file_permissions(&target)?;
        } else {
            return Err(TranscriptStoreError::invalid_args(
                "legacy session sidecar contains a link or special file",
            ));
        }
    }
    Ok(())
}

fn remove_if_exists(path: &Path) -> Result<()> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_dir() => fs::remove_dir_all(path).map_err(Into::into),
        Ok(_) => fs::remove_file(path).map_err(Into::into),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error.into()),
    }
}
