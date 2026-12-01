//! Product path selection and error adaptation for the private usage ledger.

use std::path::Path;
#[cfg(test)]
use std::path::PathBuf;

use super::{
    ExternalPrecommitPhase, ExternalUsageAdmissionWitness, Result, TokenHistoryScope,
    TokenHistorySnapshot, TokenUsageEvent,
};

pub(super) use mez_usage_store::{SCHEMA_VERSION, row_optional_u64, row_u64};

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
    pub(crate) fn oldest_observed_at(&self, now: u64) -> Result<Option<u64>> {
        self.0.oldest_observed_at(now).map_err(Into::into)
    }

    pub(super) fn open(&self) -> Result<rusqlite::Connection> {
        self.0.open().map_err(Into::into)
    }

    pub(super) fn open_with_external_admission(
        &self,
        admission: &mut ExternalUsageAdmissionWitness,
    ) -> Result<rusqlite::Connection> {
        admission.clear();
        self.0.open().map_err(|error| {
            if let mez_usage_store::UsageStoreError::WalSetup(original) = &error {
                admission.refused(ExternalPrecommitPhase::WalSetup, original);
            }
            error.into()
        })
    }
}
