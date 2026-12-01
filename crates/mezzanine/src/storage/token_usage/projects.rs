//! Private accounting project mapping, independent of execution authority.
//!
//! Root bytes are stored losslessly once, never copied into usage events. A
//! canonical path and directory object identity allocate an opaque ID together.
//! Path replacement creates a new mapping; relocation is never guessed. Old
//! mappings remain as historical tombstones. Trust inventory, not usage keys,
//! determines registered rows, including zero-use and revoked projects.

use std::collections::BTreeMap;
#[cfg(test)]
use std::os::unix::ffi::OsStringExt;
use std::path::{Path, PathBuf};

use super::{MezError, Result, TokenUsageStore};
use crate::security::project::{ProjectTrustRecord, TrustDecision};
use mez_usage_store::{ProjectMapping, accounting_project_for_root, prepare_project_mappings};

pub(crate) use mez_usage_store::{AccountingOrigin, AccountingProjectId};

const MAX_REGISTERED_PROJECTS: usize = 4096;

/// One registered inventory row; unavailable directories remain reportable.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct AccountingProjectRecord {
    /// ID exists only when a directory object could be qualified.
    pub(crate) id: Option<AccountingProjectId>,
    /// Canonical root or original missing-root bytes, for inert display only.
    pub(crate) root: PathBuf,
    /// Current trust state from the inventory snapshot, not authority by itself.
    pub(crate) trust: TrustDecision,
    /// Trust policy version associated with this inventory row.
    pub(crate) trust_policy_version: u32,
    /// Configuration version associated with this inventory row.
    pub(crate) configuration_schema_version: u32,
    /// Captured mapping used to reject path reuse during request capture.
    mapping: ProjectMapping,
}

/// Resolves an already trusted root against a qualified mapping snapshot.
/// Canonicalization or object mismatch fails unattributed, never to an ancestor.
pub(crate) fn accounting_origin_for_root(
    root: Option<&Path>,
    inventory: Option<&[AccountingProjectRecord]>,
) -> AccountingOrigin {
    let (Some(root), Some(inventory)) = (root, inventory) else {
        return AccountingOrigin::Unattributed;
    };
    accounting_project_for_root(root, inventory.iter().map(|row| &row.mapping))
        .map(AccountingOrigin::Project)
        .unwrap_or_default()
}

impl TokenUsageStore {
    /// Qualifies registered trust inventory under one mapping writer transaction.
    /// Runs on the preparation worker, never a render or status-read path. Missing
    /// roots remain labelled inventory rows but cannot acquire request attribution.
    pub(crate) fn prepare_accounting_projects(
        &self,
        records: &[ProjectTrustRecord],
    ) -> Result<Vec<AccountingProjectRecord>> {
        if records.len() > MAX_REGISTERED_PROJECTS {
            return Err(MezError::invalid_state(
                "accounting project inventory exceeds its bound",
            ));
        }
        let mut connection = self.open()?;
        let mappings = prepare_project_mappings(
            &mut connection,
            records.iter().map(|record| record.project_root.as_path()),
        )?;
        let mut rows = BTreeMap::new();
        for (record, mapping) in records.iter().zip(mappings) {
            rows.insert(
                mapping.root.clone(),
                AccountingProjectRecord {
                    id: mapping.id.clone(),
                    root: mapping.root.clone(),
                    mapping,
                    trust: record.state,
                    trust_policy_version: record.trust_policy_version,
                    configuration_schema_version: record.configuration_schema_version,
                },
            );
        }
        Ok(rows.into_values().collect())
    }

    /// Lists historical mappings without requiring their root directories to exist.
    /// Registration and trust labels are supplied separately by current inventory.
    #[cfg(test)]
    pub(crate) fn historical_accounting_projects(
        &self,
    ) -> Result<Vec<(AccountingProjectId, PathBuf)>> {
        let connection = self.open()?;
        let mut statement =
            connection.prepare("SELECT id,root FROM accounting_projects ORDER BY id")?;
        let rows = statement.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                PathBuf::from(std::ffi::OsString::from_vec(row.get::<_, Vec<u8>>(1)?)),
            ))
        })?;
        rows.map(|row| {
            let (id, root) = row?;
            Ok((AccountingProjectId::from_stored(id)?, root))
        })
        .collect()
    }
}
