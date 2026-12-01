//! SQLite connection policy and schema lifecycle for the session catalog.

use std::path::Path;
use std::time::Duration;

use rusqlite::{Connection, OpenFlags};

use crate::error::{Result, TranscriptStoreError};

use super::SCHEMA_VERSION;

/// Result of opening and validating the catalog during host initialization.
pub(super) enum InitializationOpen {
    /// The catalog schema and bounded integrity check succeeded.
    Ready(Connection),
    /// SQLite identified the existing file as corrupt or not a database.
    RebuildRequired,
}

/// Internal schema failure preserving SQLite error codes until recovery policy
/// has distinguished corruption from operational and version failures.
enum SchemaFailure {
    Sqlite(rusqlite::Error),
    Integrity(String),
    Semantic(TranscriptStoreError),
}

/// Busy wait used by one interactive catalog read.
///
/// Interactive reads run inside the serialized runtime actor while handling
/// input, so a contended writer must not park key handling for the standard
/// one-second wait.
pub(super) const INTERACTIVE_CATALOG_BUSY_TIMEOUT: Duration = Duration::from_millis(250);

/// Opens one short-lived configured catalog connection.
pub(super) fn open(path: &Path) -> Result<Connection> {
    open_inner_with_busy_timeout(path, Duration::from_secs(1))
        .map_err(SchemaFailure::into_mez_error)
}

/// Opens one catalog connection for an interactive read.
///
/// A contended writer maps to the caller's retryable diagnostic instead of the
/// standard busy timeout, so the picker can report the contention and the user
/// can retry without freezing the pane.
pub(super) fn open_interactive(path: &Path, busy_message: &str) -> Result<Connection> {
    open_inner_with_busy_timeout(path, INTERACTIVE_CATALOG_BUSY_TIMEOUT)
        .map_err(|error| error.into_interactive_mez_error(busy_message))
}

/// Opens an existing catalog read-only without creating or migrating it.
pub(super) fn open_read_only(path: &Path) -> rusqlite::Result<Connection> {
    let connection = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    connection.busy_timeout(Duration::from_secs(1))?;
    Ok(connection)
}

/// Opens and validates an existing catalog while retaining exact corruption
/// classification for the initialization recovery path.
pub(super) fn open_for_initialization(path: &Path) -> Result<InitializationOpen> {
    match open_inner_with_busy_timeout(path, Duration::from_secs(1)).and_then(|connection| {
        validate_inner(&connection)?;
        Ok(connection)
    }) {
        Ok(connection) => Ok(InitializationOpen::Ready(connection)),
        Err(SchemaFailure::Integrity(_)) => Ok(InitializationOpen::RebuildRequired),
        Err(SchemaFailure::Sqlite(error)) if is_corruption(&error) => {
            Ok(InitializationOpen::RebuildRequired)
        }
        Err(error) => Err(error.into_mez_error()),
    }
}

/// Opens and configures one catalog connection without discarding SQLite codes.
fn open_inner_with_busy_timeout(
    path: &Path,
    busy_timeout: Duration,
) -> std::result::Result<Connection, SchemaFailure> {
    let connection = Connection::open(path).map_err(SchemaFailure::Sqlite)?;
    connection
        .busy_timeout(busy_timeout)
        .map_err(SchemaFailure::Sqlite)?;
    connection
        .execute_batch(
            "PRAGMA foreign_keys = ON;
         PRAGMA trusted_schema = OFF;
         PRAGMA journal_mode = WAL;",
        )
        .map_err(SchemaFailure::Sqlite)?;
    initialize_schema(&connection)?;
    Ok(connection)
}

/// Performs a bounded integrity check without enumerating session payloads.
pub(super) fn validate(connection: &Connection) -> Result<()> {
    validate_inner(connection).map_err(SchemaFailure::into_mez_error)
}

/// Performs the bounded integrity query while preserving corruption details.
fn validate_inner(connection: &Connection) -> std::result::Result<(), SchemaFailure> {
    let result: String = connection
        .query_row("PRAGMA quick_check", [], |row| row.get(0))
        .map_err(SchemaFailure::Sqlite)?;
    if result != "ok" {
        return Err(SchemaFailure::Integrity(result));
    }
    Ok(())
}

/// Checkpoints a rebuilt database into one self-contained replacement file.
pub(super) fn prepare_for_replacement(connection: &Connection) -> Result<()> {
    validate(connection)?;
    connection.execute_batch(
        "PRAGMA wal_checkpoint(TRUNCATE);
         PRAGMA journal_mode = DELETE;",
    )?;
    Ok(())
}

/// Converts an unsigned metadata value into SQLite's signed integer domain.
pub(super) fn sqlite_i64(value: u64, field: &str) -> Result<i64> {
    i64::try_from(value).map_err(|_| {
        TranscriptStoreError::invalid_args(format!(
            "saved-conversation catalog {field} exceeds SQLite integer range"
        ))
    })
}

/// Creates schema v3, migrates v1 and v2 in place, or rejects unsupported versions.
fn initialize_schema(connection: &Connection) -> std::result::Result<(), SchemaFailure> {
    let version: i64 = connection
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .map_err(SchemaFailure::Sqlite)?;
    if version == SCHEMA_VERSION {
        return Ok(());
    }

    connection
        .execute_batch("BEGIN IMMEDIATE;")
        .map_err(SchemaFailure::Sqlite)?;
    let result = initialize_schema_locked(connection);
    match result {
        Ok(()) => connection
            .execute_batch("COMMIT;")
            .map_err(SchemaFailure::Sqlite),
        Err(error) => {
            let _ = connection.execute_batch("ROLLBACK;");
            Err(error)
        }
    }
}

/// Creates or validates the schema while the caller holds a write transaction.
fn initialize_schema_locked(connection: &Connection) -> std::result::Result<(), SchemaFailure> {
    let version: i64 = connection
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .map_err(SchemaFailure::Sqlite)?;
    match version {
        0 => connection
            .execute_batch(
                "CREATE TABLE saved_conversations (
                 conversation_id TEXT PRIMARY KEY NOT NULL,
                 conversation_kind TEXT NOT NULL DEFAULT 'root'
                     CHECK (conversation_kind IN ('root', 'subagent')),
                 name TEXT,
                 named_at INTEGER CHECK (named_at >= 0),
                 name_preferred INTEGER NOT NULL DEFAULT 1
                     CHECK (name_preferred IN (0, 1)),
                 entry_count INTEGER NOT NULL DEFAULT 0 CHECK (entry_count >= 0),
                 first_created_at INTEGER NOT NULL CHECK (first_created_at >= 0),
                 last_created_at INTEGER NOT NULL CHECK (last_created_at >= 0),
                 last_turn_id TEXT NOT NULL DEFAULT '',
                 agent_id TEXT NOT NULL DEFAULT '',
                 pane_id TEXT NOT NULL DEFAULT '',
                 directory TEXT,
                 project_root TEXT,
                 initial_prompt TEXT,
                 latest_user_prompt TEXT,
                 has_transcript INTEGER NOT NULL DEFAULT 0
                     CHECK (has_transcript IN (0, 1)),
                 has_presentation INTEGER NOT NULL DEFAULT 0
                     CHECK (has_presentation IN (0, 1)),
                 payload_layout TEXT NOT NULL DEFAULT 'directory'
                     CHECK (payload_layout IN ('directory', 'legacy-tsv')),
                 archived_at INTEGER CHECK (archived_at >= 0),
                 archive_compressed_bytes INTEGER CHECK (archive_compressed_bytes >= 0),
                 archive_sha256 TEXT CHECK (
                     length(archive_sha256) = 64
                     AND archive_sha256 NOT GLOB '*[^0-9a-f]*'
                 ),
                 catalog_updated_at INTEGER NOT NULL CHECK (catalog_updated_at >= 0),
                 CHECK ((name IS NULL) = (named_at IS NULL)),
                 CHECK (
                     (archived_at IS NULL
                      AND archive_compressed_bytes IS NULL
                      AND archive_sha256 IS NULL)
                     OR
                     (archived_at IS NOT NULL
                      AND archive_compressed_bytes IS NOT NULL
                      AND archive_sha256 IS NOT NULL)
                 )
             );
             CREATE INDEX saved_conversations_latest_root
                 ON saved_conversations(
                     archived_at,
                     conversation_kind,
                     last_created_at DESC,
                     first_created_at DESC,
                     conversation_id
                 );
             CREATE INDEX saved_conversations_picker
                 ON saved_conversations(
                     archived_at,
                     conversation_kind,
                     (name IS NOT NULL AND name_preferred = 1) DESC,
                     last_created_at DESC,
                     first_created_at DESC,
                     conversation_id
                 );
             CREATE INDEX saved_conversations_directory_picker
                 ON saved_conversations(
                     archived_at,
                     directory,
                     conversation_kind,
                     (name IS NOT NULL AND name_preferred = 1) DESC,
                     last_created_at DESC,
                     first_created_at DESC,
                     conversation_id
                 );
             CREATE INDEX saved_conversations_project_picker
                 ON saved_conversations(
                     archived_at, project_root, conversation_kind,
                     (name IS NOT NULL AND name_preferred = 1) DESC,
                     last_created_at DESC, first_created_at DESC, conversation_id
                 );
             CREATE INDEX saved_conversations_pruning
                 ON saved_conversations(
                     archived_at,
                     last_created_at,
                     first_created_at,
                     conversation_id
                 );
             CREATE INDEX saved_conversations_name_nocase
                 ON saved_conversations(name COLLATE NOCASE)
                 WHERE name IS NOT NULL;
             PRAGMA user_version = 4;",
            )
            .map_err(SchemaFailure::Sqlite)?,
        1 => {
            migrate_v1_to_v2(connection)?;
            migrate_v2_to_v3(connection)?;
            migrate_v3_to_v4(connection)?;
        }
        2 => {
            migrate_v2_to_v3(connection)?;
            migrate_v3_to_v4(connection)?;
        }
        3 => migrate_v3_to_v4(connection)?,
        SCHEMA_VERSION => {}
        future if future > SCHEMA_VERSION => {
            return Err(SchemaFailure::Semantic(
                TranscriptStoreError::invalid_state(format!(
                    "saved-conversation catalog schema version {future} is newer than supported version {SCHEMA_VERSION}"
                )),
            ));
        }
        other => {
            return Err(SchemaFailure::Semantic(
                TranscriptStoreError::invalid_state(format!(
                    "unsupported saved-conversation catalog schema version {other}"
                )),
            ));
        }
    }
    Ok(())
}

/// Rebuilds the v1 table with archive lifecycle columns and lifecycle-leading indexes.
fn migrate_v1_to_v2(connection: &Connection) -> std::result::Result<(), SchemaFailure> {
    connection
        .execute_batch(
            "ALTER TABLE saved_conversations RENAME TO saved_conversations_v1;
             CREATE TABLE saved_conversations (
                 conversation_id TEXT PRIMARY KEY NOT NULL,
                 conversation_kind TEXT NOT NULL DEFAULT 'root'
                     CHECK (conversation_kind IN ('root', 'subagent')),
                 name TEXT,
                 named_at INTEGER CHECK (named_at >= 0),
                 entry_count INTEGER NOT NULL DEFAULT 0 CHECK (entry_count >= 0),
                 first_created_at INTEGER NOT NULL CHECK (first_created_at >= 0),
                 last_created_at INTEGER NOT NULL CHECK (last_created_at >= 0),
                 last_turn_id TEXT NOT NULL DEFAULT '',
                 agent_id TEXT NOT NULL DEFAULT '',
                 pane_id TEXT NOT NULL DEFAULT '',
                 directory TEXT,
                 initial_prompt TEXT,
                 latest_user_prompt TEXT,
                 has_transcript INTEGER NOT NULL DEFAULT 0
                     CHECK (has_transcript IN (0, 1)),
                 has_presentation INTEGER NOT NULL DEFAULT 0
                     CHECK (has_presentation IN (0, 1)),
                 payload_layout TEXT NOT NULL DEFAULT 'directory'
                     CHECK (payload_layout IN ('directory', 'legacy-tsv')),
                 archived_at INTEGER CHECK (archived_at >= 0),
                 archive_compressed_bytes INTEGER CHECK (archive_compressed_bytes >= 0),
                 archive_sha256 TEXT CHECK (
                     length(archive_sha256) = 64
                     AND archive_sha256 NOT GLOB '*[^0-9a-f]*'
                 ),
                 catalog_updated_at INTEGER NOT NULL CHECK (catalog_updated_at >= 0),
                 CHECK ((name IS NULL) = (named_at IS NULL)),
                 CHECK (
                     (archived_at IS NULL
                      AND archive_compressed_bytes IS NULL
                      AND archive_sha256 IS NULL)
                     OR
                     (archived_at IS NOT NULL
                      AND archive_compressed_bytes IS NOT NULL
                      AND archive_sha256 IS NOT NULL)
                 )
             );
             INSERT INTO saved_conversations (
                 conversation_id, conversation_kind, name, named_at,
                 entry_count, first_created_at, last_created_at,
                 last_turn_id, agent_id, pane_id, directory,
                 initial_prompt, latest_user_prompt, has_transcript,
                 has_presentation, payload_layout, catalog_updated_at
             )
             SELECT conversation_id, conversation_kind, name, named_at,
                    entry_count, first_created_at, last_created_at,
                    last_turn_id, agent_id, pane_id, directory,
                    initial_prompt, latest_user_prompt, has_transcript,
                    has_presentation, payload_layout, catalog_updated_at
             FROM saved_conversations_v1;
             DROP TABLE saved_conversations_v1;
             CREATE INDEX saved_conversations_latest_root
                 ON saved_conversations(
                     archived_at, conversation_kind, last_created_at DESC,
                     first_created_at DESC, conversation_id
                 );
             CREATE INDEX saved_conversations_picker
                 ON saved_conversations(
                     archived_at, conversation_kind, (name IS NOT NULL) DESC,
                     last_created_at DESC, first_created_at DESC, conversation_id
                 );
             CREATE INDEX saved_conversations_directory_picker
                 ON saved_conversations(
                     archived_at, directory, conversation_kind,
                     (name IS NOT NULL) DESC, last_created_at DESC,
                     first_created_at DESC, conversation_id
                 );
             CREATE INDEX saved_conversations_pruning
                 ON saved_conversations(
                     archived_at, last_created_at, first_created_at, conversation_id
                 );
             CREATE INDEX saved_conversations_name_nocase
                 ON saved_conversations(name COLLATE NOCASE)
                 WHERE name IS NOT NULL;
             PRAGMA user_version = 2;",
        )
        .map_err(SchemaFailure::Sqlite)
}

/// Adds the preferred-name column and rebuilds the picker indexes for schema v3.
///
/// Existing rows keep the preferred-name default, so every name stored before
/// this version stays durable and keeps its named-first picker rank.
fn migrate_v2_to_v3(connection: &Connection) -> std::result::Result<(), SchemaFailure> {
    connection
        .execute_batch(
            "ALTER TABLE saved_conversations
                 ADD COLUMN name_preferred INTEGER NOT NULL DEFAULT 1
                     CHECK (name_preferred IN (0, 1));
             DROP INDEX saved_conversations_picker;
             DROP INDEX saved_conversations_directory_picker;
             CREATE INDEX saved_conversations_picker
                 ON saved_conversations(
                     archived_at, conversation_kind,
                     (name IS NOT NULL AND name_preferred = 1) DESC,
                     last_created_at DESC, first_created_at DESC, conversation_id
                 );
             CREATE INDEX saved_conversations_directory_picker
                 ON saved_conversations(
                     archived_at, directory, conversation_kind,
                     (name IS NOT NULL AND name_preferred = 1) DESC,
                     last_created_at DESC, first_created_at DESC, conversation_id
                 );
             PRAGMA user_version = 3;",
        )
        .map_err(SchemaFailure::Sqlite)
}

/// Adds an indexed project identity without rewriting saved working directories.
/// The versioned migration resolves existing directory columns only once, not
/// on every interactive picker query; unavailable paths retain a NULL key.
fn migrate_v3_to_v4(connection: &Connection) -> std::result::Result<(), SchemaFailure> {
    connection
        .execute_batch(
            "ALTER TABLE saved_conversations ADD COLUMN project_root TEXT;
             CREATE INDEX saved_conversations_project_picker
                 ON saved_conversations(
                     archived_at, project_root, conversation_kind,
                     (name IS NOT NULL AND name_preferred = 1) DESC,
                     last_created_at DESC, first_created_at DESC, conversation_id
                 );
             PRAGMA user_version = 4;",
        )
        .map_err(SchemaFailure::Sqlite)?;
    let mut statement = connection
        .prepare("SELECT conversation_id, directory FROM saved_conversations WHERE directory IS NOT NULL")
        .map_err(SchemaFailure::Sqlite)?;
    let rows = statement
        .query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })
        .map_err(SchemaFailure::Sqlite)?
        .collect::<rusqlite::Result<Vec<_>>>()
        .map_err(SchemaFailure::Sqlite)?;
    drop(statement);
    for (conversation_id, directory) in rows {
        if let Some(project_root) =
            super::super::store::saved_session_project_root(Some(&directory))
        {
            connection
                .execute(
                    "UPDATE saved_conversations SET project_root = ?1 WHERE conversation_id = ?2",
                    rusqlite::params![project_root, conversation_id],
                )
                .map_err(SchemaFailure::Sqlite)?;
        }
    }
    Ok(())
}

/// Returns whether one SQLite failure proves the file needs reconstruction.
fn is_corruption(error: &rusqlite::Error) -> bool {
    matches!(
        error.sqlite_error_code(),
        Some(rusqlite::ErrorCode::DatabaseCorrupt | rusqlite::ErrorCode::NotADatabase)
    )
}

impl SchemaFailure {
    /// Converts a non-recoverable schema failure into the shared product error.
    fn into_mez_error(self) -> TranscriptStoreError {
        match self {
            Self::Sqlite(error) => error.into(),
            Self::Integrity(result) => TranscriptStoreError::invalid_state(format!(
                "saved-conversation catalog integrity check failed: {result}"
            )),
            Self::Semantic(error) => error,
        }
    }

    /// Returns whether this failure is a contended database lock.
    fn is_busy(&self) -> bool {
        matches!(
            self,
            Self::Sqlite(rusqlite::Error::SqliteFailure(error, _))
                if matches!(
                    error.code,
                    rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked
                )
        )
    }

    /// Converts the failure, mapping one contended lock to a retryable message.
    fn into_interactive_mez_error(self, busy_message: &str) -> TranscriptStoreError {
        if self.is_busy() {
            TranscriptStoreError::invalid_state(busy_message)
        } else {
            self.into_mez_error()
        }
    }
}
