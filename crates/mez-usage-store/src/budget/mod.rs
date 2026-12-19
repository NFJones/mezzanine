//! Durable budget state in the existing usage ledger. Product code owns
//! publication across stores, live admission, and adoption of receipts.

pub mod admission;
pub mod membership;
pub mod operations;
pub mod policy_projection;
pub mod receipts;
pub mod reporting;
pub mod retirement;
mod schema;

#[cfg(feature = "test-support")]
pub mod test_support;

#[cfg(test)]
mod repository_tests;

use std::path::{Path, PathBuf};

use mez_agent::token_budget::{BudgetOverride, BudgetRootId, UsageCoverage, UsageTotals};
use rusqlite::{Connection, Transaction};
use serde::{Deserialize, Serialize};

use crate::UsageStoreError;
use crate::UsageStoreError as MezError;
use membership::BudgetMembershipState;

type Result<T> = std::result::Result<T, UsageStoreError>;

/// Existing-only budget access to the selected usage ledger path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BudgetStore {
    path: PathBuf,
}

impl BudgetStore {
    /// Selects a path without opening or creating a ledger.
    pub fn new(path: impl AsRef<Path>) -> Self {
        Self {
            path: path.as_ref().to_path_buf(),
        }
    }

    /// Reads the immutable namespace; it is not a control capability.
    pub fn budget_namespace(&self) -> Result<String> {
        namespace(&self.open_budget()?)
    }

    /// Observes one existing account without inventing missing totals.
    pub fn budget_account(&self, root: &BudgetRootId) -> Result<BudgetAccount> {
        account(&self.open_budget()?, root)
    }

    fn open_budget(&self) -> Result<Connection> {
        crate::open_budget(&self.path)
    }

    fn open_budget_query(&self) -> Result<Connection> {
        crate::open_budget_query(&self.path)
    }
}

/// Initializes budget records within the existing schema migration transaction.
pub(crate) fn initialize_schema(transaction: &Transaction<'_>) -> Result<()> {
    schema::initialize_schema(transaction)
}

/// Adds only the version 16 projection records.
pub(crate) fn initialize_policy_projection_schema(transaction: &Transaction<'_>) -> Result<()> {
    policy_projection::initialize_schema(transaction)
}

/// Adds version 18 grant records without granting old attempts.
pub(crate) fn initialize_admission_schema(transaction: &Transaction<'_>) -> Result<()> {
    admission::initialize_schema(transaction)
}

/// Adds version 19 retirement markers without inferring past retirement.
pub(crate) fn initialize_retirement_schema(transaction: &Transaction<'_>) -> Result<()> {
    retirement::initialize_schema(transaction)
}

/// Durable lifetime view; the start boundary does not imply pre-feature coverage.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BudgetAccount {
    pub root: BudgetRootId,
    pub known: UsageTotals,
    /// Per-dimension completeness of lifetime usage. Missing fields in older
    /// stored accounts default to incomplete, never to fabricated zero coverage.
    #[serde(default)]
    pub coverage: UsageCoverage,
    pub input_override: BudgetOverride,
    pub output_override: BudgetOverride,
    pub accounting_revision: u64,
    pub policy_revision: u64,
    pub started_at: u64,
    /// True when expense before this explicit start boundary is not attributable.
    pub legacy_coverage_gap: bool,
}

fn namespace(connection: &Connection) -> Result<String> {
    let value: String = connection.query_row(
        "SELECT namespace FROM budget_namespace WHERE singleton=1",
        [],
        |r| r.get(0),
    )?;
    validate_id(&value)?;
    Ok(value)
}

fn account(connection: &Connection, root: &BudgetRootId) -> Result<BudgetAccount> {
    let body: String = connection
        .query_row(
            "SELECT body FROM budget_roots WHERE id=?1",
            [root.as_str()],
            |r| r.get(0),
        )
        .map_err(|error| UsageStoreError::DatabaseOpen {
            context: "read original budget account",
            error,
        })?;
    let account: BudgetAccount = decode(&body)?;
    if &account.root != root {
        return Err(UsageStoreError::conflict(
            "budget account identity mismatch",
        ));
    }
    Ok(account)
}

fn validate_id(value: &str) -> Result<()> {
    mez_agent::token_budget::BudgetReceiptId::new(value)
        .map(|_| ())
        .map_err(|_| UsageStoreError::invalid_args("invalid budget accounting identity"))
}

fn encode<T: Serialize>(value: &T) -> Result<String> {
    let body = serde_json::to_string(value)
        .map_err(|_| UsageStoreError::invalid_args("invalid budget accounting record"))?;
    if body.len() > 4096 {
        return Err(UsageStoreError::invalid_args(
            "budget accounting record exceeds bound",
        ));
    }
    Ok(body)
}

fn decode<T: for<'de> Deserialize<'de>>(body: &str) -> Result<T> {
    if body.len() > 4096 {
        return Err(UsageStoreError::invalid_state(
            "stored budget accounting record exceeds bound",
        ));
    }
    serde_json::from_str(body)
        .map_err(|_| UsageStoreError::invalid_state("invalid stored budget accounting record"))
}
