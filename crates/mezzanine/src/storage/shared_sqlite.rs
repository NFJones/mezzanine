//! Product adapter over the `mez-sqlite` mechanics leaf.
//!
//! Private open modes, the busy timeout, schema-version inspection, the
//! one-shot legacy import transaction, private file/directory permissions, the
//! integrity check and the historical TSV export shape now live in
//! `mez-sqlite`. This module keeps the product call surface and converts leaf
//! failures into `MezError` so existing error kinds and diagnostics are
//! unchanged. Schema, filenames, durability and custody policy stay with the
//! calling repositories in this crate.

use std::path::Path;

use rusqlite::{Connection, Transaction};

use crate::error::{MezError, Result};

pub(crate) use mez_sqlite::SharedSchemaState;

/// Durability policy this crate selects for its shared databases.
pub(crate) const SHARED_DURABILITY: mez_sqlite::Durability = mez_sqlite::Durability::WalNormal;

/// Opens one private shared database with the shared connection setup.
pub(crate) fn open_shared_database(
    path: &Path,
    expected_version: i64,
) -> Result<(Connection, SharedSchemaState)> {
    mez_sqlite::open_shared_database(path, expected_version, SHARED_DURABILITY)
        .map_err(MezError::from)
}

/// Applies the shared pragmas to one connection.
pub(crate) fn configure_connection(connection: &Connection) -> Result<()> {
    mez_sqlite::configure_connection(connection, SHARED_DURABILITY).map_err(MezError::from)
}

/// Opens an existing shared database read-only for inspection commands.
pub(crate) fn open_shared_database_read_only(path: &Path) -> Result<Option<Connection>> {
    mez_sqlite::open_shared_database_read_only(path).map_err(MezError::from)
}

/// Reads the SQLite `user_version` pragma.
pub(crate) fn schema_version(connection: &Connection) -> Result<i64> {
    mez_sqlite::schema_version(connection).map_err(MezError::from)
}

/// Writes the schema version inside an open transaction.
pub(crate) fn set_schema_version(transaction: &Transaction<'_>, version: i64) -> Result<()> {
    mez_sqlite::set_schema_version(transaction, version).map_err(MezError::from)
}

/// Creates the shared migration-marker table when it is absent.
pub(crate) fn ensure_migration_table(connection: &Connection) -> Result<()> {
    mez_sqlite::ensure_migration_table(connection).map_err(MezError::from)
}

/// Returns whether one legacy import already completed.
pub(crate) fn migration_completed(connection: &Connection, marker: &str) -> Result<bool> {
    mez_sqlite::migration_completed(connection, marker).map_err(MezError::from)
}

/// Runs one legacy flat-file import exactly once, inside one transaction.
pub(crate) fn import_legacy_file_once(
    connection: &mut Connection,
    marker: &str,
    import: impl FnOnce(&Transaction<'_>) -> Result<i64>,
) -> Result<Option<i64>> {
    mez_sqlite::import_legacy_file_once(connection, marker, import)
}

/// Reads one legacy flat file through a validated, no-follow descriptor.
pub(crate) fn read_private_legacy_file(path: &Path) -> Result<Option<Vec<u8>>> {
    mez_sqlite::read_private_legacy_file(path, crate::runtime::current_effective_uid())
        .map_err(MezError::from)
}

/// Runs `PRAGMA integrity_check` and reports the first problem found.
pub(crate) fn integrity_check(connection: &Connection) -> Result<()> {
    mez_sqlite::integrity_check(connection).map_err(MezError::from)
}

/// Creates the database parent directory with private permissions when absent.
pub(crate) fn ensure_private_parent(path: &Path) -> Result<()> {
    mez_sqlite::ensure_private_parent(path).map_err(MezError::from)
}

/// Enforces private permissions on one database and its sidecar files.
pub(crate) fn enforce_private_permissions(path: &Path) -> Result<()> {
    mez_sqlite::enforce_private_permissions(path).map_err(MezError::from)
}

/// Renders rows in the historical tab-separated shape used by export commands.
pub(crate) fn export_tsv(headers: &[&str], rows: &[Vec<String>]) -> String {
    mez_sqlite::export_tsv(headers, rows)
}
