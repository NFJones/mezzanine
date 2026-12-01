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
mod projects;
mod store;

pub(crate) type ExternalUsageAttempt<T = ExternalUsageCommit> =
    mez_usage_store::ExternalUsageAttempt<MezError, T>;
#[cfg(test)]
pub(crate) use mez_usage_store::ExternalPrecommitPhase;

pub(crate) use mez_usage_store::{
    TokenHistoryKey, TokenHistoryScope, TokenHistorySnapshot, TokenHistoryUsage,
    checked_usage_sum as checked_history_usage_sum,
};

pub(crate) use projects::{
    AccountingOrigin, AccountingProjectId, AccountingProjectRecord, accounting_origin_for_root,
};

pub(crate) use mez_usage_store::{
    CopilotTerminalCommit, ExternalCounters, ExternalRequestOrigin, ExternalSourceUsageSnapshot,
    ExternalUsageCommit, ExternalUsageGroupSnapshot, ExternalUsageReport,
};

pub(crate) fn copilot_terminal_call_id(uid: u32, call: &str) -> Result<String> {
    Ok(mez_usage_store::copilot_terminal_call_id(uid, call)?)
}

pub(crate) fn external_usage_stream_id(owner: &str, epoch: &str) -> Result<String> {
    Ok(mez_usage_store::external_usage_stream_id(owner, epoch)?)
}

pub(crate) fn external_observation_epoch(report: &ExternalUsageReport) -> Result<String> {
    Ok(mez_usage_store::external_observation_epoch(report)?)
}

pub(crate) use mez_usage_store::{
    ExternalSourceKey, NativeSourceKind, NativeSourceWitness, TokenUsageEvent,
};

/// Qualifies a new accounting key only after product forward-admission policy.
pub(crate) fn native_accounting_source_key(
    harness: &str,
    witness: NativeSourceWitness<'_>,
) -> Result<ExternalSourceKey> {
    crate::integrations::harness_policy::require_active_external_harness(harness)?;
    Ok(ExternalSourceKey::from_native(harness, witness)?)
}

pub(crate) use mez_usage_store::{
    ExternalSourceActivation, ExternalSourceActivationReceipt, ExternalSourceActivationState,
    ExternalSourceObserverChange, ExternalSourceObserverFence, ExternalSourceRenewal,
};
pub(crate) use store::TokenUsageStore;

/// Exact rolling windows displayed by `/status --extended`.
pub(crate) const TOKEN_USAGE_WINDOWS_DAYS: [u16; 5] = [1, 7, 30, 60, 90];

/// Returns the token-accounting database beneath a Mezzanine config root.
pub(crate) fn default_token_usage_database_path(config_root: impl AsRef<Path>) -> PathBuf {
    config_root.as_ref().join("token-usage.sqlite")
}

/// Generates a random UUID-shaped id for one immutable accounting event.
pub(crate) use mez_usage_store::new_token_usage_event_id;

#[cfg(test)]
mod legacy_launch_tests;
#[cfg(test)]
mod project_tests;
#[cfg(test)]
mod retirement_tests;

#[cfg(test)]
use mez_usage_store::test_support::remove_empty_budget_schema_for_legacy_fixture;
