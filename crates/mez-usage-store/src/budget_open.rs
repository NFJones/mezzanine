//! Open an existing budget ledger without creating or migrating it. Receipt
//! reconciliation uses the read-only mode even if the ordinary writer is live.

use std::path::Path;
use std::time::Duration;

use rusqlite::{Connection, OpenFlags};

use crate::UsageStoreError;

/// Current usage ledger schema. Version 20 retains version-19 grants and adds
/// the event-id index used for cross-owner OpenCode replay fencing.
pub const SCHEMA_VERSION: i64 = 20;

/// Opens the existing current schema ledger for budget transactions.
pub fn open_budget(path: &Path) -> Result<Connection, UsageStoreError> {
    open_budget_mode(path, OpenFlags::SQLITE_OPEN_READ_WRITE)
}

/// Opens the existing current schema ledger read-only for ACK reconciliation.
pub fn open_budget_query(path: &Path) -> Result<Connection, UsageStoreError> {
    open_budget_mode(path, OpenFlags::SQLITE_OPEN_READ_ONLY)
}

fn open_budget_mode(path: &Path, mode: OpenFlags) -> Result<Connection, UsageStoreError> {
    let connection = Connection::open_with_flags(path, mode | OpenFlags::SQLITE_OPEN_NO_MUTEX)
        .map_err(|error| UsageStoreError::DatabaseOpen {
            context: "open existing budget accounting store",
            error,
        })?;
    connection.busy_timeout(Duration::from_millis(250))?;
    let version: i64 = connection.query_row("PRAGMA user_version", [], |r| r.get(0))?;
    if version != SCHEMA_VERSION {
        return Err(UsageStoreError::InvalidState(
            "budget accounting schema unavailable".into(),
        ));
    }
    connection.execute_batch("PRAGMA foreign_keys=ON;")?;
    Ok(connection)
}
