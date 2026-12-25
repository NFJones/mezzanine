//! Durable placement of legacy raw-row occurrences, separate from source bytes.
//!
//! Unaccounted rows initially import from their original conversation/sequence.
//! Saved copies and resequencing persist that origin instead of deriving it from
//! the new position. The conversation mutation lease owns this SQLite projection;
//! it is user state, not a rebuildable catalog. Missing required state fails the
//! affected operation. Typed context records retain their own authoritative ID.
//!
//! A resequence writes its old/new byte digests and proposed mapping before the
//! raw-file rename. Recovery chooses only an exact old or new image, then retires
//! the intent transactionally. No text matching or guessed row alignment is used.

use super::{AgentTranscriptStore, encoding::encode_transcript_entry};
use crate::{Result, TranscriptStoreError};
use mez_agent::{
    ContextBlockOccurrenceId, TranscriptEntry, TranscriptRole, transcript::TranscriptContextRecord,
};
use rusqlite::{Connection, OpenFlags, OptionalExtension, params};
use rustix::fs::{AtFlags, FileType, Mode, OFlags, openat, statat, unlinkat};
use sha2::{Digest, Sha256};
#[cfg(unix)]
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::{collections::BTreeMap, fs, io::Read, path::Path};

mod costs;
pub use costs::TranscriptRowRecords;
mod execution;
pub(super) use execution::IndexedExecutionSource;
mod images;
pub(super) use images::IndexedRowImage;
pub(super) use images::forget_row_digests;

/// Model a pre-seal placement with no image for one original row. Deleting
/// an image from a sealed generation instead represents data loss.
#[cfg(any(test, feature = "test-support"))]
pub fn install_unindexed_row_fixture(connection: &mut Connection, sequence: u64) -> Result<()> {
    let tx = connection.transaction()?;
    forget_row_digests(&tx, Some(sequence))?;
    tx.commit()?;
    Ok(())
}

/// Exact archive sequence to original legacy occurrence for one frozen read.
pub type TranscriptRowOrigins = BTreeMap<u64, ContextBlockOccurrenceId>;

/// Private, versioned conversation payload; archives must retain it with history.
const FILE_NAME: &str = "row-origins.sqlite3";
const STAGING_FILE_NAME: &str = ".row-origins.sqlite3.new";

mod content_edit;
pub(super) use content_edit::ContentRowRevision;

/// Discards an interrupted staging file in the selected directory under the
/// conversation mutation lease. The ambient parent path is not used for removal.
fn discard_interrupted_row_origins_staging(directory: &fs::File) -> Result<()> {
    match statat(directory, STAGING_FILE_NAME, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(stat) => {
            if FileType::from_raw_mode(stat.st_mode) != FileType::RegularFile || stat.st_nlink != 1
            {
                return Err(TranscriptStoreError::conflict(
                    "transcript row origins staging requires a regular file with exactly one link",
                ));
            }
            unlinkat(directory, STAGING_FILE_NAME, AtFlags::empty())
                .map_err(std::io::Error::from)?;
        }
        Err(rustix::io::Errno::NOENT) => {}
        Err(error) => return Err(std::io::Error::from(error).into()),
    }
    Ok(())
}

/// Creates a private file in the selected directory without truncating an
/// entry that appears after cleanup. SQLite still opens the name separately.
fn create_row_origins_staging(directory: &fs::File) -> Result<fs::File> {
    let file = match openat(
        directory,
        STAGING_FILE_NAME,
        OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::from_raw_mode(0o600),
    ) {
        Ok(file) => fs::File::from(file),
        Err(rustix::io::Errno::EXIST) => {
            return Err(TranscriptStoreError::conflict(
                "transcript row origins staging appeared during initialization",
            ));
        }
        Err(error) => return Err(std::io::Error::from(error).into()),
    };
    file.set_permissions(fs::Permissions::from_mode(0o600))?;
    Ok(file)
}

/// Checks whether a name still selects the file created for initialization.
/// This is not an atomic rename precondition or a binding to SQLite's VFS.
fn check_initialized_row_origins_name(path: &Path, file: &fs::File) -> Result<()> {
    let changed = || {
        TranscriptStoreError::conflict("transcript row origins file changed during initialization")
    };
    let named = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Err(changed()),
        Err(error) => return Err(error.into()),
    };
    let opened = file.metadata()?;
    if !named.is_file()
        || named.nlink() != 1
        || opened.nlink() != 1
        || (named.dev(), named.ino()) != (opened.dev(), opened.ino())
    {
        return Err(changed());
    }
    Ok(())
}

/// Checks the directory name separately from the staging file's identity.
/// The directory descriptor anchors rename and sync, not SQLite's opens.
fn check_row_origins_directory(path: &Path, directory: &fs::File) -> Result<()> {
    let changed = || {
        TranscriptStoreError::conflict(
            "transcript row origins directory changed during initialization",
        )
    };
    let named = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Err(changed()),
        Err(error) => return Err(error.into()),
    };
    let opened = directory.metadata()?;
    if !named.is_dir() || (named.dev(), named.ino()) != (opened.dev(), opened.ino()) {
        return Err(changed());
    }
    Ok(())
}

/// Rejects pre-existing aliases before SQLite or its creation path opens them.
/// Missing files are valid. The caller holds the conversation lease;
/// this does not pin paths against out-of-band replacement.
pub(super) fn check_ordinary_placement_destination(directory: &Path) -> Result<()> {
    match fs::symlink_metadata(directory) {
        Ok(metadata) if metadata.is_dir() => {}
        Ok(_) => {
            return Err(TranscriptStoreError::conflict(
                "transcript placement directory is not a real directory",
            ));
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error.into()),
    }
    for name in [FILE_NAME, STAGING_FILE_NAME] {
        for suffix in ["", "-journal", "-wal", "-shm"] {
            let path = directory.join(format!("{name}{suffix}"));
            let metadata = match fs::symlink_metadata(&path) {
                Ok(metadata) => metadata,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                Err(error) => return Err(error.into()),
            };
            if !metadata.is_file() {
                return Err(TranscriptStoreError::conflict(
                    "ordinary transcript placement path is not a regular file",
                ));
            }
            #[cfg(unix)]
            if metadata.nlink() != 1 {
                return Err(TranscriptStoreError::conflict(
                    "ordinary transcript placement file does not have exactly one link",
                ));
            }
        }
    }
    Ok(())
}

impl AgentTranscriptStore {
    /// Establishes the namespace before acknowledging a new raw producer. A
    /// later saved fork can then read the source without changing its payloads.
    pub(super) fn ensure_row_origins_locked(&self, conversation: &str) -> Result<()> {
        self.open_row_origins_locked(conversation)?;
        self.require_row_origins_locked(conversation)?;
        Ok(())
    }

    /// Opens identity state under the caller's mutation lease. Validation alone
    /// never migrates metadata: unrelated admission/rollback may still fail.
    /// Callers exposing IDs or acknowledging raw source explicitly require the
    /// marker after the database is durable; interrupted marker writes retry it.
    pub(super) fn open_row_origins_locked(&self, conversation: &str) -> Result<Connection> {
        self.open_row_origins_impl(conversation, false, || Ok(()))
            .map(|(connection, _)| connection)
    }

    /// Opens placement during RAW writer setup, rechecking the original root
    /// and lease before SQLite I/O and before publishing a staged database.
    pub(super) fn open_row_origins_for_raw_writer(
        &self,
        conversation: &str,
        lease: &fs::File,
        check_root: &impl Fn() -> Result<()>,
    ) -> Result<()> {
        self.open_row_origins_impl(conversation, false, || {
            check_root()?;
            self.check_acquired_conversation_lock(conversation, lease)
        })
        .map(drop)
    }

    /// Retains the selected file across accounting and receipt retirement.
    /// This observes pathname selection; it does not bind SQLite's VFS I/O.
    pub(super) fn open_row_origins_with_selection_locked(
        &self,
        conversation: &str,
        lease: &fs::File,
        check_owner: &impl Fn() -> Result<()>,
    ) -> Result<(Connection, fs::File)> {
        let (connection, selected) = self.open_row_origins_impl(conversation, true, || {
            check_owner()?;
            self.check_acquired_conversation_lock(conversation, lease)
        })?;
        let selected = selected.ok_or_else(|| {
            TranscriptStoreError::invalid_state("row origins selection was not retained")
        })?;
        Ok((connection, selected))
    }

    fn open_row_origins_impl(
        &self,
        conversation: &str,
        retain_selection: bool,
        check_owner: impl Fn() -> Result<()>,
    ) -> Result<(Connection, Option<fs::File>)> {
        check_owner()?;
        let directory = self.row_origins_directory_locked(conversation)?;
        let path = directory.join(FILE_NAME);
        let published = if !path.exists() {
            if self.row_origins_required_locked(conversation)? {
                return Err(TranscriptStoreError::invalid_state(
                    "required transcript row origins are missing",
                ));
            }
            let parent = fs::File::from(
                rustix::fs::open(
                    &directory,
                    rustix::fs::OFlags::RDONLY
                        | rustix::fs::OFlags::DIRECTORY
                        | rustix::fs::OFlags::NOFOLLOW
                        | rustix::fs::OFlags::CLOEXEC,
                    rustix::fs::Mode::empty(),
                )
                .map_err(std::io::Error::from)?,
            );
            check_row_origins_directory(&directory, &parent)?;
            let temporary = directory.join(STAGING_FILE_NAME);
            discard_interrupted_row_origins_staging(&parent)?;
            #[cfg(test)]
            {
                let barrier = self.row_origins_creation_barrier.lock().unwrap().take();
                if let Some(barrier) = barrier {
                    barrier.observed.send(()).unwrap();
                    barrier
                        .resume
                        .recv_timeout(std::time::Duration::from_secs(10))
                        .unwrap();
                }
            }
            check_row_origins_directory(&directory, &parent)?;
            // A companion can appear after the initial directory check. Refuse
            // it before creating the staging image or starting SQLite I/O.
            check_ordinary_placement_destination(&directory)?;
            check_owner()?;
            let staging = create_row_origins_staging(&parent)?;
            check_row_origins_directory(&directory, &parent)?;
            check_initialized_row_origins_name(&temporary, &staging)?;
            let connection = Connection::open_with_flags(
                &temporary,
                OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
            )?;
            check_row_origins_directory(&directory, &parent)?;
            check_initialized_row_origins_name(&temporary, &staging)?;
            connection.execute_batch(
                "PRAGMA synchronous=FULL;
                 BEGIN IMMEDIATE;
                 PRAGMA user_version=2;
                 CREATE TABLE origin_meta (singleton INTEGER PRIMARY KEY CHECK(singleton=1), namespace TEXT NOT NULL);
                 CREATE TABLE origins (sequence TEXT PRIMARY KEY, origin TEXT NOT NULL);
                 CREATE TABLE row_costs (origin TEXT PRIMARY KEY, record TEXT NOT NULL);
                 CREATE TABLE rewrite_intent (singleton INTEGER PRIMARY KEY CHECK(singleton=1), old_digest BLOB NOT NULL, new_digest BLOB NOT NULL, namespace TEXT NOT NULL);
                 CREATE TABLE rewrite_origins (sequence TEXT PRIMARY KEY, origin TEXT NOT NULL);",
            )?;
            connection.execute("INSERT INTO origin_meta VALUES (1, ?1)", [conversation])?;
            connection.execute_batch("COMMIT;")?;
            drop(connection);
            #[cfg(test)]
            {
                let barrier = self.row_origins_publication_barrier.lock().unwrap().take();
                if let Some(barrier) = barrier {
                    barrier.observed.send(()).unwrap();
                    barrier
                        .resume
                        .recv_timeout(std::time::Duration::from_secs(10))
                        .unwrap();
                }
            }
            // The live name may have appeared while SQLite built the staging
            // image. Keep that entry and leave staging for the existing retry
            // path rather than silently replacing the live database.
            check_row_origins_directory(&directory, &parent)?;
            check_initialized_row_origins_name(&temporary, &staging)?;
            check_ordinary_placement_destination(&directory)?;
            check_owner()?;
            match rustix::fs::renameat_with(
                &parent,
                STAGING_FILE_NAME,
                &parent,
                FILE_NAME,
                rustix::fs::RenameFlags::NOREPLACE,
            ) {
                Ok(()) => {}
                Err(rustix::io::Errno::EXIST) => {
                    return Err(TranscriptStoreError::conflict(
                        "transcript row origins destination appeared during initialization",
                    ));
                }
                Err(error) => return Err(std::io::Error::from(error).into()),
            }
            parent.sync_all()?;
            check_row_origins_directory(&directory, &parent)?;
            check_initialized_row_origins_name(&path, &staging)?;
            Some((parent, staging))
        } else {
            None
        };
        let selected = if retain_selection && published.is_none() {
            let file = fs::File::from(
                rustix::fs::open(
                    &path,
                    OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
                    Mode::empty(),
                )
                .map_err(std::io::Error::from)?,
            );
            check_initialized_row_origins_name(&path, &file)?;
            Some(file)
        } else {
            None
        };
        check_owner()?;
        let connection = Connection::open_with_flags(
            &path,
            OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        if let Some((parent, staging)) = &published {
            check_row_origins_directory(&directory, parent)?;
            check_initialized_row_origins_name(&path, staging)?;
        } else if let Some(file) = &selected {
            check_initialized_row_origins_name(&path, file)?;
        }
        Self::validate_placement_schema(&connection)?;
        connection.execute_batch("PRAGMA synchronous=FULL;")?;
        let selected = if retain_selection {
            selected.or_else(|| published.map(|(_, staging)| staging))
        } else {
            None
        };
        Ok((connection, selected))
    }

    pub(crate) fn validate_placement_schema(connection: &Connection) -> Result<()> {
        let version: u32 = connection.query_row("PRAGMA user_version", [], |row| row.get(0))?;
        if !matches!(version, 1..=6) {
            return Err(TranscriptStoreError::invalid_state(
                "unsupported transcript row origins version",
            ));
        }
        let (images, image_meta): (bool, bool) = connection.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='row_digests'), EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='row_digest_meta')",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        if images != (version >= 4) || image_meta != (version >= 4) {
            return Err(TranscriptStoreError::invalid_state(
                "transcript row fingerprint schema conflicts with its version",
            ));
        }
        let execution: bool = connection.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='execution_sources')",
            [],
            |row| row.get(0),
        )?;
        if execution != (version >= 5) {
            return Err(TranscriptStoreError::invalid_state(
                "transcript execution source schema conflicts with its version",
            ));
        }
        if version >= 4 {
            let required: u32 = connection.query_row(
                "SELECT initial_required FROM row_digest_meta WHERE singleton=1",
                [],
                |row| row.get(0),
            )?;
            let inherited: bool = connection.query_row(
                "SELECT EXISTS(SELECT 1 FROM initial_inheritance WHERE singleton=1)",
                [],
                |row| row.get(0),
            )?;
            if required > 1 || inherited != (required == 1) {
                return Err(TranscriptStoreError::invalid_state(
                    "transcript inherited accounting requirement is inconsistent",
                ));
            }
        }
        let namespace: String = connection.query_row(
            "SELECT namespace FROM origin_meta WHERE singleton=1",
            [],
            |row| row.get(0),
        )?;
        ContextBlockOccurrenceId::for_legacy_archive_row(&namespace, 1, 0)?;
        Ok(())
    }

    /// Checks the original identity state without initializing a new database.
    /// Unsealed rows need an exact retained receipt or an existing fingerprint.
    pub(super) fn check_revalidation_origins_locked(
        &self,
        conversation: &str,
        committed: u64,
        interrupted: bool,
        receipt_covers: impl FnMut(u64) -> bool,
    ) -> Result<()> {
        self.check_revalidation_origin_chain_locked(
            conversation,
            committed,
            interrupted,
            receipt_covers,
            None,
        )
    }

    /// Also qualifies the prospective occurrence placements before a receipt
    /// can write. Existing placement and authored identity remain authoritative.
    pub(super) fn check_revalidation_origin_chain_locked(
        &self,
        conversation: &str,
        committed: u64,
        interrupted: bool,
        mut receipt_covers: impl FnMut(u64) -> bool,
        proposed: Option<&BTreeMap<u64, (&TranscriptEntry, Option<ContextBlockOccurrenceId>)>>,
    ) -> Result<()> {
        let directory = self.root.join(conversation);
        check_ordinary_placement_destination(&directory)?;
        let path = directory.join(FILE_NAME);
        let db = if path.try_exists()? {
            let db = Connection::open_with_flags(
                path,
                OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NOFOLLOW,
            )?;
            Self::validate_placement_schema(&db)?;
            let rewrite: bool =
                db.query_row("SELECT EXISTS(SELECT 1 FROM rewrite_intent)", [], |row| {
                    row.get(0)
                })?;
            if rewrite {
                return Err(TranscriptStoreError::conflict(
                    "row-origin rewrite must be resolved before revalidation",
                ));
            }
            Some(db)
        } else {
            if self.row_origins_required_locked(conversation)? {
                return Err(TranscriptStoreError::conflict(
                    "required row-origin state is missing",
                ));
            }
            None
        };
        let mut placements = BTreeMap::new();
        let mut record_placement = |origin, sequence| {
            if placements
                .insert(origin, sequence)
                .is_some_and(|prior| prior != sequence)
            {
                return Err(TranscriptStoreError::conflict(
                    "one occurrence has multiple original placements",
                ));
            }
            Ok(())
        };
        if let Some(db) = &db {
            let version: u32 = db.query_row("PRAGMA user_version", [], |row| row.get(0))?;
            let sources = [
                (1, "SELECT sequence, origin FROM origins"),
                (4, "SELECT sequence, origin FROM row_digests"),
                (5, "SELECT sequence, origin FROM execution_sources"),
            ];
            for (_, sql) in sources.into_iter().filter(|(since, _)| *since <= version) {
                let mut query = db.prepare(sql)?;
                let mut rows = query.query([])?;
                while let Some(row) = rows.next()? {
                    let sequence: String = row.get(0)?;
                    let sequence = sequence.parse::<u64>().ok()
                        .filter(|n| *n > 0 && *n <= committed && n.to_string() == sequence)
                        .ok_or_else(|| TranscriptStoreError::conflict(
                            "committed row identity is invalid or extends beyond the available archive",
                        ))?;
                    let origin = ContextBlockOccurrenceId::try_from(row.get::<_, String>(1)?)?;
                    record_placement(origin, sequence)?;
                }
            }
        }
        // Interrupted sealed RAW was verified through its committed cut by the
        // checked suffix preflight. The final scan verifies the settled cut.
        let sealed = interrupted || self.sealed_reader(conversation)?.is_some();
        let namespace: String = match &db {
            Some(db) => db.query_row(
                "SELECT namespace FROM origin_meta WHERE singleton=1",
                [],
                |row| row.get(0),
            )?,
            None => conversation.to_owned(),
        };
        let mut checked = Ok(());
        let mut observe = |row: TranscriptEntry| {
            if checked.is_err() {
                return;
            }
            checked = (|| {
                let authored = authored_origin(&row)?;
                let mut stored = None;
                if let Some(db) = &db {
                    let origin: Option<String> = db
                        .query_row(
                            "SELECT origin FROM origins WHERE sequence=?1",
                            [row.sequence.to_string()],
                            |value| value.get(0),
                        )
                        .optional()?;
                    if let Some(origin) = origin {
                        let origin = ContextBlockOccurrenceId::try_from(origin)?;
                        if authored.is_some_and(|authored| authored != origin) {
                            return Err(TranscriptStoreError::conflict(
                                "authored row origin changed",
                            ));
                        }
                        stored = Some(origin);
                    }
                }
                let candidate = proposed
                    .and_then(|proposed| proposed.get(&row.sequence))
                    .and_then(|(_, origin)| *origin);
                if let Some(candidate) = candidate
                    && stored
                        .or(authored)
                        .is_some_and(|existing| existing != candidate)
                {
                    return Err(TranscriptStoreError::conflict(
                        "receipt changes original row placement",
                    ));
                }
                let origin = stored.or(authored).or(candidate).map_or_else(
                    || {
                        ContextBlockOccurrenceId::for_legacy_archive_row(
                            &namespace,
                            row.sequence,
                            0,
                        )
                    },
                    Ok,
                )?;
                record_placement(origin, row.sequence)?;
                if sealed {
                    return Ok(());
                }
                if let Some(db) = &db
                    && !self
                        .read_indexed_row_origins(db, conversation, std::slice::from_ref(&row))?
                        .is_empty()
                {
                    return Ok(());
                }
                if receipt_covers(row.sequence) {
                    return Ok(());
                }
                Err(TranscriptStoreError::conflict(
                    "committed row has no exact receipt or durable image for revalidation",
                ))
            })();
        };
        let count = if committed == 0 {
            0
        } else if interrupted {
            Self::visit_validated_transcript(
                conversation,
                self.revalidation_committed_reader(conversation)?,
                &mut observe,
            )?
        } else {
            let file =
                self.reconciliation_reader(conversation, &self.selected_raw_path(conversation)?)?;
            Self::visit_validated_transcript(conversation, file, &mut observe)?
        };
        checked?;
        if count != committed {
            return Err(TranscriptStoreError::conflict(
                "archive frontier changed during origin validation",
            ));
        }
        if let Some(proposed) = proposed {
            for (&sequence, &(row, candidate)) in proposed.range(committed.saturating_add(1)..) {
                let authored = authored_origin(row)?;
                if let (Some(authored), Some(candidate)) = (authored, candidate)
                    && authored != candidate
                {
                    return Err(TranscriptStoreError::conflict(
                        "receipt changes authored row placement",
                    ));
                }
                let origin = authored.or(candidate).map_or_else(
                    || ContextBlockOccurrenceId::for_legacy_archive_row(&namespace, sequence, 0),
                    Ok,
                )?;
                record_placement(origin, sequence)?;
            }
        }
        Ok(())
    }

    /// Binds effective occurrence placement, whether implicit in the archive
    /// or stored in SQLite. Normalization may materialize the same identities
    /// but may not replace them or change their namespace.
    pub(super) fn revalidation_placement_digest_locked(
        &self,
        conversation: &str,
        through: u64,
        bind_namespace: bool,
        interrupted: bool,
        proposed_origin: impl Fn(u64) -> Option<ContextBlockOccurrenceId>,
    ) -> Result<([u8; 32], bool)> {
        let directory = self.root.join(conversation);
        check_ordinary_placement_destination(&directory)?;
        let path = directory.join(FILE_NAME);
        let mut digest = Sha256::new();
        digest.update(b"mez-revalidated-placement-v2\0");
        let db = if path.try_exists()? {
            let db = Connection::open_with_flags(
                path,
                OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NOFOLLOW,
            )?;
            Self::validate_placement_schema(&db)?;
            Some(db)
        } else {
            if bind_namespace || self.row_origins_required_locked(conversation)? {
                return Err(TranscriptStoreError::conflict(
                    "original row-origin database is missing",
                ));
            }
            None
        };
        let namespace: String = match &db {
            Some(db) => db.query_row(
                "SELECT namespace FROM origin_meta WHERE singleton=1",
                [],
                |row| row.get(0),
            )?,
            None => conversation.to_owned(),
        };
        digest.update((namespace.len() as u64).to_le_bytes());
        digest.update(namespace.as_bytes());
        if through == 0 {
            return Ok((digest.finalize().into(), db.is_some()));
        }
        let mut query = db
            .as_ref()
            .map(|db| db.prepare("SELECT origin FROM origins WHERE sequence=?1"))
            .transpose()?;
        let mut result = Ok(());
        let mut observe = |row: TranscriptEntry| {
            if row.sequence > through || result.is_err() {
                return;
            }
            result = (|| {
                let stored: Option<String> = match &mut query {
                    Some(query) => query
                        .query_row([row.sequence.to_string()], |r| r.get(0))
                        .optional()?,
                    None => None,
                };
                let authored = authored_origin(&row)?;
                let origin = match (stored, authored) {
                    (Some(stored), authored) => {
                        let origin = ContextBlockOccurrenceId::try_from(stored)?;
                        if authored.is_some_and(|authored| authored != origin) {
                            return Err(TranscriptStoreError::conflict(
                                "authored row origin changed",
                            ));
                        }
                        origin
                    }
                    (None, Some(origin)) => origin,
                    (None, None) => ContextBlockOccurrenceId::for_legacy_archive_row(
                        &namespace,
                        row.sequence,
                        0,
                    )?,
                };
                if proposed_origin(row.sequence).is_some_and(|proposed| proposed != origin) {
                    return Err(TranscriptStoreError::conflict(
                        "receipt changes a verified startup occurrence placement",
                    ));
                }
                let origin = String::from(origin);
                digest.update(row.sequence.to_le_bytes());
                digest.update((origin.len() as u64).to_le_bytes());
                digest.update(origin.as_bytes());
                Ok(())
            })();
        };
        let count = if interrupted {
            Self::visit_validated_transcript(
                conversation,
                self.revalidation_committed_reader(conversation)?,
                &mut observe,
            )?
        } else {
            Self::visit_validated_transcript(
                conversation,
                self.history_reader(conversation)?,
                &mut observe,
            )?
        };
        result?;
        if count < through {
            return Err(TranscriptStoreError::conflict(
                "verified row placement is incomplete",
            ));
        }
        Ok((digest.finalize().into(), db.is_some()))
    }

    /// Resolves only the checked logical window. Unmapped rows use the durable
    /// current namespace; persisted overrides describe survivors and saved copies.
    pub(super) fn transcript_row_origins_locked(
        &self,
        conversation: &str,
        rows: &[TranscriptEntry],
    ) -> Result<TranscriptRowOrigins> {
        if rows.is_empty() {
            return Ok(BTreeMap::new());
        }
        let connection = self.open_row_origins_locked(conversation)?;
        let namespace: String = connection.query_row(
            "SELECT namespace FROM origin_meta WHERE singleton=1",
            [],
            |row| row.get(0),
        )?;
        let mut select =
            connection.prepare_cached("SELECT origin FROM origins WHERE sequence=?1")?;
        let mut origins = BTreeMap::new();
        for row in rows {
            if row.conversation_id != conversation {
                return Err(TranscriptStoreError::invalid_state(
                    "transcript row origin conversation mismatch",
                ));
            }
            let stored: Option<String> = select
                .query_row([row.sequence.to_string()], |value| value.get(0))
                .optional()?;
            let origin = match (stored, authored_origin(row)?) {
                (Some(origin), authored) => {
                    let origin = ContextBlockOccurrenceId::try_from(origin)?;
                    if authored.is_some_and(|authored| authored != origin) {
                        return Err(TranscriptStoreError::conflict(
                            "transcript authored row origin changed",
                        ));
                    }
                    origin
                }
                (None, Some(origin)) => origin,
                (None, None) => {
                    ContextBlockOccurrenceId::for_legacy_archive_row(&namespace, row.sequence, 0)?
                }
            };
            origins.insert(row.sequence, origin);
        }
        self.require_row_origins_locked(conversation)?;
        Ok(origins)
    }

    /// A covered carrier still belongs to its original authored occurrence.
    /// Validate the selected claim even when no carrier row is rendered; never
    /// manufacture an entry to reuse the ordinary projection API.
    pub(super) fn validate_stable_carrier_origin_locked(
        &self,
        conversation: &str,
        sequence: u64,
        expected: ContextBlockOccurrenceId,
    ) -> Result<()> {
        let connection = self.open_row_origins_locked(conversation)?;
        let stored: Option<String> = connection
            .query_row(
                "SELECT origin FROM origins WHERE sequence=?1",
                [sequence.to_string()],
                |row| row.get(0),
            )
            .optional()?;
        if let Some(stored) = stored
            && ContextBlockOccurrenceId::try_from(stored)? != expected
        {
            return Err(TranscriptStoreError::conflict(
                "stable snapshot carrier origin changed",
            ));
        }
        self.require_row_origins_locked(conversation)
    }

    /// Pins the original occurrence before a semantic edit replaces its source.
    /// Losing/revising a cache cannot lose identity, and a replacement typed
    /// record cannot claim a different occurrence at this existing row position.
    pub(super) fn preserve_edited_row_origin_locked(
        &self,
        original: &TranscriptEntry,
        updated: &TranscriptEntry,
    ) -> Result<()> {
        let origins = self.transcript_row_origins_locked(
            &original.conversation_id,
            std::slice::from_ref(original),
        )?;
        let origin = origins.get(&original.sequence).copied().ok_or_else(|| {
            TranscriptStoreError::invalid_state("edited transcript row origin is missing")
        })?;
        if authored_origin(updated)?.is_some_and(|authored| authored != origin) {
            return Err(TranscriptStoreError::conflict(
                "transcript edit cannot replace row occurrence",
            ));
        }
        let mut connection = self.open_row_origins_locked(&original.conversation_id)?;
        let transaction = connection.transaction()?;
        transaction.execute(
            "INSERT INTO origins VALUES (?1, ?2) ON CONFLICT(sequence) DO UPDATE SET origin=excluded.origin",
            params![original.sequence.to_string(), String::from(origin)],
        )?;
        forget_row_digests(&transaction, Some(original.sequence))?;
        transaction.commit()?;
        Ok(())
    }

    /// Installs a complete inherited mapping while the unpublished fork target
    /// remains under its existing compensation owner. Future rows use a fresh
    /// namespace, so they cannot reuse an inherited or deleted occurrence.
    pub(super) fn install_fork_row_origins_locked(
        &self,
        conversation: &str,
        origins: &TranscriptRowOrigins,
    ) -> Result<()> {
        let mut connection = self.open_row_origins_locked(conversation)?;
        let transaction = connection.transaction()?;
        transaction.execute("DELETE FROM origins", [])?;
        forget_row_digests(&transaction, None)?;
        insert_origins(&transaction, "INSERT INTO origins VALUES (?1, ?2)", origins)?;
        transaction.execute(
            "UPDATE origin_meta SET namespace=?1 WHERE singleton=1",
            [String::from(ContextBlockOccurrenceId::allocate())],
        )?;
        transaction.commit()?;
        self.require_row_origins_locked(conversation)?;
        Ok(())
    }

    /// Stages an exact resequence alongside the already synced raw temporary
    /// image. A failure leaves an intent recoverable under the next owner lease.
    pub(super) fn prepare_row_origins_rewrite_locked(
        &self,
        conversation: &str,
        old_path: &Path,
        rows: &[TranscriptEntry],
        origins: &TranscriptRowOrigins,
    ) -> Result<()> {
        if rows.len() != origins.len()
            || rows.iter().any(|row| !origins.contains_key(&row.sequence))
        {
            return Err(TranscriptStoreError::invalid_state(
                "incomplete transcript resequence origins",
            ));
        }
        let mut digest = Sha256::new();
        for row in rows {
            digest.update(encode_transcript_entry(row)?.as_bytes());
            digest.update(b"\n");
        }
        let new_digest = digest.finalize().to_vec();
        let old_digest = file_digest(old_path)?;
        let mut connection = self.open_row_origins_locked(conversation)?;
        let transaction = connection.transaction()?;
        transaction.execute("DELETE FROM rewrite_origins", [])?;
        insert_origins(
            &transaction,
            "INSERT INTO rewrite_origins VALUES (?1, ?2)",
            origins,
        )?;
        transaction.execute(
            "INSERT INTO rewrite_intent VALUES (1, ?1, ?2, ?3)",
            params![
                old_digest,
                new_digest,
                String::from(ContextBlockOccurrenceId::allocate())
            ],
        )?;
        transaction.commit()?;
        Ok(())
    }

    /// Stages an interrupted rewrite before RAW replacement in a generated store.
    #[cfg(feature = "test-support")]
    pub fn stage_uninstalled_row_origins_rewrite_for_tests(
        &self,
        conversation: &str,
    ) -> Result<()> {
        let _lease = self.acquire_conversation_lock(conversation)?;
        let raw = self.existing_transcript_path_for(conversation)?;
        self.prepare_row_origins_rewrite_locked(conversation, &raw, &[], &BTreeMap::new())
    }

    /// Reconciles an interrupted rename without creating identity state for an
    /// untouched conversation. Unexpected images refuse only this conversation;
    /// they cannot be repaired by reassigning IDs or silently deleting the intent.
    /// Returns whether the caller settled an earlier rewrite intent.
    pub(super) fn recover_row_origins_rewrite_locked(&self, conversation: &str) -> Result<bool> {
        let path = self.root.join(conversation).join(FILE_NAME);
        if !path.exists() {
            if self.row_origins_required_locked(conversation)? {
                return Err(TranscriptStoreError::invalid_state(
                    "required transcript row origins are missing",
                ));
            }
            return Ok(false);
        }
        let mut connection = self.open_row_origins_locked(conversation)?;
        let intent: Option<(Vec<u8>, Vec<u8>, String)> = connection
            .query_row(
                "SELECT old_digest, new_digest, namespace FROM rewrite_intent WHERE singleton=1",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()?;
        let Some((old, new, namespace)) = intent else {
            return Ok(false);
        };
        ContextBlockOccurrenceId::for_legacy_archive_row(&namespace, 1, 0)?;
        // The intent authenticates either side of the atomic replacement.
        let actual = file_digest(&self.selected_raw_path(conversation)?)?;
        if actual != old && actual != new {
            return Err(TranscriptStoreError::conflict(
                "transcript row origins rewrite source changed",
            ));
        }
        let transaction = connection.transaction()?;
        if actual == new {
            transaction.execute_batch(
                "DELETE FROM origins; INSERT INTO origins SELECT * FROM rewrite_origins;",
            )?;
            transaction.execute(
                "UPDATE origin_meta SET namespace=?1 WHERE singleton=1",
                [namespace],
            )?;
            let version: u32 =
                transaction.query_row("PRAGMA user_version", [], |row| row.get(0))?;
            if matches!(version, 2..=6) {
                transaction.execute(
                    "DELETE FROM row_costs WHERE origin NOT IN (SELECT origin FROM origins)",
                    [],
                )?;
            }
            forget_row_digests(&transaction, None)?;
        }
        transaction.execute_batch("DELETE FROM rewrite_origins; DELETE FROM rewrite_intent;")?;
        transaction.commit()?;
        Ok(true)
    }
}

/// Check the logical image when a producer published one. Imported legacy
/// frames need not have one, and validation must not invent an occurrence.
pub(crate) fn verify_frame_image(db: &Connection, row: &TranscriptEntry) -> Result<()> {
    if let Some((origin, digest)) = images::indexed_row(db, row.sequence)? {
        let actual: String = Sha256::digest(encode_transcript_entry(row)?.as_bytes())
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        if actual != digest || authored_origin(row)?.is_some_and(|id| id != origin) {
            return Err(TranscriptStoreError::conflict(
                "sealed row placement or image changed",
            ));
        }
    }
    Ok(())
}

/// Writes structurally indexed IDs without an integer narrowing or text match.
fn insert_origins(
    connection: &Connection,
    sql: &str,
    origins: &TranscriptRowOrigins,
) -> Result<()> {
    let mut insert = connection.prepare_cached(sql)?;
    for (sequence, origin) in origins {
        insert.execute(params![sequence.to_string(), String::from(*origin)])?;
    }
    Ok(())
}

/// Only actual system records own typed metadata. A literal user marker remains
/// ordinary source and cannot replace the row's imported identity or role.
pub(super) fn authored_origin(row: &TranscriptEntry) -> Result<Option<ContextBlockOccurrenceId>> {
    if row.role != TranscriptRole::System {
        return Ok(None);
    }
    if let Some(audit) = mez_agent::transcript::TranscriptSettlementAudit::decode(&row.content)? {
        audit.validate_row(row)?;
        return Ok(Some(audit.record().occurrence_id()));
    }
    Ok(
        TranscriptContextRecord::from_transcript_content(&row.content)?
            .map(|record| record.record().occurrence_id()),
    )
}

/// Hashes exact physical bytes only for a mutation/recovery proof, not on every
/// replay or as a canonical occurrence/content-addressed identity.
fn file_digest(path: &Path) -> Result<Vec<u8>> {
    let mut file = fs::File::open(path)?;
    let mut digest = Sha256::new();
    let mut buffer = [0; 64 * 1024];
    loop {
        let size = file.read(&mut buffer)?;
        if size == 0 {
            break;
        }
        digest.update(&buffer[..size]);
    }
    Ok(digest.finalize().to_vec())
}

#[cfg(test)]
mod tests;
