//! SQL access for generated cross-crate fixtures, not a production ledger API.

use std::path::Path;

use rusqlite::Connection;

use crate::{Result, TokenUsageStore};

/// Schema version expected by generated fixture assertions.
pub const SCHEMA_VERSION: i64 = crate::SCHEMA_VERSION;

/// Opens a generated usage ledger through its normal schema admission path.
pub fn open_usage_fixture(store: &TokenUsageStore) -> Result<Connection> {
    store.open()
}

/// Opens a generated budget ledger without creating or migrating it.
pub fn open_budget_fixture(path: &Path) -> Result<Connection> {
    crate::open_budget(path)
}

/// Rewinds an isolated fixture only after checking for live budget records.
pub fn remove_empty_budget_schema_for_legacy_fixture(connection: &Connection) {
    crate::remove_empty_budget_schema_for_legacy_fixture(connection);
}
