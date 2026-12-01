//! Durable usage accounting. This crate owns persistence, not the selection
//! of trusted roots or the admission of providers and external sources.

pub mod budget;
mod budget_open;
mod error;
mod events;
mod external;
mod external_attempt;
mod external_requests;
mod external_sources;
mod history;
mod projects;
mod source_activation;
mod source_projection;
mod store;
mod view_reset;

#[cfg(test)]
mod copilot_terminal_tests;
#[cfg(test)]
mod event_tests;
#[cfg(test)]
mod external_tests;
#[cfg(test)]
mod history_tests;
#[cfg(test)]
mod observation_tests;
#[cfg(test)]
mod request_tests;
#[cfg(test)]
mod source_activation_tests;

pub use external::copilot_calls::{CopilotTerminalCommit, copilot_terminal_call_id};
pub use external::{
    ExternalCounters, ExternalUsageCommit, ExternalUsageGroupSnapshot, ExternalUsageReport,
    external_observation_epoch, external_usage_stream_id,
};
use external_attempt::ExternalUsageAdmissionWitness;
pub use external_attempt::{
    ExternalPrecommitFailure, ExternalPrecommitPhase, ExternalPrecommitRefusal,
    ExternalUsageAttempt,
};
pub use external_requests::{ExternalRequestOrigin, ExternalRequestReport};
pub use source_projection::{ExternalSourceUsageSnapshot, SourceUsagePartition};

pub use external_sources::{
    ExternalSourceKey, ExternalSourceOwner, NativeSourceKind, NativeSourceWitness,
};
pub use source_activation::{
    ExternalSourceActivation, ExternalSourceActivationReceipt, ExternalSourceActivationState,
    ExternalSourceObserverChange, ExternalSourceObserverFence, ExternalSourceRenewal,
};
pub use store::TokenUsageStore;

use UsageStoreError as MezError;
type Result<T> = std::result::Result<T, UsageStoreError>;

/// Rewinds only a generated fixture with no durable budget operations.
#[cfg(any(test, feature = "test-support"))]
fn remove_empty_budget_schema_for_legacy_fixture(connection: &rusqlite::Connection) {
    for table in [
        "budget_admissions",
        "budget_policy_publications",
        "budget_bindings",
        "budget_operations",
        "budget_receipts",
        "budget_attempts",
        "budget_memberships",
        "budget_roots",
    ] {
        let count: i64 = connection
            .query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |r| r.get(0))
            .unwrap();
        assert_eq!(count, 0, "legacy fixture contains live budget records");
    }
    let body: String = connection
        .query_row(
            "SELECT body FROM budget_policy_projection WHERE singleton=1",
            [],
            |r| r.get(0),
        )
        .unwrap();
    let projection: budget::policy_projection::BudgetPolicyProjection =
        serde_json::from_str(&body).unwrap();
    assert_eq!(projection.revision, 0);
    assert!(projection.committed.is_none() && projection.pending.is_none());
    connection.execute_batch(
        "DROP TABLE budget_admissions; DROP TABLE budget_policy_projection; DROP TABLE budget_policy_publications; DROP TABLE budget_bindings; DROP TABLE budget_operations; DROP TABLE budget_receipts; DROP TABLE budget_attempts; DROP TABLE budget_memberships; DROP TABLE budget_roots; DROP TABLE budget_namespace;",
    ).unwrap();
}

use budget_open::{SCHEMA_VERSION, open_budget, open_budget_query};
pub use error::UsageStoreError;
pub use events::{TOKEN_USAGE_RETENTION_DAYS, TokenUsageEvent};
use events::{append_native_event_in_transaction, prune_expired_usage};
use history::TokenHistoryQuery;
pub use history::{
    TokenHistoryKey, TokenHistoryScope, TokenHistorySnapshot, TokenHistoryUsage, checked_usage_sum,
};

/// Direct inspection of generated ledgers for cross-crate fixtures only.
#[cfg(feature = "test-support")]
#[doc(hidden)]
pub mod test_support;

pub use projects::{
    AccountingOrigin, AccountingProjectId, ProjectMapping, accounting_project_for_root,
};

/// Checks an unsigned ledger value before it is bound as a SQLite integer.
fn sqlite_i64(value: u64, field: &str) -> Result<i64> {
    i64::try_from(value).map_err(|_| {
        UsageStoreError::InvalidArgs(format!("token usage {field} exceeded SQLite range"))
    })
}

/// Reads a required nonnegative SQLite integer from a ledger row.
fn row_u64(row: &rusqlite::Row<'_>, index: usize) -> rusqlite::Result<u64> {
    let value: i64 = row.get(index)?;
    u64::try_from(value).map_err(|_| conversion_error(index, "negative token usage value"))
}

/// Reads an optional ledger counter without treating absence as zero.
fn row_optional_u64(row: &rusqlite::Row<'_>, index: usize) -> rusqlite::Result<Option<u64>> {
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
