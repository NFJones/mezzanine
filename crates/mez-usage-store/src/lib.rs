//! Durable usage accounting. This crate owns persistence, not the selection
//! of trusted roots or the admission of providers and external sources.

pub mod budget;
mod budget_open;
mod error;
mod events;
mod history;
mod projects;
mod store;

pub use store::TokenUsageStore;

pub use budget_open::{SCHEMA_VERSION, open_budget, open_budget_query};
pub use error::UsageStoreError;
pub use events::{
    TOKEN_USAGE_RETENTION_DAYS, TokenUsageEvent, append_native_event_in_transaction,
    prune_expired_usage,
};
pub use history::{
    TokenHistoryKey, TokenHistoryQuery, TokenHistoryScope, TokenHistorySnapshot, TokenHistoryUsage,
    checked_usage_sum,
};

pub use projects::{
    AccountingOrigin, AccountingProjectId, ProjectMapping, accounting_project_for_root,
    prepare_project_mappings,
};

/// Checks an unsigned ledger value before it is bound as a SQLite integer.
pub fn sqlite_i64(value: u64, field: &str) -> Result<i64, UsageStoreError> {
    i64::try_from(value).map_err(|_| {
        UsageStoreError::InvalidArgs(format!("token usage {field} exceeded SQLite range"))
    })
}

/// Reads a required nonnegative SQLite integer from a ledger row.
pub fn row_u64(row: &rusqlite::Row<'_>, index: usize) -> rusqlite::Result<u64> {
    let value: i64 = row.get(index)?;
    u64::try_from(value).map_err(|_| conversion_error(index, "negative token usage value"))
}

/// Reads an optional ledger counter without treating absence as zero.
pub fn row_optional_u64(row: &rusqlite::Row<'_>, index: usize) -> rusqlite::Result<Option<u64>> {
    row.get::<_, Option<i64>>(index)?
        .map(|value| {
            u64::try_from(value)
                .map_err(|_| conversion_error(index, "negative optional token usage value"))
        })
        .transpose()
}

fn conversion_error(index: usize, message: &str) -> rusqlite::Error {
    rusqlite::Error::FromSqlConversionFailure(
        index,
        rusqlite::types::Type::Integer,
        Box::new(UsageStoreError::InvalidArgs(message.into())),
    )
}

/// Generates a random UUID-shaped id for one immutable accounting event.
pub fn new_token_usage_event_id() -> String {
    let mut bytes = [0u8; 16];
    let mut rng = rand::rng();
    use rand::Rng;
    rng.fill_bytes(&mut bytes);
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    format!(
        "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        bytes[0],
        bytes[1],
        bytes[2],
        bytes[3],
        bytes[4],
        bytes[5],
        bytes[6],
        bytes[7],
        bytes[8],
        bytes[9],
        bytes[10],
        bytes[11],
        bytes[12],
        bytes[13],
        bytes[14],
        bytes[15],
    )
}
