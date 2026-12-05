//! Persistent memory store implementation.
//!
//! This module owns durable SQLite I/O, private permissions, TSV migration and
//! export compatibility, and stable record ordering.

use std::cmp::Ordering;

use mez_agent::memory::{
    MemoryRecord, MemoryRetentionPolicy, MemoryScope, MemorySearchRequest, MemorySearchResult,
    MemoryState, canonical_memory_uuid, compare_memory_search_results, decode_scope, encode_scope,
    is_memory_uuid, kind_name, parse_kind, parse_source, parse_state, source_name, state_name,
};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use sha2::{Digest, Sha256};

#[cfg(test)]
use super::Path;
use super::{
    CompareAndSwapMemoryContentResult, MemoryBatchWrite, MezError, PathBuf, PersistentMemoryStore,
    Result, fs, set_private_dir_permissions, set_private_file_permissions,
};

const SCHEMA_VERSION: i64 = 5;
const LEGACY_TSV_FILE_NAME: &str = "memory.tsv";

/// Busy timeout for one persistent-memory connection.
///
/// Deferred `/show-memories` reads open their own connection on a worker while
/// memory mutations still write on the actor, and the read path runs schema
/// initialization plus a first-open legacy import. Without a timeout rusqlite
/// fails the loser immediately with `SQLITE_BUSY`; this budget matches the other
/// small stores.
const MEMORY_STORE_BUSY_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(250);

/// One original blocking operation can observe its connection's first busy
/// callback. The fixture releases the real competing transaction before resuming.
#[cfg(test)]
#[derive(Debug)]
pub(crate) struct MemoryContentionGate {
    pub(crate) contended: tokio::sync::oneshot::Sender<()>,
    pub(crate) release: std::sync::mpsc::Receiver<()>,
}

#[cfg(test)]
thread_local! {
    // rusqlite's busy callback is a function pointer. Scope its state to the
    // synchronous worker call, not the runtime, process or other connections.
    static MEMORY_CONTENTION_GATE: std::cell::RefCell<Option<MemoryContentionGate>> =
        const { std::cell::RefCell::new(None) };
    static REMEMBER_LOST_COMMIT_ACK: std::cell::RefCell<Option<PathBuf>> =
        const { std::cell::RefCell::new(None) };
}

/// Refuses the next commit acknowledgment for this exact fixture database,
/// after SQLite actually commits. The current-thread test owns the slot.
#[cfg(test)]
pub(crate) fn lose_remember_commit_ack_for_tests(path: PathBuf) {
    REMEMBER_LOST_COMMIT_ACK.with(|slot| assert!(slot.replace(Some(path)).is_none()));
}

#[cfg(test)]
pub(crate) fn with_memory_contention_gate<T>(
    gate: Option<MemoryContentionGate>,
    run: impl FnOnce() -> T,
) -> T {
    let Some(gate) = gate else { return run() };
    struct Clear;
    impl Drop for Clear {
        fn drop(&mut self) {
            MEMORY_CONTENTION_GATE.with(|slot| {
                slot.take();
            });
        }
    }
    MEMORY_CONTENTION_GATE.with(|slot| {
        assert!(slot.borrow().is_none());
        slot.replace(Some(gate));
    });
    let _clear = Clear;
    run()
}

#[cfg(test)]
fn wait_for_fixture_writer_release(_: i32) -> bool {
    MEMORY_CONTENTION_GATE.with(|slot| {
        slot.take().is_some_and(|gate| {
            gate.contended.send(()).is_ok()
                && gate
                    .release
                    .recv_timeout(std::time::Duration::from_secs(10))
                    .is_ok()
        })
    })
}

impl PersistentMemoryStore {
    /// Runs the under config root operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    pub fn under_config_root(config_root: impl Into<PathBuf>) -> Self {
        Self {
            path: config_root.into().join("memory.sqlite"),
            fts_enabled: true,
        }
    }

    /// Runs the new operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    #[cfg(test)]
    #[allow(
        dead_code,
        reason = "test-only adapter retained for focused boundary coverage"
    )]
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self {
            path: path.into(),
            fts_enabled: true,
        }
    }

    /// Returns a copy of this store with SQLite FTS setup and query use toggled.
    pub fn with_fts_enabled(mut self, fts_enabled: bool) -> Self {
        self.fts_enabled = fts_enabled;
        self
    }

    /// Runs the path operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    #[cfg(test)]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Runs the list operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    pub fn list(&self) -> Result<Vec<MemoryRecord>> {
        let connection = self.open()?;
        let mut statement = connection.prepare(
            "SELECT id, scope, created_at, updated_at, source, priority, kind, state,
                    last_used_at, use_count, confirmed_count, last_confirmed_at,
                    supersedes_id, expires_at, expiration_duration_seconds, content
             FROM memory_records
             ORDER BY id ASC",
        )?;
        let rows = statement.query_map([], row_to_record)?;
        rows.collect::<std::result::Result<Vec<_>, _>>()
            .map_err(MezError::from)
    }

    /// Runs the inspect operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    pub fn inspect(&self, id: &str) -> Result<MemoryRecord> {
        let connection = self.open()?;
        let id = canonical_memory_uuid(id);
        select_memory_record(&connection, &id)?
            .ok_or_else(|| MezError::new(crate::error::MezErrorKind::NotFound, "memory not found"))
    }

    /// Returns a canonical SHA-256 revision covering every persisted memory field.
    pub fn memory_revision(&self, record: &MemoryRecord) -> Result<String> {
        memory_record_revision(record)
    }

    /// Updates memory content only when the complete persisted record is unchanged.
    pub fn compare_and_swap_content(
        &self,
        id: &str,
        expected_revision: &str,
        content: impl Into<String>,
        updated_at_unix_seconds: u64,
    ) -> Result<CompareAndSwapMemoryContentResult> {
        validate_revision_token(expected_revision, "memory revision")?;
        let id = canonical_memory_uuid(id);
        let mut connection = self.open()?;
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let Some(mut record) = select_memory_record(&transaction, &id)? else {
            transaction.commit()?;
            return Ok(CompareAndSwapMemoryContentResult::Deleted);
        };
        let current_revision = memory_record_revision(&record)?;
        if current_revision != expected_revision {
            transaction.commit()?;
            return Ok(CompareAndSwapMemoryContentResult::Stale { current_revision });
        }
        record.content = content.into();
        record.apply_updated_at_unix_seconds(updated_at_unix_seconds);
        record.validate_for_persistence()?;
        upsert_record(&transaction, &record)?;
        transaction.commit()?;
        Ok(CompareAndSwapMemoryContentResult::Updated(Box::new(record)))
    }

    /// Runs the upsert operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    pub fn upsert(&self, record: MemoryRecord) -> Result<()> {
        record.validate_for_persistence()?;
        let connection = self.open()?;
        upsert_record(&connection, &record)
    }

    /// Publishes one validated remember proposal without exposing a partial batch.
    /// An unconfirmed commit is never retried here, even if the original rows
    /// could be upserted again: another writer may have edited them since then.
    pub(crate) fn write_remember_batch(&self, records: &[MemoryRecord]) -> MemoryBatchWrite {
        let mut connection = match self.open() {
            Ok(connection) => connection,
            Err(error) => return MemoryBatchWrite::NotCommitted(error),
        };
        let transaction = match connection.transaction_with_behavior(TransactionBehavior::Immediate)
        {
            Ok(transaction) => transaction,
            Err(error) => return MemoryBatchWrite::NotCommitted(error.into()),
        };
        for record in records {
            let written = upsert_record(&transaction, record).and_then(|()| {
                // A trigger may skip an insert without returning an error.
                let changed = transaction.changes();
                if changed == 1 {
                    Ok(())
                } else {
                    Err(MezError::invalid_state(format!(
                        "memory write affected {changed} rows; expected exactly one"
                    )))
                }
            });
            if let Err(error) = written {
                // No COMMIT was issued. SQLite may already have rolled back.
                return if transaction.is_autocommit() {
                    MemoryBatchWrite::NotCommitted(error)
                } else {
                    match transaction.rollback() {
                        Ok(()) => MemoryBatchWrite::NotCommitted(error),
                        Err(rollback) => MemoryBatchWrite::Uncertain {
                            error,
                            rollback_error: Some(rollback.into()),
                        },
                    }
                };
            }
        }
        // Use the live transaction to distinguish an explicit rollback from
        // an ended transaction whose commit acknowledgment failed.
        let committed = transaction.execute_batch("COMMIT");
        #[cfg(test)]
        let committed = committed.and_then(|()| {
            let lost = REMEMBER_LOST_COMMIT_ACK.with(|slot| {
                if slot.borrow().as_deref() == Some(self.path.as_path()) {
                    slot.take();
                    true
                } else {
                    false
                }
            });
            if lost {
                Err(rusqlite::Error::SqliteFailure(
                    rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_IOERR),
                    Some("fixture lost memory commit acknowledgment".into()),
                ))
            } else {
                Ok(())
            }
        });
        match committed {
            Ok(()) => MemoryBatchWrite::Committed,
            Err(error) if !transaction.is_autocommit() => match transaction.rollback() {
                Ok(()) => MemoryBatchWrite::NotCommitted(error.into()),
                Err(rollback) => MemoryBatchWrite::Uncertain {
                    error: error.into(),
                    rollback_error: Some(rollback.into()),
                },
            },
            Err(error) => MemoryBatchWrite::Uncertain {
                error: error.into(),
                rollback_error: None,
            },
        }
    }

    /// Runs the edit content operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    #[cfg(test)]
    pub fn edit_content(
        &self,
        id: &str,
        content: impl Into<String>,
        updated_at_unix_seconds: u64,
    ) -> Result<MemoryRecord> {
        let mut record = self.inspect(id)?;
        record.content = content.into();
        record.apply_updated_at_unix_seconds(updated_at_unix_seconds);
        self.upsert(record.clone())?;
        Ok(record)
    }

    /// Runs the delete operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    pub fn delete(&self, id: &str) -> Result<bool> {
        let connection = self.open()?;
        let id = canonical_memory_uuid(id);
        let changed =
            connection.execute("DELETE FROM memory_records WHERE id = ?1", params![id])?;
        Ok(changed > 0)
    }

    /// Updates the lifecycle state for one persistent memory record.
    pub fn set_state(
        &self,
        id: &str,
        state: MemoryState,
        updated_at_unix_seconds: u64,
    ) -> Result<MemoryRecord> {
        let mut record = self.inspect(id)?;
        record.state = state;
        record.apply_updated_at_unix_seconds(updated_at_unix_seconds);
        self.upsert(record.clone())?;
        Ok(record)
    }

    /// Marks one memory record as selected for use by retrieval.
    pub fn record_use(&self, id: &str, used_at_unix_seconds: u64) -> Result<MemoryRecord> {
        let mut record = self.inspect(id)?;
        record.last_used_at_unix_seconds = Some(used_at_unix_seconds);
        record.use_count = record.use_count.saturating_add(1);
        record.apply_updated_at_unix_seconds(used_at_unix_seconds);
        if let Some(duration) = record.expiration_duration_seconds {
            record.expires_at_unix_seconds =
                Some(used_at_unix_seconds.checked_add(duration).ok_or_else(|| {
                    MezError::invalid_args("memory expiration refresh overflowed unix seconds")
                })?);
        }
        self.upsert(record.clone())?;
        Ok(record)
    }

    /// Marks one memory record as explicitly confirmed by the operator.
    pub fn confirm(&self, id: &str, confirmed_at_unix_seconds: u64) -> Result<MemoryRecord> {
        let mut record = self.inspect(id)?;
        record.confirmed_count = record.confirmed_count.saturating_add(1);
        record.last_confirmed_at_unix_seconds = Some(confirmed_at_unix_seconds);
        record.apply_updated_at_unix_seconds(confirmed_at_unix_seconds);
        self.upsert(record.clone())?;
        Ok(record)
    }

    /// Marks an older memory as superseded by a newer memory record.
    pub fn supersede(
        &self,
        old_id: &str,
        new_id: &str,
        updated_at_unix_seconds: u64,
    ) -> Result<MemoryRecord> {
        let old_id = canonical_memory_uuid(old_id);
        let new_id = canonical_memory_uuid(new_id);
        if old_id == new_id {
            return Err(MezError::invalid_args(
                "a memory record cannot supersede itself",
            ));
        }
        let mut new_record = self.inspect(&new_id)?;
        let mut record = self.inspect(&old_id)?;
        record.state = MemoryState::Superseded;
        record.apply_updated_at_unix_seconds(updated_at_unix_seconds);
        self.upsert(record.clone())?;
        new_record.supersedes_id = Some(old_id);
        new_record.apply_updated_at_unix_seconds(updated_at_unix_seconds);
        self.upsert(new_record)?;
        Ok(record)
    }

    /// Returns records eligible for retention pruning and optionally deletes them.
    pub fn prune_expired(&self, now_unix_seconds: u64, dry_run: bool) -> Result<Vec<MemoryRecord>> {
        self.enforce_retention(
            MemoryRetentionPolicy {
                now_unix_seconds,
                max_records: None,
                max_bytes: None,
                archive_before_prune: false,
            },
            dry_run,
        )
    }

    /// Enforces expiry, record-count, and byte-count retention policy.
    pub fn enforce_retention(
        &self,
        policy: MemoryRetentionPolicy,
        dry_run: bool,
    ) -> Result<Vec<MemoryRecord>> {
        let records = self.list()?;
        let selected = retention_candidates(&records, policy);
        if !dry_run {
            for record in &selected {
                if policy.archive_before_prune
                    && !matches!(record.state, MemoryState::Archived | MemoryState::Expired)
                {
                    let _ =
                        self.set_state(&record.id, MemoryState::Archived, policy.now_unix_seconds)?;
                } else {
                    let _ = self.delete(&record.id)?;
                }
            }
        }
        Ok(selected)
    }

    /// Exports the store's rows in the legacy TSV shape without mutating it.
    ///
    /// Inspection commands must not create, migrate, or initialize the store,
    /// so this opens the database read-only, performs no schema, migration, or
    /// FTS setup, and returns `None` when the store does not exist yet.
    pub fn export_tsv_read_only(&self) -> Result<Option<String>> {
        let Some(records) = self.list_read_only()? else {
            return Ok(None);
        };
        let mut output = String::new();
        for record in &records {
            output.push_str(&record.encode()?);
            output.push('\n');
        }
        Ok(Some(output))
    }

    /// Lists the store's rows without creating, migrating, or initializing it.
    ///
    /// Returns `None` when the store does not exist yet, so read-only commands
    /// can report that instead of materializing an empty store.
    pub fn list_read_only(&self) -> Result<Option<Vec<MemoryRecord>>> {
        let Some(connection) =
            crate::storage::shared_sqlite::open_shared_database_read_only(&self.path)?
        else {
            return Ok(None);
        };
        let mut statement = connection.prepare(
            "SELECT id, scope, created_at, updated_at, source, priority, kind, state,
                    last_used_at, use_count, confirmed_count, last_confirmed_at,
                    supersedes_id, expires_at, expiration_duration_seconds, content
             FROM memory_records
             ORDER BY id ASC",
        )?;
        let rows = statement.query_map([], row_to_record)?;
        let records = rows
            .collect::<std::result::Result<Vec<_>, _>>()
            .map_err(MezError::from)?;
        Ok(Some(records))
    }

    /// Searches persistent memory with SQLite FTS and metadata filters.
    pub fn search(&self, request: &MemorySearchRequest) -> Result<Vec<MemorySearchResult>> {
        let connection = self.open()?;
        search_records(&connection, request, self.fts_enabled)
    }

    /// Opens and initializes the SQLite-backed persistent memory store.
    fn open(&self) -> Result<Connection> {
        if let Some(parent) = self.path.parent() {
            fs::create_dir_all(parent)?;
            set_private_dir_permissions(parent)?;
        }
        let existed = self.path.exists();
        let mut connection = Connection::open(&self.path)?;
        connection.busy_timeout(MEMORY_STORE_BUSY_TIMEOUT)?;
        #[cfg(test)]
        let gated = MEMORY_CONTENTION_GATE.with(|slot| slot.borrow().is_some());
        #[cfg(test)]
        if gated {
            connection.busy_handler(Some(wait_for_fixture_writer_release))?;
        }
        initialize_schema(&mut connection, self.fts_enabled)?;
        #[cfg(test)]
        if gated {
            connection.busy_timeout(MEMORY_STORE_BUSY_TIMEOUT)?;
        }
        if !existed {
            self.import_legacy_tsv(&mut connection)?;
        }
        set_private_file_permissions(&self.path)?;
        Ok(connection)
    }

    /// Imports a sibling legacy TSV store into a newly-created SQLite store.
    fn import_legacy_tsv(&self, connection: &mut Connection) -> Result<()> {
        let Some(parent) = self.path.parent() else {
            return Ok(());
        };
        let legacy_path = parent.join(LEGACY_TSV_FILE_NAME);
        if !legacy_path.exists() {
            return Ok(());
        }
        let data = fs::read_to_string(legacy_path)?;
        let transaction = connection.transaction()?;
        for line in data.lines().filter(|line| !line.trim().is_empty()) {
            let record = MemoryRecord::decode(line)?;
            upsert_record(&transaction, &record)?;
        }
        transaction.commit()?;
        Ok(())
    }
}

/// Creates the SQLite schema and FTS index for persistent memory.
fn initialize_schema(connection: &mut Connection, fts_enabled: bool) -> Result<()> {
    connection.execute_batch(
        "PRAGMA journal_mode = WAL;
         PRAGMA foreign_keys = ON;
         CREATE TABLE IF NOT EXISTS memory_schema_migrations (
             version INTEGER PRIMARY KEY NOT NULL,
             applied_at INTEGER NOT NULL,
             description TEXT NOT NULL
         );
         CREATE TABLE IF NOT EXISTS memory_records (
             id TEXT PRIMARY KEY NOT NULL,
             scope TEXT NOT NULL,
             created_at INTEGER NOT NULL,
             updated_at INTEGER NOT NULL,
             source TEXT NOT NULL,
             priority INTEGER NOT NULL,
             kind TEXT NOT NULL DEFAULT 'fact',
             state TEXT NOT NULL DEFAULT 'active',
             last_used_at INTEGER,
             use_count INTEGER NOT NULL DEFAULT 0,
             confirmed_count INTEGER NOT NULL DEFAULT 0,
             last_confirmed_at INTEGER,
             supersedes_id TEXT,
             expires_at INTEGER,
             expiration_duration_seconds INTEGER,
             content TEXT NOT NULL,
             scope_text TEXT NOT NULL,
             CHECK (priority >= 0 AND priority <= 255),
             CHECK (kind IN ('preference', 'fact', 'procedure', 'documentation', 'research', 'episode', 'warning', 'scratch')),
             CHECK (state IN ('active', 'stale', 'superseded', 'archived', 'expired'))
         );
         CREATE INDEX IF NOT EXISTS memory_records_scope_idx ON memory_records(scope);
         CREATE INDEX IF NOT EXISTS memory_records_state_kind_idx ON memory_records(state, kind);
         CREATE INDEX IF NOT EXISTS memory_records_priority_updated_idx
             ON memory_records(priority DESC, updated_at DESC, id ASC);
         CREATE INDEX IF NOT EXISTS memory_records_source_idx ON memory_records(source);",
    )?;
    if fts_enabled {
        connection.execute_batch(
            "CREATE VIRTUAL TABLE IF NOT EXISTS memory_records_fts USING fts5(
             id UNINDEXED,
             content,
             kind,
             source,
             scope_text,
             content='memory_records',
             content_rowid='rowid'
         );
         CREATE TRIGGER IF NOT EXISTS memory_records_ai AFTER INSERT ON memory_records BEGIN
             INSERT INTO memory_records_fts(rowid, id, content, kind, source, scope_text)
             VALUES (new.rowid, new.id, new.content, new.kind, new.source, new.scope_text);
         END;
         CREATE TRIGGER IF NOT EXISTS memory_records_ad AFTER DELETE ON memory_records BEGIN
             INSERT INTO memory_records_fts(memory_records_fts, rowid, id, content, kind, source, scope_text)
             VALUES('delete', old.rowid, old.id, old.content, old.kind, old.source, old.scope_text);
         END;
         CREATE TRIGGER IF NOT EXISTS memory_records_au AFTER UPDATE ON memory_records BEGIN
             INSERT INTO memory_records_fts(memory_records_fts, rowid, id, content, kind, source, scope_text)
             VALUES('delete', old.rowid, old.id, old.content, old.kind, old.source, old.scope_text);
             INSERT INTO memory_records_fts(rowid, id, content, kind, source, scope_text)
             VALUES (new.rowid, new.id, new.content, new.kind, new.source, new.scope_text);
         END;",
        )?;
    } else {
        connection.execute_batch(
            "DROP TRIGGER IF EXISTS memory_records_ai;
             DROP TRIGGER IF EXISTS memory_records_ad;
             DROP TRIGGER IF EXISTS memory_records_au;",
        )?;
    }
    ensure_memory_schema_migrations(connection)?;
    connection.execute(
        "INSERT OR IGNORE INTO memory_schema_migrations (version, applied_at, description)
         VALUES (?1, strftime('%s', 'now'), ?2)",
        params![SCHEMA_VERSION, "use UUID memory record identities"],
    )?;
    Ok(())
}

/// Applies additive SQLite migrations for persistent memory records.
fn ensure_memory_schema_migrations(connection: &mut Connection) -> Result<()> {
    let has_duration_column = connection
        .prepare("PRAGMA table_info(memory_records)")?
        .query_map([], |row| row.get::<_, String>(1))?
        .collect::<std::result::Result<Vec<_>, _>>()?
        .iter()
        .any(|name| name == "expiration_duration_seconds");
    if !has_duration_column {
        connection.execute(
            "ALTER TABLE memory_records ADD COLUMN expiration_duration_seconds INTEGER",
            [],
        )?;
    }
    migrate_memory_schema_v3_documentation_kind(connection)?;
    migrate_memory_schema_v4_research_kind(connection)?;
    migrate_memory_schema_v5_uuid_ids(connection)?;
    Ok(())
}

/// Copies memory records through a replacement table with the current kind constraint.
fn rebuild_memory_records_with_current_kind_constraint(connection: &Connection) -> Result<()> {
    connection.execute_batch(
        "DROP TABLE IF EXISTS memory_records_v3;
         CREATE TABLE memory_records_v3 (
             id TEXT PRIMARY KEY NOT NULL,
             scope TEXT NOT NULL,
             created_at INTEGER NOT NULL,
             updated_at INTEGER NOT NULL,
             source TEXT NOT NULL,
             priority INTEGER NOT NULL,
             kind TEXT NOT NULL DEFAULT \"fact\",
             state TEXT NOT NULL DEFAULT \"active\",
             last_used_at INTEGER,
             use_count INTEGER NOT NULL DEFAULT 0,
             confirmed_count INTEGER NOT NULL DEFAULT 0,
             last_confirmed_at INTEGER,
             supersedes_id TEXT,
             expires_at INTEGER,
             expiration_duration_seconds INTEGER,
             content TEXT NOT NULL,
             scope_text TEXT NOT NULL,
             CHECK (priority >= 0 AND priority <= 255),
             CHECK (kind IN (\"preference\", \"fact\", \"procedure\", \"documentation\", \"research\", \"episode\", \"warning\", \"scratch\")),
             CHECK (state IN (\"active\", \"stale\", \"superseded\", \"archived\", \"expired\"))
         );
         INSERT INTO memory_records_v3 (
             id, scope, created_at, updated_at, source, priority, kind, state,
             last_used_at, use_count, confirmed_count, last_confirmed_at,
             supersedes_id, expires_at, expiration_duration_seconds, content,
             scope_text
         )
         SELECT
             id, scope, created_at, updated_at, source, priority, kind, state,
             last_used_at, use_count, confirmed_count, last_confirmed_at,
             supersedes_id, expires_at, expiration_duration_seconds, content,
             scope_text
         FROM memory_records;
         DROP TABLE memory_records;
         ALTER TABLE memory_records_v3 RENAME TO memory_records;",
    )?;
    Ok(())
}

/// Rebuilds the memory table with the v3 kind constraint when needed.
fn migrate_memory_schema_v3_documentation_kind(connection: &Connection) -> Result<()> {
    let version_exists = connection
        .query_row(
            "SELECT 1 FROM memory_schema_migrations WHERE version = 3",
            [],
            |_| Ok(()),
        )
        .optional()?
        .is_some();
    if version_exists {
        return Ok(());
    }
    let create_sql = connection.query_row(
        "SELECT sql FROM sqlite_master WHERE type = \"table\" AND name = \"memory_records\"",
        [],
        |row| row.get::<_, String>(0),
    )?;
    if !create_sql.contains("documentation") {
        rebuild_memory_records_with_current_kind_constraint(connection)?;
    }
    connection.execute(
        "INSERT OR IGNORE INTO memory_schema_migrations (version, applied_at, description) VALUES (3, strftime(\"%s\", \"now\"), \"allow documentation memory kind\")",
        [],
    )?;
    Ok(())
}

/// Rebuilds the memory table with the v4 kind constraint when needed.
fn migrate_memory_schema_v4_research_kind(connection: &Connection) -> Result<()> {
    let version_exists = connection
        .query_row(
            "SELECT 1 FROM memory_schema_migrations WHERE version = 4",
            [],
            |_| Ok(()),
        )
        .optional()?
        .is_some();
    if version_exists {
        return Ok(());
    }
    let create_sql = connection.query_row(
        "SELECT sql FROM sqlite_master WHERE type = \"table\" AND name = \"memory_records\"",
        [],
        |row| row.get::<_, String>(0),
    )?;
    if !create_sql.contains("research") {
        rebuild_memory_records_with_current_kind_constraint(connection)?;
    }
    connection.execute(
        "INSERT OR IGNORE INTO memory_schema_migrations (version, applied_at, description) VALUES (4, strftime(\"%s\", \"now\"), \"allow research memory kind\")",
        [],
    )?;
    Ok(())
}

/// Rewrites legacy record ids and their supersession references as UUIDs.
fn migrate_memory_schema_v5_uuid_ids(connection: &mut Connection) -> Result<()> {
    let version_exists = connection
        .query_row(
            "SELECT 1 FROM memory_schema_migrations WHERE version = 5",
            [],
            |_| Ok(()),
        )
        .optional()?
        .is_some();
    if version_exists {
        return Ok(());
    }

    let transaction = connection.transaction()?;
    let legacy_ids = {
        let mut statement = transaction.prepare("SELECT id FROM memory_records ORDER BY id")?;
        statement
            .query_map([], |row| row.get::<_, String>(0))?
            .collect::<std::result::Result<Vec<_>, _>>()?
            .into_iter()
            .filter(|id| canonical_memory_uuid(id) != *id)
            .collect::<Vec<_>>()
    };
    for legacy_id in legacy_ids {
        let uuid = canonical_memory_uuid(&legacy_id);
        let collision = transaction
            .query_row(
                "SELECT 1 FROM memory_records WHERE id = ?1",
                params![uuid],
                |_| Ok(()),
            )
            .optional()?
            .is_some();
        if collision {
            return Err(MezError::invalid_state(
                "memory UUID migration encountered an identity collision",
            ));
        }
        transaction.execute(
            "UPDATE memory_records SET supersedes_id = ?1 WHERE supersedes_id = ?2",
            params![uuid, legacy_id],
        )?;
        transaction.execute(
            "UPDATE memory_records SET id = ?1 WHERE id = ?2",
            params![uuid, legacy_id],
        )?;
    }
    transaction.execute(
        "INSERT INTO memory_schema_migrations (version, applied_at, description)
         VALUES (5, strftime('%s', 'now'), 'rewrite memory record identities as UUIDs')",
        [],
    )?;
    transaction.commit()?;
    Ok(())
}

/// Inserts or replaces a validated memory record.
fn upsert_record(connection: &Connection, record: &MemoryRecord) -> Result<()> {
    record.validate_for_persistence()?;
    let created_at_unix_seconds = sqlite_i64_from_u64(
        record.created_at_unix_seconds,
        "memory created_at exceeded SQLite integer range",
    )?;
    let updated_at_unix_seconds = sqlite_i64_from_u64(
        record.updated_at_unix_seconds,
        "memory updated_at exceeded SQLite integer range",
    )?;
    let last_used_at_unix_seconds = optional_sqlite_i64_from_u64(
        record.last_used_at_unix_seconds,
        "memory last_used_at exceeded SQLite integer range",
    )?;
    let use_count = sqlite_i64_from_u64(
        record.use_count,
        "memory use_count exceeded SQLite integer range",
    )?;
    let confirmed_count = sqlite_i64_from_u64(
        record.confirmed_count,
        "memory confirmed_count exceeded SQLite integer range",
    )?;
    let last_confirmed_at_unix_seconds = optional_sqlite_i64_from_u64(
        record.last_confirmed_at_unix_seconds,
        "memory last_confirmed_at exceeded SQLite integer range",
    )?;
    let expires_at_unix_seconds = optional_sqlite_i64_from_u64(
        record.expires_at_unix_seconds,
        "memory expires_at exceeded SQLite integer range",
    )?;
    let expiration_duration_seconds = optional_sqlite_i64_from_u64(
        record.expiration_duration_seconds,
        "memory expiration_duration exceeded SQLite integer range",
    )?;
    connection.execute(
        "INSERT INTO memory_records (
             id, scope, created_at, updated_at, source, priority, kind, state,
             last_used_at, use_count, confirmed_count, last_confirmed_at,
             supersedes_id, expires_at, expiration_duration_seconds, content, scope_text
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17)
         ON CONFLICT(id) DO UPDATE SET
             scope = excluded.scope,
             created_at = excluded.created_at,
             updated_at = excluded.updated_at,
             source = excluded.source,
             priority = excluded.priority,
             kind = excluded.kind,
             state = excluded.state,
             last_used_at = excluded.last_used_at,
             use_count = excluded.use_count,
             confirmed_count = excluded.confirmed_count,
             last_confirmed_at = excluded.last_confirmed_at,
             supersedes_id = excluded.supersedes_id,
             expires_at = excluded.expires_at,
             expiration_duration_seconds = excluded.expiration_duration_seconds,
             content = excluded.content,
             scope_text = excluded.scope_text",
        params![
            record.id,
            encode_scope(&record.scope),
            created_at_unix_seconds,
            updated_at_unix_seconds,
            source_name(record.source),
            record.priority,
            kind_name(record.kind),
            state_name(record.state),
            last_used_at_unix_seconds,
            use_count,
            confirmed_count,
            last_confirmed_at_unix_seconds,
            record.supersedes_id,
            expires_at_unix_seconds,
            expiration_duration_seconds,
            record.content,
            scope_text(&record.scope),
        ],
    )?;
    Ok(())
}

/// Converts a SQLite result row into a typed memory record.
fn row_to_record(row: &rusqlite::Row<'_>) -> rusqlite::Result<MemoryRecord> {
    let scope: String = row.get(1)?;
    let source: String = row.get(4)?;
    let kind: String = row.get(6)?;
    let state: String = row.get(7)?;
    let priority: i64 = row.get(5)?;
    Ok(MemoryRecord {
        id: row.get(0)?,
        scope: decode_scope(&scope).map_err(|error| rusqlite_from_mez_error(error.into()))?,
        created_at_unix_seconds: row_u64(row, 2, "invalid memory created_at")?,
        updated_at_unix_seconds: row_u64(row, 3, "invalid memory updated_at")?,
        source: parse_source(&source).map_err(|error| rusqlite_from_mez_error(error.into()))?,
        priority: u8::try_from(priority).map_err(|_| {
            rusqlite::Error::FromSqlConversionFailure(
                5,
                rusqlite::types::Type::Integer,
                Box::new(MezError::invalid_args("invalid memory priority")),
            )
        })?,
        kind: parse_kind(&kind).map_err(|error| rusqlite_from_mez_error(error.into()))?,
        state: parse_state(&state).map_err(|error| rusqlite_from_mez_error(error.into()))?,
        last_used_at_unix_seconds: optional_row_u64(row, 8, "invalid memory last_used_at")?,
        use_count: row_u64(row, 9, "invalid memory use_count")?,
        confirmed_count: row_u64(row, 10, "invalid memory confirmed_count")?,
        last_confirmed_at_unix_seconds: optional_row_u64(
            row,
            11,
            "invalid memory last_confirmed_at",
        )?,
        supersedes_id: row.get(12)?,
        expires_at_unix_seconds: optional_row_u64(row, 13, "invalid memory expires_at")?,
        expiration_duration_seconds: optional_row_u64(
            row,
            14,
            "invalid memory expiration_duration",
        )?,
        content: row.get(15)?,
    })
}

fn select_memory_record(connection: &Connection, id: &str) -> Result<Option<MemoryRecord>> {
    connection
        .query_row(
            "SELECT id, scope, created_at, updated_at, source, priority, kind, state,
                    last_used_at, use_count, confirmed_count, last_confirmed_at,
                    supersedes_id, expires_at, expiration_duration_seconds, content
             FROM memory_records
             WHERE id = ?1",
            params![id],
            row_to_record,
        )
        .optional()
        .map_err(MezError::from)
}

fn memory_record_revision(record: &MemoryRecord) -> Result<String> {
    let encoded = record.encode()?;
    Ok(Sha256::digest(encoded.as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect())
}

fn validate_revision_token(value: &str, name: &str) -> Result<()> {
    if value.len() != 64
        || !value
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
    {
        return Err(MezError::invalid_args(format!(
            "{name} must be a lowercase SHA-256 digest"
        )));
    }
    Ok(())
}

/// Converts one unsigned integer into a SQLite-compatible signed integer.
fn sqlite_i64_from_u64(value: u64, message: &'static str) -> Result<i64> {
    i64::try_from(value).map_err(|_| MezError::invalid_args(message))
}

/// Converts one optional unsigned integer into a SQLite-compatible signed integer.
fn optional_sqlite_i64_from_u64(value: Option<u64>, message: &'static str) -> Result<Option<i64>> {
    value
        .map(|value| sqlite_i64_from_u64(value, message))
        .transpose()
}

/// Reads one SQLite integer column into a checked unsigned integer.
fn row_u64(row: &rusqlite::Row<'_>, index: usize, message: &'static str) -> rusqlite::Result<u64> {
    let value: i64 = row.get(index)?;
    u64::try_from(value).map_err(|_| {
        rusqlite::Error::FromSqlConversionFailure(
            index,
            rusqlite::types::Type::Integer,
            Box::new(MezError::invalid_args(message)),
        )
    })
}

/// Reads one optional SQLite integer column into a checked unsigned integer.
fn optional_row_u64(
    row: &rusqlite::Row<'_>,
    index: usize,
    message: &'static str,
) -> rusqlite::Result<Option<u64>> {
    let value: Option<i64> = row.get(index)?;
    value
        .map(|value| {
            u64::try_from(value).map_err(|_| {
                rusqlite::Error::FromSqlConversionFailure(
                    index,
                    rusqlite::types::Type::Integer,
                    Box::new(MezError::invalid_args(message)),
                )
            })
        })
        .transpose()
}

/// Converts a Mezzanine parse error into a SQLite row conversion error.
fn rusqlite_from_mez_error(error: MezError) -> rusqlite::Error {
    rusqlite::Error::FromSqlConversionFailure(0, rusqlite::types::Type::Text, Box::new(error))
}

/// Builds searchable scope text for the FTS index.
fn scope_text(scope: &MemoryScope) -> String {
    match scope {
        MemoryScope::Global => "global".to_string(),
        MemoryScope::Project { root } => format!("project {root}"),
        MemoryScope::Session { session_id } => format!("session {session_id}"),
        MemoryScope::Window {
            session_id,
            window_id,
        } => format!("window {session_id} {window_id}"),
        MemoryScope::Pane {
            session_id,
            pane_id,
        } => format!("pane {session_id} {pane_id}"),
        MemoryScope::Agent {
            session_id,
            agent_id,
        } => format!("agent {session_id} {agent_id}"),
    }
}

/// Searches SQLite-backed memory records with deterministic fallback ranking.
fn search_records(
    connection: &Connection,
    request: &MemorySearchRequest,
    fts_enabled: bool,
) -> Result<Vec<MemorySearchResult>> {
    if let Some(id) = request
        .query
        .as_deref()
        .filter(|query| is_memory_uuid(query))
    {
        return search_records_by_uuid(connection, request, id);
    }
    if let Some(query) = request
        .query
        .as_deref()
        .filter(|query| fts_enabled && !query.trim().is_empty())
    {
        let fts_query = normalized_fts_query(query);
        if fts_query.is_empty() {
            search_records_without_query(connection, request)
        } else {
            search_records_with_query(connection, request, &fts_query)
        }
    } else {
        search_records_without_query(connection, request)
    }
}

/// Retrieves one UUID-addressed memory record while preserving metadata filters.
fn search_records_by_uuid(
    connection: &Connection,
    request: &MemorySearchRequest,
    id: &str,
) -> Result<Vec<MemorySearchResult>> {
    let id = canonical_memory_uuid(id);
    let mut statement = connection.prepare(
        "SELECT id, scope, created_at, updated_at, source, priority, kind, state,
                last_used_at, use_count, confirmed_count, last_confirmed_at,
                supersedes_id, expires_at, expiration_duration_seconds, content
         FROM memory_records
         WHERE id = ?1",
    )?;
    let record = statement.query_row(params![id], row_to_record).optional()?;
    Ok(record
        .filter(|record| record_matches_request(record, request))
        .map(|record| {
            vec![MemorySearchResult {
                score: deterministic_score(&record),
                record,
                fts_rank: None,
                reason: "exact UUID match plus deterministic metadata ranking".to_string(),
            }]
        })
        .unwrap_or_default())
}

/// Normalizes untrusted free text into a safe SQLite FTS5 query.
fn normalized_fts_query(query: &str) -> String {
    query
        .split(|ch: char| !ch.is_alphanumeric())
        .filter(|term| !term.is_empty())
        .map(|term| format!("\"{}\"", term.replace('"', "\"\"")))
        .collect::<Vec<_>>()
        .join(" ")
}

/// Searches memory records through FTS5 before applying metadata filters.
fn search_records_with_query(
    connection: &Connection,
    request: &MemorySearchRequest,
    fts_query: &str,
) -> Result<Vec<MemorySearchResult>> {
    let mut statement = connection.prepare(
        "SELECT r.id, r.scope, r.created_at, r.updated_at, r.source, r.priority,
                r.kind, r.state, r.last_used_at, r.use_count, r.confirmed_count,
                r.last_confirmed_at, r.supersedes_id, r.expires_at,
                r.expiration_duration_seconds, r.content,
                bm25(memory_records_fts) AS rank
         FROM memory_records_fts
         JOIN memory_records r ON r.rowid = memory_records_fts.rowid
         WHERE memory_records_fts MATCH ?1
         ORDER BY rank ASC, r.priority DESC, r.updated_at DESC, r.id ASC",
    )?;
    let rows = statement.query_map(params![fts_query], |row| {
        Ok((row_to_record(row)?, row.get::<_, f64>(16)?))
    })?;
    let mut results = Vec::new();
    for row in rows {
        let (record, rank) = row?;
        if !record_matches_request(&record, request) {
            continue;
        }
        let score = deterministic_score(&record) - rank;
        results.push(MemorySearchResult {
            record,
            score,
            fts_rank: Some(rank),
            reason: "fts query match plus deterministic metadata ranking".to_string(),
        });
    }
    results.sort_by(compare_memory_search_results);
    results.truncate(search_limit(request.limit) as usize);
    Ok(results)
}

/// Searches memory records by metadata-only deterministic fallback order.
fn search_records_without_query(
    connection: &Connection,
    request: &MemorySearchRequest,
) -> Result<Vec<MemorySearchResult>> {
    let mut statement = connection.prepare(
        "SELECT id, scope, created_at, updated_at, source, priority, kind, state,
                last_used_at, use_count, confirmed_count, last_confirmed_at,
                supersedes_id, expires_at, expiration_duration_seconds, content
         FROM memory_records
         ORDER BY priority DESC, updated_at DESC, id ASC",
    )?;
    let rows = statement.query_map([], row_to_record)?;
    let mut results = Vec::new();
    for row in rows {
        let record = row?;
        if !record_matches_request(&record, request) {
            continue;
        }
        results.push(MemorySearchResult {
            score: deterministic_score(&record),
            record,
            fts_rank: None,
            reason: "deterministic priority updated_at id fallback".to_string(),
        });
    }
    results.sort_by(compare_memory_search_results);
    results.truncate(search_limit(request.limit) as usize);
    Ok(results)
}

/// Returns the bounded search limit used for database queries and final output.
fn search_limit(limit: usize) -> i64 {
    if limit == 0 {
        50
    } else {
        limit.min(500) as i64
    }
}

/// Returns whether a record satisfies metadata filters.
fn record_matches_request(record: &MemoryRecord, request: &MemorySearchRequest) -> bool {
    request
        .scope
        .as_ref()
        .is_none_or(|scope| scope == &record.scope)
        && request.kind.is_none_or(|kind| kind == record.kind)
        && request.state.is_none_or(|state| state == record.state)
        && request.source.is_none_or(|source| source == record.source)
}

/// Computes a deterministic non-FTS score from metadata.
fn deterministic_score(record: &MemoryRecord) -> f64 {
    f64::from(record.priority)
        + (record.updated_at_unix_seconds as f64 / 86_400.0).min(10_000.0)
        + (record.use_count as f64).min(1_000.0)
        + (record.confirmed_count as f64 * 2.0).min(1_000.0)
}

/// Selects records that exceed the configured retention policy.
fn retention_candidates(
    records: &[MemoryRecord],
    policy: MemoryRetentionPolicy,
) -> Vec<MemoryRecord> {
    let mut selected = Vec::new();
    let mut selected_ids = std::collections::BTreeSet::new();
    for record in records {
        if record.state == MemoryState::Expired
            || record
                .expires_at_unix_seconds
                .is_some_and(|expires_at| expires_at <= policy.now_unix_seconds)
        {
            selected_ids.insert(record.id.clone());
            selected.push(record.clone());
        }
    }

    if let Some(max_records) = policy.max_records
        && records.len() > max_records
    {
        let mut ordered = records.to_vec();
        ordered.sort_by(compare_retention_records);
        for record in ordered.into_iter().take(records.len() - max_records) {
            if selected_ids.insert(record.id.clone()) {
                selected.push(record);
            }
        }
    }

    if let Some(max_bytes) = policy.max_bytes {
        let mut ordered = records.to_vec();
        ordered.sort_by(compare_retention_records);
        let mut retained_bytes = records
            .iter()
            .map(|record| record.content.len())
            .sum::<usize>();
        for record in ordered {
            if retained_bytes <= max_bytes {
                break;
            }
            retained_bytes = retained_bytes.saturating_sub(record.content.len());
            if selected_ids.insert(record.id.clone()) {
                selected.push(record);
            }
        }
    }

    selected.sort_by(compare_retention_records);
    selected
}

/// Orders lower-value memory records before records that should be retained.
fn compare_retention_records(left: &MemoryRecord, right: &MemoryRecord) -> Ordering {
    retention_state_rank(left.state)
        .cmp(&retention_state_rank(right.state))
        .then_with(|| left.priority.cmp(&right.priority))
        .then_with(|| left.confirmed_count.cmp(&right.confirmed_count))
        .then_with(|| left.use_count.cmp(&right.use_count))
        .then_with(|| {
            left.updated_at_unix_seconds
                .cmp(&right.updated_at_unix_seconds)
        })
        .then_with(|| left.id.cmp(&right.id))
}

/// Returns the pruning precedence for one lifecycle state.
fn retention_state_rank(state: MemoryState) -> u8 {
    match state {
        MemoryState::Expired => 0,
        MemoryState::Superseded => 1,
        MemoryState::Archived => 2,
        MemoryState::Stale => 3,
        MemoryState::Active => 4,
    }
}
