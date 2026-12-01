//! Product path selection and error adaptation for the private usage ledger.

use std::path::Path;
#[cfg(test)]
use std::path::PathBuf;

use super::{
    AccountingProjectId, CopilotTerminalCommit, ExternalRequestOrigin, ExternalSourceActivation,
    ExternalSourceActivationReceipt, ExternalSourceKey, ExternalSourceObserverChange,
    ExternalSourceObserverFence, ExternalSourceRenewal, ExternalSourceUsageSnapshot,
    ExternalUsageAttempt, ExternalUsageCommit, ExternalUsageGroupSnapshot, ExternalUsageReport,
    Result, TokenHistoryScope, TokenHistorySnapshot, TokenUsageEvent,
};
use crate::integrations::harness_policy::require_active_external_harness;
use mez_usage_store::ExternalRequestReport;

#[cfg(test)]
pub(super) use mez_usage_store::test_support::SCHEMA_VERSION;

/// Product handle to the selected usage ledger.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TokenUsageStore(mez_usage_store::TokenUsageStore);

impl TokenUsageStore {
    pub(crate) fn under_config_root(config_root: impl AsRef<Path>) -> Self {
        Self(mez_usage_store::TokenUsageStore::new(
            super::default_token_usage_database_path(config_root),
        ))
    }

    #[cfg(test)]
    pub(crate) fn new(path: impl Into<PathBuf>) -> Self {
        Self(mez_usage_store::TokenUsageStore::new(path))
    }

    pub(crate) fn path(&self) -> &Path {
        self.0.path()
    }

    pub(super) fn prepare_project_mappings<'a>(
        &self,
        roots: impl IntoIterator<Item = &'a Path>,
    ) -> Result<Vec<mez_usage_store::ProjectMapping>> {
        self.0.prepare_project_mappings(roots).map_err(Into::into)
    }

    pub(crate) fn initialize(&self, now: u64) -> Result<()> {
        self.0.initialize(now).map_err(Into::into)
    }

    pub(crate) fn append(&self, event: &TokenUsageEvent) -> Result<bool> {
        self.0.append(event).map_err(Into::into)
    }

    pub(crate) fn history_snapshot(
        &self,
        now: u64,
        days: &[u16],
        scope: &TokenHistoryScope,
    ) -> Result<TokenHistorySnapshot> {
        self.0
            .history_snapshot(now, days, scope)
            .map_err(Into::into)
    }

    #[cfg(test)]
    pub(crate) fn aggregate_windows(
        &self,
        now: u64,
        days: &[u16],
    ) -> Result<
        std::collections::BTreeMap<
            u16,
            std::collections::BTreeMap<mez_agent::ModelTokenUsageKey, mez_agent::ModelTokenUsage>,
        >,
    > {
        self.0.aggregate_windows(now, days).map_err(Into::into)
    }

    #[cfg(test)]
    pub(super) fn open(&self) -> Result<rusqlite::Connection> {
        mez_usage_store::test_support::open_usage_fixture(&self.0).map_err(Into::into)
    }

    pub(crate) fn begin_external_request(
        &self,
        owner: &str,
        harness: &str,
        request_id: &str,
        project: Option<&AccountingProjectId>,
        admitted_at: u64,
    ) -> Result<ExternalRequestOrigin> {
        require_active_external_harness(harness)?;
        Ok(self
            .0
            .begin_external_request(owner, harness, request_id, project, admitted_at)?)
    }

    pub(crate) fn freeze_external_request_report(
        &self,
        report: &ExternalUsageReport,
        request_id: &str,
    ) -> Result<ExternalRequestReport> {
        require_active_external_harness(&report.harness)?;
        Ok(self.0.freeze_external_request_report(report, request_id)?)
    }

    pub(crate) fn freeze_external_request_report_attempt(
        &self,
        report: &ExternalUsageReport,
        request_id: &str,
    ) -> ExternalUsageAttempt<ExternalRequestReport> {
        if let Err(error) = require_active_external_harness(&report.harness) {
            return ExternalUsageAttempt::Completed(Err(error));
        }
        self.0
            .freeze_external_request_report_attempt(report, request_id)
            .map_completed_error(Into::into)
    }

    pub(crate) fn ingest_external(
        &self,
        report: &ExternalUsageReport,
        now: u64,
    ) -> Result<ExternalUsageCommit> {
        require_active_external_harness(&report.harness)?;
        Ok(self.0.ingest_external(report, now)?)
    }

    pub(crate) fn ingest_external_request(
        &self,
        request: &ExternalRequestReport,
        now: u64,
    ) -> Result<ExternalUsageCommit> {
        require_active_external_harness(&request.report().harness)?;
        Ok(self.0.ingest_external_request(request, now)?)
    }

    pub(crate) fn ingest_external_request_attempt(
        &self,
        request: &ExternalRequestReport,
        now: u64,
    ) -> ExternalUsageAttempt {
        if let Err(error) = require_active_external_harness(&request.report().harness) {
            return ExternalUsageAttempt::Completed(Err(error));
        }
        self.0
            .ingest_external_request_attempt(request, now)
            .map_completed_error(Into::into)
    }
}

// Keep the product error conversion at the storage boundary. These calls do
// not qualify a producer or adopt the returned durable checkpoint.
macro_rules! source_checkpoint_forward {
    ($($(#[$attr:meta])* $name:ident($($arg:ident: $ty:ty),*) -> $ret:ty;)*) => {
        impl TokenUsageStore {
            $($(#[$attr])* pub(crate) fn $name(&self, $($arg: $ty),*) -> Result<$ret> {
                self.0.$name($($arg),*).map_err(Into::into)
            })*
        }
    };
}

source_checkpoint_forward! {
    // These writers validate the exact OpenCode/Copilot scope before writing;
    // the retired Gemini scope cannot enter any of them.
    #[cfg(test)]
    ingest_external_opencode_handoff(report: &ExternalUsageReport, legacy: &ExternalUsageReport, now: u64) -> ExternalUsageCommit;
    ingest_admitted_legacy_opencode_with_group(report: &ExternalUsageReport, legacy: &ExternalUsageReport, now: u64) -> (ExternalUsageCommit, ExternalUsageGroupSnapshot);
    ingest_copilot_terminal(report: &ExternalUsageReport, uid: u32, call: &str, now: u64) -> CopilotTerminalCommit;
    #[cfg(test)]
    opencode_observation_group_snapshot(report: &ExternalUsageReport) -> Option<ExternalUsageGroupSnapshot>;
    external_source_usage_snapshot(key: &ExternalSourceKey) -> ExternalSourceUsageSnapshot;
    reset_external_usage_view(checkpoints: &[ExternalUsageCommit]) -> ();
    find_external_source_owner(key: &ExternalSourceKey) -> Option<String>;
    external_source_owner(key: &ExternalSourceKey) -> String;
    resolve_external_source_owner(key: &ExternalSourceKey) -> mez_usage_store::ExternalSourceOwner;
    external_source_activation(key: &ExternalSourceKey) -> Option<ExternalSourceActivationReceipt>;
    prepare_external_source_activation(key: &ExternalSourceKey, activation: &ExternalSourceActivation) -> ExternalSourceActivationReceipt;
    accept_external_source_activation_with_observer(key: &ExternalSourceKey, activation: &ExternalSourceActivation, revision: u64, now: u64, observer: Option<&ExternalSourceObserverFence>) -> ExternalSourceActivationReceipt;
    retire_external_source_activation_with_observer(key: &ExternalSourceKey, activation: &ExternalSourceActivation, revision: u64, observer: Option<&ExternalSourceObserverFence>) -> ExternalSourceActivationReceipt;
    renew_external_source_activation(key: &ExternalSourceKey, activation: &ExternalSourceActivation, revision: u64, renewal: &ExternalSourceRenewal, now: u64) -> ExternalSourceActivationReceipt;
    advance_external_source_observer(key: &ExternalSourceKey, activation: &ExternalSourceActivation, revision: u64, change: &ExternalSourceObserverChange, now: u64) -> ExternalSourceActivationReceipt;
    advance_external_source_observer_history(key: &ExternalSourceKey, activation: &ExternalSourceActivation, revision: u64, change: &ExternalSourceObserverChange, now: u64, nonce: Option<[u8; 32]>) -> ExternalSourceActivationReceipt;
    external_source_history_complete(key: &ExternalSourceKey) -> bool;
    mark_external_source_history_gap(key: &ExternalSourceKey, activation: &ExternalSourceActivation, observer: &ExternalSourceObserverFence, nonce: [u8; 32]) -> ();
}
