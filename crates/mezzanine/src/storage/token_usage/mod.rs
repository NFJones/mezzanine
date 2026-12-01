//! Durable rolling provider token-accounting storage.
//!
//! This module owns the private SQLite event log used to reconstruct exact
//! rolling usage windows across daemon and conversation lifetimes. It stores
//! immutable harness/provider/model deltas and opaque external stream checkpoints.
//! A separate private project mapping stores canonical root bytes once. Usage
//! events exclude pane paths, prompts and transcript identity; replay tombstones
//! retain sequence high-water marks after raw event/receipt retention expires.

use std::path::{Path, PathBuf};

use crate::error::{MezError, Result};

#[allow(
    dead_code,
    reason = "worker-only budget repository is consumed by the next membership activation phase of d0df2701"
)]
pub(crate) mod budget;
mod external;
mod external_attempt;
mod external_requests;
mod external_sources;
mod projects;
mod source_activation;
mod source_projection;
mod store;
mod view_reset;

pub(crate) use external_attempt::{
    ExternalPrecommitPhase, ExternalUsageAdmissionWitness, ExternalUsageAttempt,
};

pub(crate) use mez_usage_store::{
    TokenHistoryKey, TokenHistoryScope, TokenHistorySnapshot, TokenHistoryUsage,
    checked_usage_sum as checked_history_usage_sum,
};

pub(crate) use projects::{
    AccountingOrigin, AccountingProjectId, AccountingProjectRecord, accounting_origin_for_root,
};

pub(crate) use external::copilot_calls::{CopilotTerminalCommit, copilot_terminal_call_id};
pub(crate) use external::external_observation_epoch;
pub(crate) use external::external_usage_stream_id;
pub(crate) use external::{
    ExternalCounters, ExternalUsageCommit, ExternalUsageGroupSnapshot, ExternalUsageReport,
};
pub(crate) use external_requests::ExternalRequestOrigin;
pub(crate) use external_sources::{ExternalSourceKey, NativeSourceKind, NativeSourceWitness};
pub(crate) use mez_usage_store::TokenUsageEvent;
pub(crate) use source_activation::{
    ExternalSourceActivation, ExternalSourceActivationReceipt, ExternalSourceActivationState,
    ExternalSourceObserverChange, ExternalSourceObserverFence, ExternalSourceRenewal,
};
pub(crate) use source_projection::ExternalSourceUsageSnapshot;
pub(crate) use store::TokenUsageStore;

/// Exact rolling windows displayed by `/status --extended`.
pub(crate) const TOKEN_USAGE_WINDOWS_DAYS: [u16; 5] = [1, 7, 30, 60, 90];

#[cfg(test)]
pub(crate) use mez_usage_store::TOKEN_USAGE_RETENTION_DAYS;

/// Returns the token-accounting database beneath a Mezzanine config root.
pub(crate) fn default_token_usage_database_path(config_root: impl AsRef<Path>) -> PathBuf {
    config_root.as_ref().join("token-usage.sqlite")
}

/// Generates a random UUID-shaped id for one immutable accounting event.
pub(crate) use mez_usage_store::new_token_usage_event_id;

fn sqlite_i64(value: u64, field: &str) -> Result<i64> {
    Ok(mez_usage_store::sqlite_i64(value, field)?)
}

#[cfg(test)]
mod copilot_terminal_tests;
#[cfg(test)]
mod external_tests;
#[cfg(test)]
mod history_tests;
#[cfg(test)]
mod legacy_launch_tests;
#[cfg(test)]
mod observation_tests;
#[cfg(test)]
mod project_tests;
#[cfg(test)]
mod request_tests;
#[cfg(test)]
mod source_activation_tests;
#[cfg(test)]
mod tests;

/// Historical fixtures rewind a fresh generated database. Remove only the new
/// EMPTY budget tables first; never turn production migration into IF NOT EXISTS
/// or let a test discard actual membership/expense to obtain an old schema.
#[cfg(test)]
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
    connection
        .execute_batch(
            "DROP TABLE budget_admissions; DROP TABLE budget_policy_projection; DROP TABLE budget_policy_publications;",
        )
        .unwrap();
    connection.execute_batch("DROP TABLE budget_bindings; DROP TABLE budget_operations; DROP TABLE budget_receipts; DROP TABLE budget_attempts; DROP TABLE budget_memberships; DROP TABLE budget_roots; DROP TABLE budget_namespace;").unwrap();
}
