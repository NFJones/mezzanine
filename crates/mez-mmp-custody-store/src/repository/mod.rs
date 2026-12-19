//! Transactional disk projection of the existing MMP custody owner.
//!
//! This adapter persists opaque canonical records and exact batch receipts; it
//! never resolves recipients, acknowledges mail, or creates a second mailbox.
//! Calls are synchronous and must run in the owned blocking worker. Runtime
//! acceptance integration is a separate step and is not provided by this module.
//!
//! Each transaction compares a store generation and every replaced row digest.
//! The batch digest and new generation commit with the rows, permitting exact
//! reconciliation after a lost reply. Only the most recent unacknowledged batch
//! can be reconciled: the actor must not submit later work before settling it.
//! DELETE journaling and EXTRA synchronization avoid unbounded WAL growth.
//! Database pages and logical rows are bounded independently; the eventual
//! runtime must additionally reserve all inflight/recipient/cache resources and
//! qualify total physical footprint. No hardware power-loss guarantee is made.

use std::cell::Cell;
use std::collections::HashSet;
use std::fs::{self, OpenOptions};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::Path;
use std::time::Duration;

use rusqlite::{Connection, OpenFlags, OptionalExtension, TransactionBehavior, params};
use sha2::{Digest, Sha256};

use crate::error::{CustodyStoreError as MezError, Result};

pub mod acceptance;
pub mod acknowledgement;
mod checkpoint;
pub mod elapsed_clock;
mod history;
mod integrity;
mod inventory;
pub mod native_continuity;
pub mod native_input;
pub mod ownership;
pub mod physical_capacity;
mod recovery;
mod registration;
pub mod registration_end;
pub mod retirement_inspection;
pub mod terminal_custody;
pub mod terminal_handoff;

pub use recovery::{NativeRecoveryContext, RestartPosition};

/// Version of this private row/receipt store, independent of message snapshots.
const SCHEMA_VERSION: i64 = 3;
/// Maximum records in one off-actor transaction.
const MAX_BATCH_RECORDS: usize = 64;
/// Maximum measured key/preimage/value bytes plus framing in one batch.
const MAX_BATCH_BYTES: usize = 256 * 1024;
/// Explicit row framing charge, separate from actual SQLite page allocation.
const ROW_METADATA_BYTES: usize = 64;

/// Trusted storage policy; production ceilings may only be narrowed by callers.
#[derive(Clone, Copy)]
pub struct CustodyStoreLimits {
    /// Canonical stored rows; recipient obligations are owned by the caller.
    pub records: usize,
    /// Canonical key, value, checksum and framing bytes, including metadata.
    pub logical_bytes: usize,
    /// Independent 4096-byte main database page ceiling, not a sidecar bound.
    pub database_pages: usize,
}

impl Default for CustodyStoreLimits {
    /// Supplies finite store ceilings without enlarging lower memory custody.
    fn default() -> Self {
        Self {
            records: 10_000,
            logical_bytes: 64 * 1024 * 1024,
            database_pages: 16_384,
        }
    }
}

/// One generation-fenced batch of canonical row replacements or removals.
#[derive(Debug)]
pub(crate) struct CustodyWrite<'a> {
    /// Canonical occurrence key, not a filesystem path.
    pub key: &'a str,
    /// Expected prior SHA256; absence requires a previously absent key.
    pub previous: Option<&'a [u8]>,
    /// New canonical bytes; absence removes an exactly matched settled row.
    pub value: Option<&'a [u8]>,
}

/// Exact committed batch evidence, including idempotent lost-reply recovery.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct CustodyCommit {
    /// Monotonic store generation after the batch committed.
    generation: u64,
    /// Digest of the complete original batch, including expected preimages.
    digest: Vec<u8>,
    /// Persisted random allocation identity; equal session text is insufficient.
    store_id: Vec<u8>,
    /// Exact watermark committed with this batch; no live allocator right.
    watermark: u64,
}

impl CustodyCommit {
    /// Returns the monotonic generation bound to this exact committed batch.
    pub fn generation(&self) -> u64 {
        self.generation
    }
    /// Returns the persisted allocation identity, independent of owner labels.
    #[cfg(test)]
    pub fn store_id(&self) -> &[u8] {
        &self.store_id
    }
    /// Returns the digest of all rows, expected preimages and batch order.
    pub fn digest(&self) -> &[u8] {
        &self.digest
    }
}

/// Private session store; only the runtime custody owner may construct batches.
pub struct MmpCustodyStore {
    /// Sole connection owned by a serialized blocking-worker pipeline.
    connection: Connection,
    /// Destination policy is never loaded from untrusted message data.
    limits: CustodyStoreLimits,
    /// Random private allocation identity loaded from the same transaction.
    store_id: Vec<u8>,
    /// Trusted session owner captured at open and rechecked before every commit.
    owner: String,
    /// Retained private directory inode for matching an actual root owner.
    directory: fs::File,
    /// SQLite file identity captured around opening, not a receipt or secret.
    database_identity: FileIdentity,
    /// Highest watermark this connection has actually committed or opened.
    /// Failed transactions never advance this cache.
    committed_watermark: Cell<u64>,
    /// Immutable qualified clock anchor from this actual opening, if configured.
    clock_anchor: Option<elapsed_clock::ClockState>,
    /// High-water observed only after a real successful transaction commit.
    committed_elapsed: Cell<u64>,
    /// Actual runtime clock capability; decoding bytes never fills this field.
    elapsed_clock: Option<std::sync::Arc<elapsed_clock::CustodyElapsedClock>>,
    /// Whether the watermark began with this empty v2 allocation. A migrated
    /// v1 store remains unqualified until a separate trusted restore protocol.
    watermark_origin_trusted: bool,
    /// Test-only observations of actual source decoder limits and payloads.
    #[cfg(any(test, feature = "test-support"))]
    source_decode_probe: acceptance::SourceDecodeProbe,
}

/// Local filesystem object identity, used only alongside the live owner lock.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct FileIdentity {
    device: u64,
    inode: u64,
}

impl FileIdentity {
    /// Captures the kernel identity of one already-validated filesystem object.
    fn from_metadata(metadata: &fs::Metadata) -> Self {
        Self {
            device: metadata.dev(),
            inode: metadata.ino(),
        }
    }
}

/// Bounded, identity-checked state from one actual SQLite snapshot.
struct CustodyState {
    clock: Option<elapsed_clock::ClockState>,
    /// Persisted monotonic generation in SQLite's signed integer range.
    generation: i64,
    /// Empty only at generation zero; otherwise one exact batch digest.
    batch: Vec<u8>,
    /// Highest sequence reserved by an acceptance stage or native registration.
    watermark: u64,
    /// Whether this watermark covers the store since its original allocation.
    watermark_origin_trusted: bool,
}

/// Nullable bounded fields read before validating persisted store state.
type FramedState = (
    i64,
    Option<Vec<u8>>,
    Option<String>,
    Option<Vec<u8>>,
    Option<Vec<u8>>,
    i64,
);

impl MmpCustodyStore {
    /// Models newly available record capacity in focused root lifecycle tests.
    /// Production policy is immutable and never calls this fixture operation.
    #[cfg(feature = "test-support")]
    pub fn set_test_record_limit(&mut self, records: usize) {
        assert!(records > 0 && records <= CustodyStoreLimits::default().records);
        self.limits.records = records;
    }

    /// Advances the disk position independently of a pending product operation.
    #[cfg(feature = "test-support")]
    pub fn insert_fixture_row(&mut self, generation: u64, key: &str, value: &[u8]) -> Result<()> {
        self.commit(
            generation,
            &[CustodyWrite {
                key,
                previous: None,
                value: Some(value),
            }],
        )?;
        Ok(())
    }

    /// Opens a private store for an exact trusted session owner.
    /// Existing different-owner, future-schema, symlink or malformed stores fail
    /// closed. This function never chooses an owner from envelope content.
    pub fn open(root: &Path, owner: &str) -> Result<Self> {
        Self::open_with_limits(root, owner, CustodyStoreLimits::default())
    }

    /// Opens under narrowed trusted row/page budgets, rejecting over-cap state.
    /// Filesystem permissions follow the existing private SQLite conventions;
    /// same-user concurrent path replacement is not a filesystem sandbox.
    pub fn open_with_limits(root: &Path, owner: &str, limits: CustodyStoreLimits) -> Result<Self> {
        Self::open_policy(root, owner, limits, true)
    }

    /// Opens only an existing current-schema allocation for owned recovery.
    /// Missing directories/databases and legacy schemas fail without creating
    /// empty replacements or migrating an unqualified original.
    pub fn open_existing(root: &Path, owner: &str, limits: CustodyStoreLimits) -> Result<Self> {
        Self::open_policy(root, owner, limits, false)
    }

    /// Shares private-file validation while making allocation authority explicit.
    fn open_policy(
        root: &Path,
        owner: &str,
        limits: CustodyStoreLimits,
        create: bool,
    ) -> Result<Self> {
        validate_identifier(owner)?;
        let ceiling = CustodyStoreLimits::default();
        if limits.records == 0
            || limits.records > ceiling.records
            || limits.logical_bytes == 0
            || limits.logical_bytes > ceiling.logical_bytes
            || limits.database_pages < 4
            || limits.database_pages > ceiling.database_pages
        {
            return Err(MezError::invalid_args("invalid MMP custody storage policy"));
        }
        if create && !root.exists() {
            let mut builder = fs::DirBuilder::new();
            builder.recursive(true).mode(0o700);
            builder.create(root).map_err(MezError::from)?;
        }
        let directory = open_private_directory(root)?;
        let path = root.join("custody.sqlite");
        if create {
            match OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&path)
            {
                Ok(_) => (),
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => (),
                Err(error) => return Err(error.into()),
            }
        }
        validate_private_path(&path, false)?;
        let database_identity = FileIdentity::from_metadata(&fs::symlink_metadata(&path)?);
        for suffix in ["-journal", "-wal", "-shm"] {
            let candidate = root.join(format!("custody.sqlite{suffix}"));
            match fs::symlink_metadata(&candidate) {
                Ok(_) => {
                    validate_private_path(&candidate, false)?;
                    if suffix != "-journal" {
                        return Err(MezError::invalid_state(
                            "unexpected MMP custody WAL sidecar",
                        ));
                    }
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => (),
                Err(error) => return Err(error.into()),
            }
        }
        let mut connection = Connection::open_with_flags(
            &path,
            OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )
        .map_err(database_error)?;
        validate_directory_path(root, &directory)?;
        validate_private_path(&path, false)?;
        if FileIdentity::from_metadata(&fs::symlink_metadata(&path)?) != database_identity {
            return Err(MezError::conflict(
                "MMP custody database path changed during open",
            ));
        }
        connection
            .busy_timeout(Duration::from_secs(1))
            .map_err(database_error)?;
        let version: i64 = connection
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .map_err(database_error)?;
        if (!create && !matches!(version, 2 | SCHEMA_VERSION))
            || !matches!(version, 0 | 1 | 2 | SCHEMA_VERSION)
        {
            return Err(MezError::invalid_state(
                "unsupported MMP custody store schema",
            ));
        }
        connection.execute_batch("PRAGMA page_size=4096; PRAGMA journal_mode=DELETE; PRAGMA synchronous=EXTRA; PRAGMA temp_store=MEMORY; PRAGMA cache_spill=OFF; PRAGMA cache_size=-1024;")
            .map_err(database_error)?;
        let page_size: i64 = connection
            .query_row("PRAGMA page_size", [], |r| r.get(0))
            .map_err(database_error)?;
        let pages: i64 = connection
            .query_row("PRAGMA page_count", [], |r| r.get(0))
            .map_err(database_error)?;
        if page_size != 4096 || pages > limits.database_pages as i64 {
            return Err(MezError::invalid_state(
                "MMP custody database exceeds page policy",
            ));
        }
        let configured: i64 = connection
            .query_row(
                &format!("PRAGMA max_page_count={}", limits.database_pages),
                [],
                |r| r.get(0),
            )
            .map_err(database_error)?;
        if configured != limits.database_pages as i64 {
            return Err(MezError::invalid_state(
                "MMP custody page cap was not installed",
            ));
        }
        let transaction = connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(database_error)?;
        let current_version: i64 = transaction
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .map_err(database_error)?;
        if !create && !matches!(current_version, 2 | SCHEMA_VERSION) {
            return Err(MezError::invalid_state(
                "MMP recovery store schema changed during open",
            ));
        }
        if current_version == 0 {
            let tables: i64 = transaction
                .query_row(
                    "SELECT COUNT(*) FROM sqlite_master WHERE type='table'",
                    [],
                    |r| r.get(0),
                )
                .map_err(database_error)?;
            if tables != 0 {
                return Err(MezError::invalid_state(
                    "unversioned nonempty MMP custody store",
                ));
            }
            transaction.execute_batch("CREATE TABLE state (singleton INTEGER PRIMARY KEY CHECK(singleton=1), owner TEXT NOT NULL, store_id BLOB NOT NULL CHECK(length(store_id)=16), generation INTEGER NOT NULL CHECK(generation>=0), batch BLOB NOT NULL, sequence_watermark BLOB NOT NULL CHECK(length(sequence_watermark)=8), watermark_origin_trusted INTEGER NOT NULL CHECK(watermark_origin_trusted IN (0,1))); CREATE TABLE records (key TEXT PRIMARY KEY, value BLOB NOT NULL, digest BLOB NOT NULL CHECK(length(digest)=32)); PRAGMA user_version=2;").map_err(database_error)?;
            transaction
                .execute(
                    "INSERT INTO state VALUES(1,?1,?2,0,X'',zeroblob(8),1)",
                    params![owner, rand::random::<[u8; 16]>().as_slice()],
                )
                .map_err(database_error)?;
        } else if current_version == 1 {
            // Version 1 was an inactive private prototype without an allocator
            // watermark. Preserve all rows and conservatively record the highest
            // surviving namespace, but never assert this recovers lost history.
            validate_record_totals(&transaction, limits, 0)?;
            let highest = highest_occurrence_namespace(&transaction)?;
            transaction.execute_batch("ALTER TABLE state ADD COLUMN sequence_watermark BLOB NOT NULL DEFAULT X'0000000000000000'; ALTER TABLE state ADD COLUMN watermark_origin_trusted INTEGER NOT NULL DEFAULT 0; PRAGMA user_version=2;").map_err(database_error)?;
            transaction.execute("UPDATE state SET sequence_watermark=?1,watermark_origin_trusted=0 WHERE singleton=1", [highest.to_le_bytes().as_slice()]).map_err(database_error)?;
        } else if !matches!(current_version, 2 | SCHEMA_VERSION) {
            return Err(MezError::invalid_state(
                "MMP custody schema changed during open",
            ));
        }
        if current_version != SCHEMA_VERSION {
            transaction.execute_batch("ALTER TABLE state ADD COLUMN elapsed_clock BLOB DEFAULT NULL; PRAGMA user_version=3;").map_err(database_error)?;
        }
        let stored_owner: Option<String> = transaction
            .query_row("SELECT CASE WHEN length(CAST(owner AS BLOB))<=256 THEN owner ELSE NULL END FROM state WHERE singleton=1", [], |r| r.get(0))
            .map_err(database_error)?;
        if stored_owner.as_deref() != Some(owner) {
            return Err(MezError::conflict("MMP custody session owner mismatch"));
        }
        let store_id: Option<Vec<u8>> = transaction
            .query_row("SELECT CASE WHEN length(store_id)=16 THEN store_id ELSE NULL END FROM state WHERE singleton=1", [], |r| r.get(0))
            .map_err(database_error)?;
        let store_id = store_id
            .ok_or_else(|| MezError::invalid_state("invalid MMP custody store identity"))?;
        let (watermark, origin): (Option<Vec<u8>>, i64) = transaction.query_row(
            "SELECT CASE WHEN length(sequence_watermark)=8 THEN sequence_watermark ELSE NULL END,watermark_origin_trusted FROM state WHERE singleton=1",
            [], |row| Ok((row.get(0)?, row.get(1)?)),
        ).map_err(database_error)?;
        let watermark = decode_watermark(watermark.as_deref())?;
        let watermark_origin_trusted = decode_watermark_origin(origin)?;
        validate_totals(&transaction, limits)?;
        if highest_occurrence_namespace(&transaction)? > watermark {
            return Err(MezError::invalid_state(
                "MMP occurrence exceeds sequence watermark",
            ));
        }
        let clock_anchor = elapsed_clock::read_clock(&transaction, &store_id)?;
        let committed_elapsed = clock_anchor.as_ref().map_or(0, |clock| clock.progress);
        transaction.commit().map_err(database_error)?;
        mez_sqlite::integrity_check(&connection)?;
        let store = Self {
            connection,
            limits,
            store_id,
            owner: owner.to_owned(),
            directory,
            database_identity,
            committed_watermark: Cell::new(watermark),
            committed_elapsed: Cell::new(committed_elapsed),
            clock_anchor,
            elapsed_clock: None,
            watermark_origin_trusted,
            #[cfg(any(test, feature = "test-support"))]
            source_decode_probe: Default::default(),
        };
        validate_directory_path(root, &store.directory)?;
        validate_private_path(&path, false)?;
        if FileIdentity::from_metadata(&fs::symlink_metadata(&path)?) != store.database_identity {
            return Err(MezError::conflict(
                "MMP custody database path changed during open",
            ));
        }
        store.checked_state(&store.connection)?;
        Ok(store)
    }

    /// Commits exact canonical rows before returning a durable receipt.
    /// A retry of the immediately preceding identical batch returns its original
    /// receipt. Conflicting generations/preimages/capacity change no row. An I/O
    /// error may be ambiguous; reconcile the same batch before later admission.
    pub(crate) fn commit(
        &mut self,
        generation: u64,
        writes: &[CustodyWrite<'_>],
    ) -> Result<CustodyCommit> {
        let transaction =
            rusqlite::Transaction::new_unchecked(&self.connection, TransactionBehavior::Immediate)
                .map_err(database_error)?;
        let receipt = self.commit_in_transaction(&transaction, generation, writes)?;
        self.finish_transaction(transaction)?;
        Ok(receipt)
    }

    /// Commits one actual same-store transaction before retaining its observed
    /// watermark. A failed or rolled-back transaction must not advance the cache.
    fn finish_transaction(&self, transaction: rusqlite::Transaction<'_>) -> Result<()> {
        let state = self.checked_state(&transaction)?;
        let watermark = state.watermark;
        transaction.commit().map_err(database_error)?;
        if let Some(clock) = state.clock {
            self.committed_elapsed
                .set(self.committed_elapsed.get().max(clock.progress));
            if let Some(reader) = &self.elapsed_clock {
                reader.observe_commit(clock.progress);
            }
        }
        self.committed_watermark
            .set(self.committed_watermark.get().max(watermark));
        Ok(())
    }

    /// Captures trusted state in a committed read snapshot, retaining its
    /// watermark only after the snapshot has ended successfully.
    fn current_state(&self) -> Result<CustodyState> {
        let transaction = self
            .connection
            .unchecked_transaction()
            .map_err(database_error)?;
        let state = self.checked_state(&transaction)?;
        self.finish_transaction(transaction)?;
        Ok(state)
    }

    /// Validates trusted owner, allocation and batch framing in the caller's
    /// exact same-store snapshot before any positive fact or mutation.
    fn checked_state(&self, connection: &Connection) -> Result<CustodyState> {
        self.checked_state_at_clock(connection, self.clock_anchor.as_ref())
    }

    /// Allows only the owned clock setup transaction to expect its new anchor.
    fn checked_state_at_clock(
        &self,
        connection: &Connection,
        expected: Option<&elapsed_clock::ClockState>,
    ) -> Result<CustodyState> {
        if !std::ptr::eq(&self.connection, connection) {
            return Err(MezError::invalid_state(
                "MMP custody snapshot belongs to another store",
            ));
        }
        let (generation, batch, owner, id, watermark, origin): FramedState = connection
            .query_row(
                "SELECT generation,CASE WHEN length(batch) IN (0,32) THEN batch ELSE NULL END,CASE WHEN length(CAST(owner AS BLOB))<=256 THEN owner ELSE NULL END,CASE WHEN length(store_id)=16 THEN store_id ELSE NULL END,CASE WHEN length(sequence_watermark)=8 THEN sequence_watermark ELSE NULL END,watermark_origin_trusted FROM state WHERE singleton=1",
                [], |row| Ok((row.get(0)?,row.get(1)?,row.get(2)?,row.get(3)?,row.get(4)?,row.get(5)?)),
            )
            .map_err(database_error)?;
        let batch =
            batch.ok_or_else(|| MezError::invalid_state("invalid MMP custody batch framing"))?;
        let watermark = decode_watermark(watermark.as_deref())?;
        let watermark_origin_trusted = decode_watermark_origin(origin)?;
        if generation < 0
            || (generation == 0 && !batch.is_empty())
            || (generation > 0 && batch.len() != 32)
            || (generation == 0 && watermark != 0)
            || owner.as_deref() != Some(self.owner.as_str())
            || id.as_deref() != Some(self.store_id.as_slice())
            || watermark < self.committed_watermark.get()
            || watermark_origin_trusted != self.watermark_origin_trusted
        {
            return Err(MezError::invalid_state(
                "MMP custody store identity or batch changed",
            ));
        }
        let clock = elapsed_clock::read_clock(connection, &self.store_id)?;
        match (clock.as_ref(), expected) {
            (None, None) => (),
            (Some(actual), Some(expected))
                if actual.same_anchor(expected)
                    && actual.progress >= self.committed_elapsed.get() => {}
            _ => {
                return Err(MezError::invalid_state(
                    "MMP original elapsed clock changed",
                ));
            }
        }
        Ok(CustodyState {
            clock,
            generation,
            batch,
            watermark,
            watermark_origin_trusted,
        })
    }

    /// Reconciles or applies one bounded batch inside the caller's transaction.
    /// The caller must commit the transaction before publishing the receipt.
    fn commit_in_transaction(
        &self,
        transaction: &rusqlite::Transaction<'_>,
        generation: u64,
        writes: &[CustodyWrite<'_>],
    ) -> Result<CustodyCommit> {
        self.commit_in_transaction_with_floor(transaction, generation, writes, 0)
    }

    /// Native registration floors reserve allocator gaps atomically with their
    /// metadata. They create no accepted occurrence or delivery cursor.
    fn commit_in_transaction_with_floor(
        &self,
        transaction: &rusqlite::Transaction<'_>,
        generation: u64,
        writes: &[CustodyWrite<'_>],
        native_floor: u64,
    ) -> Result<CustodyCommit> {
        let digest = batch_digest(writes)?;
        let expected = i64::try_from(generation)
            .map_err(|_| MezError::invalid_args("MMP custody generation overflow"))?;
        let state = self.checked_state(transaction)?;
        let mut stage_created = None;
        let mut highest_referenced = native_floor;
        for write in writes {
            if let Some((sequence, suffix)) = occurrence_sequence(write.key)? {
                highest_referenced = highest_referenced.max(sequence);
                if suffix == "stage"
                    && write.previous.is_none()
                    && write.value.is_some()
                    && stage_created.replace(sequence).is_some()
                {
                    return Err(MezError::invalid_args(
                        "multiple MMP acceptance stages in one batch",
                    ));
                }
            }
        }
        if expected.checked_add(1) == Some(state.generation) && state.batch == digest {
            // A historical label alone cannot discharge the caller's pending
            // original. Validate actual bounded postimages under this same
            // transaction; missing/corrupt custody must never be reconstructed.
            for write in writes {
                if read_record(transaction, write.key)?.as_deref() != write.value {
                    return Err(MezError::invalid_state(
                        "MMP custody committed postimage no longer matches",
                    ));
                }
            }
            if highest_referenced > state.watermark
                || stage_created.is_some_and(|sequence| sequence != state.watermark)
            {
                return Err(MezError::invalid_state(
                    "MMP custody committed watermark changed",
                ));
            }
            return Ok(CustodyCommit {
                generation: state.generation as u64,
                digest,
                store_id: self.store_id.clone(),
                watermark: state.watermark,
            });
        }
        if state.generation != expected {
            return Err(MezError::conflict("stale MMP custody generation"));
        }
        let watermark = if let Some(sequence) = stage_created {
            if sequence <= state.watermark {
                return Err(MezError::conflict(
                    "MMP acceptance sequence was already reserved",
                ));
            }
            sequence
        } else {
            state.watermark.max(native_floor)
        };
        if highest_referenced > watermark {
            return Err(MezError::invalid_state(
                "MMP occurrence exceeds sequence watermark",
            ));
        }
        let clock_after = self.advance_clock(&state)?;
        let encoded_clock = clock_after
            .as_ref()
            .map(|clock| clock.encode(&self.store_id))
            .transpose()?;
        let next = state
            .generation
            .checked_add(1)
            .ok_or_else(|| MezError::invalid_state("MMP custody generation exhausted"))?;
        for write in writes {
            let stored =
                read_record(transaction, write.key)?.map(|value| Sha256::digest(&value).to_vec());
            if stored.as_deref() != write.previous {
                return Err(MezError::conflict("MMP custody record preimage mismatch"));
            }
            if let Some(value) = write.value {
                let hash = Sha256::digest(value);
                transaction.execute("INSERT INTO records(key,value,digest) VALUES(?1,?2,?3) ON CONFLICT(key) DO UPDATE SET value=excluded.value,digest=excluded.digest", params![write.key,value,hash.as_slice()]).map_err(database_error)?;
            } else {
                transaction
                    .execute("DELETE FROM records WHERE key=?1", [write.key])
                    .map_err(database_error)?;
            }
        }
        validate_totals(transaction, self.limits)?;
        transaction
            .execute(
                "UPDATE state SET generation=?1,batch=?2,sequence_watermark=?3,elapsed_clock=?4 WHERE singleton=1",
                params![next, &digest, watermark.to_le_bytes().as_slice(), encoded_clock],
            )
            .map_err(database_error)?;
        // Triggers execute inside this same transaction. Recheck both trusted
        // state and every intended postimage before any receipt can escape.
        let final_state = self.checked_state(transaction)?;
        if final_state.clock != clock_after
            || final_state.generation != next
            || final_state.batch != digest
            || final_state.watermark != watermark
            || final_state.watermark_origin_trusted != state.watermark_origin_trusted
        {
            return Err(MezError::invalid_state(
                "MMP custody committed state changed",
            ));
        }
        for write in writes {
            if read_record(transaction, write.key)?.as_deref() != write.value {
                return Err(MezError::invalid_state(
                    "MMP custody committed postimage changed",
                ));
            }
        }
        Ok(CustodyCommit {
            generation: next as u64,
            digest,
            store_id: self.store_id.clone(),
            watermark,
        })
    }

    /// Reads and checksum-validates one bounded canonical record after restart.
    /// Corruption is an error, never empty recovery; this grants no live identity.
    pub(crate) fn read(&self, key: &str) -> Result<Option<Vec<u8>>> {
        validate_identifier(key)?;
        read_record(&self.connection, key)
    }
}

/// Nullable SQL fields represent invalid framing without loading oversized blobs.
type FramedRecord = (Option<Vec<u8>>, Option<Vec<u8>>);

/// Loads bounded bytes and framing under one SQLite statement snapshot. An
/// oversized/corrupt value is never copied into application memory or treated
/// as missing; commit preimage checks use the same verification as reads.
fn read_record(connection: &Connection, key: &str) -> Result<Option<Vec<u8>>> {
    let row: Option<FramedRecord> = connection.query_row(
        "SELECT CASE WHEN length(value)<=?2 THEN value ELSE NULL END, CASE WHEN length(digest)=32 THEN digest ELSE NULL END FROM records WHERE key=?1",
        params![key, MAX_BATCH_BYTES as i64], |row| Ok((row.get(0)?,row.get(1)?))
    ).optional().map_err(database_error)?;
    let Some((value, digest)) = row else {
        return Ok(None);
    };
    let (Some(value), Some(digest)) = (value, digest) else {
        return Err(MezError::invalid_state(
            "invalid MMP custody record framing",
        ));
    };
    if Sha256::digest(&value).as_slice() != digest {
        return Err(MezError::invalid_state(
            "MMP custody record checksum mismatch",
        ));
    }
    Ok(Some(value))
}

/// Rejects unbounded/ambiguous row identities before allocation or SQL work.
fn validate_identifier(value: &str) -> Result<()> {
    if value.is_empty() || value.len() > 256 || !value.bytes().all(|b| b.is_ascii_graphic()) {
        return Err(MezError::invalid_args("invalid MMP custody identifier"));
    }
    Ok(())
}

/// Reads one fixed-width persisted sequence without accepting NULL or truncation.
fn decode_watermark(bytes: Option<&[u8]>) -> Result<u64> {
    let bytes: [u8; 8] = bytes
        .and_then(|bytes| bytes.try_into().ok())
        .ok_or_else(|| MezError::invalid_state("invalid MMP sequence watermark framing"))?;
    Ok(u64::from_le_bytes(bytes))
}

/// Rejects unknown provenance rather than treating it as a trusted allocation.
fn decode_watermark_origin(value: i64) -> Result<bool> {
    match value {
        0 => Ok(false),
        1 => Ok(true),
        _ => Err(MezError::invalid_state(
            "invalid MMP sequence watermark origin",
        )),
    }
}

/// Parses only the fixed canonical occurrence prefix; unrelated keys are not
/// allocation evidence. This helper does not validate the remaining row kind.
fn occurrence_sequence(key: &str) -> Result<Option<(u64, &str)>> {
    let Some(rest) = key.strip_prefix("a1:") else {
        return Ok(None);
    };
    let (number, suffix) = rest
        .split_once(':')
        .ok_or_else(|| MezError::invalid_state("invalid MMP occurrence key"))?;
    if number.len() != 16
        || !number
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    {
        return Err(MezError::invalid_state("invalid MMP occurrence key"));
    }
    let sequence = u64::from_str_radix(number, 16)
        .map_err(|_| MezError::invalid_state("invalid MMP occurrence sequence"))?;
    if sequence == 0 || suffix.is_empty() {
        return Err(MezError::invalid_state("invalid MMP occurrence sequence"));
    }
    Ok(Some((sequence, suffix)))
}

/// Bounds the v1 migration observation to canonical surviving namespaces.
/// The result is deliberately marked untrusted: deleted history is unknowable.
fn highest_occurrence_namespace(connection: &Connection) -> Result<u64> {
    let mut statement = connection.prepare("SELECT CASE WHEN length(CAST(key AS BLOB))<=256 THEN key ELSE NULL END FROM records ORDER BY key COLLATE BINARY").map_err(database_error)?;
    let mut rows = statement.query([]).map_err(database_error)?;
    let mut highest = 0;
    while let Some(row) = rows.next().map_err(database_error)? {
        let key: Option<String> = row.get(0).map_err(database_error)?;
        let key = key.ok_or_else(|| MezError::invalid_state("MMP custody key exceeds policy"))?;
        if let Some((sequence, _)) = occurrence_sequence(&key)? {
            highest = highest.max(sequence);
        }
    }
    Ok(highest)
}

/// Opens and retains a private directory without following its final component.
fn open_private_directory(path: &Path) -> Result<fs::File> {
    validate_private_path(path, true)?;
    let descriptor = rustix::fs::open(
        path,
        rustix::fs::OFlags::RDONLY
            | rustix::fs::OFlags::DIRECTORY
            | rustix::fs::OFlags::NOFOLLOW
            | rustix::fs::OFlags::CLOEXEC,
        rustix::fs::Mode::empty(),
    )
    .map_err(std::io::Error::from)?;
    let directory = fs::File::from(descriptor);
    validate_directory_path(path, &directory)?;
    Ok(directory)
}

/// Requires the current private pathname to name the retained directory inode.
fn validate_directory_path(path: &Path, directory: &fs::File) -> Result<()> {
    validate_private_path(path, true)?;
    let held = directory.metadata()?;
    let current = fs::symlink_metadata(path)?;
    if !held.is_dir()
        || held.uid() != rustix::process::geteuid().as_raw()
        || held.permissions().mode() & 0o077 != 0
        || FileIdentity::from_metadata(&held) != FileIdentity::from_metadata(&current)
    {
        return Err(MezError::conflict("MMP custody directory path changed"));
    }
    Ok(())
}

/// Rejects foreign, linked, nonprivate or special files before SQLite opens them.
/// The trusted private parent remains the protection against path replacement.
fn validate_private_path(path: &Path, directory: bool) -> Result<()> {
    let metadata = fs::symlink_metadata(path)?;
    if metadata.uid() != rustix::process::geteuid().as_raw()
        || metadata.permissions().mode() & 0o077 != 0
        || if directory {
            !metadata.is_dir()
        } else {
            !metadata.is_file() || metadata.nlink() != 1
        }
    {
        return Err(MezError::invalid_state(
            "MMP custody requires private owned regular paths",
        ));
    }
    Ok(())
}

const BATCH_DIGEST_DOMAIN: &[u8] = b"mezzanine-mmp-custody-batch-v1";

/// Hashes a finite, unambiguously framed batch including every expected digest.
fn batch_digest(writes: &[CustodyWrite<'_>]) -> Result<Vec<u8>> {
    if writes.is_empty() || writes.len() > MAX_BATCH_RECORDS {
        return Err(MezError::invalid_args("MMP custody batch record limit"));
    }
    let mut bytes = 0usize;
    let mut keys = HashSet::new();
    let mut hash = Sha256::new();
    hash.update(BATCH_DIGEST_DOMAIN);
    for write in writes {
        validate_identifier(write.key)?;
        if !keys.insert(write.key)
            || write.previous.is_some_and(|digest| digest.len() != 32)
            || (write.previous.is_none() && write.value.is_none())
        {
            return Err(MezError::invalid_args(
                "invalid MMP custody batch preimage/key",
            ));
        }
        bytes = bytes
            .saturating_add(write.key.len())
            .saturating_add(write.previous.map_or(0, <[u8]>::len))
            .saturating_add(write.value.map_or(0, <[u8]>::len))
            .saturating_add(ROW_METADATA_BYTES);
        if bytes > MAX_BATCH_BYTES {
            return Err(MezError::invalid_args("MMP custody batch byte limit"));
        }
        hash_batch_write(&mut hash, write);
    }
    Ok(hash.finalize().to_vec())
}

/// Exact persisted v1 framing, shared by admission and bounded cold validation.
/// Callers separately validate keys, ordering, preimages and resource limits.
/// This permits streaming a known publication without buffering all its values.
fn hash_batch_write(hash: &mut Sha256, write: &CustodyWrite<'_>) {
    hash.update((write.key.len() as u64).to_le_bytes());
    hash.update(write.key.as_bytes());
    for field in [write.previous, write.value] {
        hash.update([u8::from(field.is_some())]);
        if let Some(value) = field {
            hash.update((value.len() as u64).to_le_bytes());
            hash.update(value);
        }
    }
}

/// Checks the whole canonical logical projection before publishing any batch.
fn validate_totals(connection: &Connection, limits: CustodyStoreLimits) -> Result<()> {
    let clock_bytes: i64 = connection.query_row("SELECT CASE WHEN elapsed_clock IS NULL THEN 0 ELSE length(elapsed_clock)+64 END FROM state WHERE singleton=1", [], |row| row.get(0)).map_err(database_error)?;
    validate_record_totals(connection, limits, clock_bytes)
}

/// The v1 pre-migration check has no elapsed field and supplies zero overhead.
fn validate_record_totals(
    connection: &Connection,
    limits: CustodyStoreLimits,
    clock_bytes: i64,
) -> Result<()> {
    let (count,bytes): (i64,i64) = connection.query_row("SELECT COUNT(*), COALESCE(SUM(length(CAST(key AS BLOB))+length(value)+length(digest)+64),0)+?1 FROM records", [clock_bytes], |r| Ok((r.get(0)?,r.get(1)?))).map_err(database_error)?;
    if count < 0
        || bytes < 0
        || count > limits.records as i64
        || bytes > limits.logical_bytes as i64
    {
        return Err(MezError::invalid_state(
            "MMP custody storage capacity; batch not accepted",
        ));
    }
    Ok(())
}

/// Preserves storage context and distinguishes contention from data corruption.
fn database_error(error: rusqlite::Error) -> MezError {
    if let rusqlite::Error::SqliteFailure(code, _) = &error {
        if matches!(
            code.code,
            rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked
        ) {
            return MezError::conflict(format!("MMP custody database busy: {error}"));
        }
        if matches!(
            code.code,
            rusqlite::ErrorCode::DiskFull
                | rusqlite::ErrorCode::ReadOnly
                | rusqlite::ErrorCode::PermissionDenied
                | rusqlite::ErrorCode::CannotOpen
                | rusqlite::ErrorCode::SystemIoFailure
                | rusqlite::ErrorCode::OutOfMemory
        ) {
            return MezError::Capacity(format!("MMP custody storage unavailable: {error}"));
        }
    }
    MezError::invalid_state(format!("MMP custody database: {error}"))
}

#[cfg(test)]
mod tests;
