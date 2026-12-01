//! Bounded private SQLite mechanics shared by Mezzanine stores.
//!
//! This leaf owns only transport-level database mechanics: private open modes,
//! busy-timeout contention handling, schema-version inspection, the one-shot
//! legacy import transaction, private file and directory permissions, the
//! integrity check, and the historical TSV export shape. It deliberately owns
//! no schema, filename, durability or custody policy: each calling repository
//! keeps its own tables, versions and retention rules.
//!
//! Concurrency convention: rusqlite is synchronous, so callers run every call
//! on the blocking pool and never on the async reactor. WAL allows one writer
//! plus concurrent readers, so short-lived CLI readers never block the daemon
//! writer and writer contention is bounded by [`SHARED_BUSY_TIMEOUT_MS`]
//! instead of an unbounded lock retry loop.
//!
//! Database boundary policy: one database per concern. This leaf never creates,
//! migrates or writes any store other than the one it is handed: it touches the
//! database file, that file's `-wal`/`-shm` sidecars, and the database's parent
//! directory, which it creates and restricts to 0700. The parent directory must
//! therefore be a store root owned by the same user, never a shared or
//! world-writable directory.

use std::cmp::Ordering;
use std::fs;
use std::io::Read;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};
use rustix::fs::{Mode, OFlags, open};

pub use error::{MezSqliteError, MezSqliteErrorKind, Result};

mod error;

/// Busy timeout applied to every shared database connection.
///
/// Five seconds matches the longest historical flock wait, so a contended
/// writer fails with a retryable database error instead of parking forever.
pub const SHARED_BUSY_TIMEOUT_MS: u64 = 5_000;

/// Migration-marker table shared by every converted store.
const MIGRATION_TABLE: &str = "storage_migrations";

/// Private file mode applied to databases and their sidecar files.
const PRIVATE_FILE_MODE: u32 = 0o600;

/// Private directory mode applied to database parent directories.
const PRIVATE_DIRECTORY_MODE: u32 = 0o700;

/// Schema state observed when a shared database is opened.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SharedSchemaState {
    /// The database carried no schema version yet, so the caller owns schema
    /// creation and must write the version inside the same transaction.
    Fresh,
    /// The database already carries the expected schema version.
    Current,
}

/// Opens one private shared database with the shared connection setup.
///
/// The parent directory and the database file are created with private
/// permissions when absent, WAL journalling and `foreign_keys` are enabled, and
/// the busy timeout is [`SHARED_BUSY_TIMEOUT_MS`]. `expected_version` is the
/// schema version the calling store owns; a version that is newer or lower is
/// rejected with an actionable error rather than silently accepted.
pub fn open_shared_database(
    path: &Path,
    expected_version: i64,
    durability: Durability,
) -> Result<(Connection, SharedSchemaState)> {
    ensure_private_parent(path)?;
    let connection = Connection::open(path)
        .map_err(|error| MezSqliteError::invalid_state(format!("open database failed: {error}")))?;
    configure_connection(&connection, durability)?;
    let state = prepare_schema(&connection, path, expected_version)?;
    enforce_private_permissions(path)?;
    Ok((connection, state))
}

/// Applies the shared pragmas to one connection.
pub fn configure_connection(connection: &Connection, durability: Durability) -> Result<()> {
    connection
        .busy_timeout(Duration::from_millis(SHARED_BUSY_TIMEOUT_MS))
        .map_err(database_error)?;
    let Durability::WalNormal = durability;
    connection
        .execute_batch(
            "PRAGMA journal_mode = WAL;\n PRAGMA foreign_keys = ON;\n PRAGMA synchronous = NORMAL;",
        )
        .map_err(database_error)
}

/// Journal and durability policy selected by the owning repository.
///
/// The leaf applies the pragmas but never chooses them: a repository that wants
/// a different durability contract passes a different variant instead of
/// inheriting an implicit global default.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Durability {
    /// Write-ahead logging with `synchronous = NORMAL`.
    WalNormal,
}

/// Opens an existing shared database read-only for inspection commands.
///
/// Returns `Ok(None)` when the database file does not exist, so an inspection
/// command never creates a store. Nothing is created, migrated, or imported,
/// and the journal-mode pragma is deliberately skipped because it needs write
/// access; only the bounded busy timeout is applied so a concurrent daemon
/// writer cannot make an export fail instantly.
pub fn open_shared_database_read_only(path: &Path) -> Result<Option<Connection>> {
    if !path.exists() {
        return Ok(None);
    }
    let connection = Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
        .map_err(|error| {
            MezSqliteError::invalid_state(format!("open database read-only failed: {error}"))
        })?;
    connection
        .busy_timeout(Duration::from_millis(SHARED_BUSY_TIMEOUT_MS))
        .map_err(database_error)?;
    Ok(Some(connection))
}

/// Reads the SQLite `user_version` pragma.
pub fn schema_version(connection: &Connection) -> Result<i64> {
    connection
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .map_err(database_error)
}

/// Writes the schema version inside an open transaction.
///
/// Callers set the version in the same transaction that creates their schema,
/// so a failed schema creation can never publish a version for tables that do
/// not exist.
pub fn set_schema_version(transaction: &Transaction<'_>, version: i64) -> Result<()> {
    transaction
        .execute_batch(&format!("PRAGMA user_version = {version}"))
        .map_err(database_error)
}

/// Creates the shared migration-marker table when it is absent.
pub fn ensure_migration_table(connection: &Connection) -> Result<()> {
    connection
        .execute_batch(&format!(
            "CREATE TABLE IF NOT EXISTS {MIGRATION_TABLE} (\n                marker TEXT PRIMARY KEY,\n                imported_rows INTEGER NOT NULL,\n                completed_at_unix_seconds INTEGER NOT NULL\n            );"
        ))
        .map_err(database_error)
}

/// Returns whether one legacy import already completed.
///
/// A database that has never imported anything has no marker table, which is
/// reported as "not imported" instead of an error so read-only opens never
/// create schema.
pub fn migration_completed(connection: &Connection, marker: &str) -> Result<bool> {
    let marker_table_exists: Option<String> = connection
        .query_row(
            "SELECT name FROM sqlite_master WHERE type = 'table' AND name = ?1",
            params![MIGRATION_TABLE],
            |row| row.get(0),
        )
        .optional()
        .map_err(database_error)?;
    if marker_table_exists.is_none() {
        return Ok(false);
    }
    let completed: Option<i64> = connection
        .query_row(
            &format!("SELECT 1 FROM {MIGRATION_TABLE} WHERE marker = ?1"),
            params![marker],
            |row| row.get(0),
        )
        .optional()
        .map_err(database_error)?;
    Ok(completed.is_some())
}

/// Runs one legacy flat-file import exactly once, inside one transaction.
///
/// Returns the imported row count, or `None` when the marker shows the import
/// already ran. The legacy file itself is never modified: retaining it until
/// the first successful post-migration write is the calling store's policy, so
/// a rollback to a previous build still finds its data. A failed import rolls
/// back, records no marker, and reports the original error, leaving the legacy
/// file untouched.
pub fn import_legacy_file_once<E>(
    connection: &mut Connection,
    marker: &str,
    import: impl FnOnce(&Transaction<'_>) -> std::result::Result<i64, E>,
) -> std::result::Result<Option<i64>, E>
where
    E: From<MezSqliteError>,
{
    if migration_completed(connection, marker)? {
        return Ok(None);
    }
    ensure_migration_table(connection)?;
    let transaction = connection
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(database_error)?;
    // Two writing openers can both pass the pre-check above. The immediate
    // transaction serializes them, so the loser must observe the winner's
    // marker and report "already imported" instead of failing on the marker
    // primary key or running the import twice.
    if migration_completed(&transaction, marker)? {
        transaction.commit().map_err(database_error)?;
        return Ok(None);
    }
    let imported_rows = import(&transaction)?;
    transaction
        .execute(
            &format!(
                "INSERT INTO {MIGRATION_TABLE} (marker, imported_rows, completed_at_unix_seconds)\n                 VALUES (?1, ?2, ?3)"
            ),
            params![marker, imported_rows, unix_now()],
        )
        .map_err(database_error)?;
    transaction.commit().map_err(database_error)?;
    Ok(Some(imported_rows))
}

/// Reads one legacy flat file through a validated, no-follow descriptor.
///
/// Returns `Ok(None)` when the file does not exist so a missing legacy document
/// stays an empty store instead of an error. The bytes are read from the same
/// descriptor the checks ran on: the path must not be a symbolic link when it
/// is opened, and the opened file must be a regular file owned by the current
/// user without group or other access. A `symlink_metadata` pre-check followed
/// by a separate read would leave a window in which the validated path is
/// replaced.
pub fn read_private_legacy_file(path: &Path, owner_uid: u32) -> Result<Option<Vec<u8>>> {
    let descriptor = match open(
        path,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    ) {
        Ok(descriptor) => descriptor,
        Err(rustix::io::Errno::NOENT) => return Ok(None),
        Err(rustix::io::Errno::LOOP) => {
            return Err(MezSqliteError::forbidden(format!(
                "legacy document {} must not be a symbolic link",
                path.display()
            )));
        }
        Err(error) => {
            return Err(MezSqliteError::invalid_state(format!(
                "read legacy document {} failed: {error}",
                path.display()
            )));
        }
    };
    let mut file = std::fs::File::from(descriptor);
    let metadata = file.metadata().map_err(|error| {
        MezSqliteError::invalid_state(format!(
            "read legacy document {} failed: {error}",
            path.display()
        ))
    })?;
    if !metadata.is_file()
        || metadata.uid() != owner_uid
        || metadata.permissions().mode() & 0o077 != 0
    {
        return Err(MezSqliteError::forbidden(format!(
            "legacy document {} must be a private regular file owned by the current user",
            path.display()
        )));
    }
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes).map_err(|error| {
        MezSqliteError::invalid_state(format!(
            "read legacy document {} failed: {error}",
            path.display()
        ))
    })?;
    Ok(Some(bytes))
}

/// Runs `PRAGMA integrity_check` and reports the first problem found.
pub fn integrity_check(connection: &Connection) -> Result<()> {
    let report: String = connection
        .query_row("PRAGMA integrity_check", [], |row| row.get(0))
        .map_err(database_error)?;
    if report == "ok" {
        return Ok(());
    }
    Err(MezSqliteError::invalid_state(format!(
        "database integrity check failed: {report}"
    )))
}

/// Creates the database parent directory with private permissions when absent.
pub fn ensure_private_parent(path: &Path) -> Result<()> {
    let Some(parent) = path.parent() else {
        return Ok(());
    };
    if parent.as_os_str().is_empty() {
        return Ok(());
    }
    fs::create_dir_all(parent).map_err(|error| {
        MezSqliteError::invalid_state(format!("create database directory: {error}"))
    })?;
    set_private_database_directory_mode(parent).map_err(|error| {
        MezSqliteError::invalid_state(format!("set database directory permissions: {error}"))
    })?;
    Ok(())
}

/// Sets the private mode of one existing database directory, preserving I/O provenance.
pub fn set_private_database_directory_mode(path: &Path) -> std::io::Result<()> {
    fs::set_permissions(path, fs::Permissions::from_mode(PRIVATE_DIRECTORY_MODE))
}

/// Sets the private mode of one existing database file without touching sidecars.
pub fn set_private_database_file_mode(path: &Path) -> std::io::Result<()> {
    fs::set_permissions(path, fs::Permissions::from_mode(PRIVATE_FILE_MODE))
}

/// Enforces private permissions on one database and its sidecar files.
pub fn enforce_private_permissions(path: &Path) -> Result<()> {
    set_private_file_permissions(path)?;
    for suffix in ["-wal", "-shm"] {
        let mut sidecar = path.as_os_str().to_owned();
        sidecar.push(suffix);
        let sidecar = PathBuf::from(sidecar);
        if sidecar.exists() {
            set_private_file_permissions(&sidecar)?;
        }
    }
    Ok(())
}

/// Renders rows in the historical tab-separated shape used by export commands.
///
/// Tabs, carriage returns, and newlines inside fields are escaped so one row
/// stays one line and an operator can diff the output against the legacy file.
pub fn export_tsv(headers: &[&str], rows: &[Vec<String>]) -> String {
    let mut output = String::new();
    output.push_str(&headers.join("\t"));
    output.push('\n');
    for row in rows {
        let encoded = row
            .iter()
            .map(|field| {
                field
                    .replace('\\', "\\\\")
                    .replace('\t', "\\t")
                    .replace('\r', "\\r")
                    .replace('\n', "\\n")
            })
            .collect::<Vec<_>>();
        output.push_str(&encoded.join("\t"));
        output.push('\n');
    }
    output
}

/// Verifies the observed schema version against the version the store owns.
fn prepare_schema(
    connection: &Connection,
    path: &Path,
    expected_version: i64,
) -> Result<SharedSchemaState> {
    let found = schema_version(connection)?;
    match found.cmp(&expected_version) {
        Ordering::Equal if found == 0 => Ok(SharedSchemaState::Fresh),
        Ordering::Equal => Ok(SharedSchemaState::Current),
        Ordering::Greater => Err(MezSqliteError::invalid_state(format!(
            "database {} has schema version {found}, which is newer than the supported version {expected_version}; upgrade the binary or restore a backup",
            path.display()
        ))),
        Ordering::Less if found == 0 => Ok(SharedSchemaState::Fresh),
        Ordering::Less => Err(MezSqliteError::invalid_state(format!(
            "database {} has schema version {found} but version {expected_version} is required; run the store migration before opening it",
            path.display()
        ))),
    }
}

/// Sets private permissions on one existing file.
fn set_private_file_permissions(path: &Path) -> Result<()> {
    set_private_database_file_mode(path).map_err(|error| {
        MezSqliteError::invalid_state(format!("set database permissions: {error}"))
    })?;
    Ok(())
}

/// Reports the current wall-clock time in whole unix seconds.
fn unix_now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs() as i64)
        .unwrap_or_default()
}

/// Maps a rusqlite failure onto the leaf error type.
fn database_error(error: rusqlite::Error) -> MezSqliteError {
    if let rusqlite::Error::SqliteFailure(code, _) = &error
        && matches!(
            code.code,
            rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked
        )
    {
        return MezSqliteError::conflict(format!("database is busy; retry the request ({error})"));
    }
    MezSqliteError::invalid_state(format!("database error: {error}"))
}

#[cfg(test)]
mod tests;
