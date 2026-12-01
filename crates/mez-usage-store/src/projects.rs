//! Private accounting project mappings are tied to canonical path bytes and
//! the directory object, not to a trust decision or a caller's project label.

use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};

use crate::{TokenUsageStore, UsageStoreError, new_token_usage_event_id};

/// Opaque accounting identity. Possession grants no filesystem or MMP authority.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct AccountingProjectId(String);

impl AccountingProjectId {
    /// Returns opaque storage identity without granting project authority.
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Validates a stored opaque identity; resolution and trust remain separate.
    pub fn from_stored(value: String) -> Result<Self, UsageStoreError> {
        if value.len() != 36
            || !value
                .bytes()
                .all(|byte| byte.is_ascii_hexdigit() || byte == b'-')
        {
            return Err(UsageStoreError::InvalidState(
                "stored accounting project identity is invalid".into(),
            ));
        }
        Ok(Self(value))
    }
}

/// Frozen attribution attached to one request independently of its execution owner.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum AccountingOrigin {
    /// No eligible trusted root or qualified mapping was available.
    #[default]
    Unattributed,
    /// Exact opaque project identity captured before provider dispatch.
    Project(AccountingProjectId),
}

impl AccountingOrigin {
    /// Returns the frozen project ID, or absence for unattributed expense.
    pub fn project_id(&self) -> Option<&AccountingProjectId> {
        match self {
            Self::Unattributed => None,
            Self::Project(id) => Some(id),
        }
    }
}

/// Accounting mapping for a root supplied by the product inventory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectMapping {
    /// Canonical root or original missing-root bytes, for inert display only.
    pub root: PathBuf,
    /// ID exists only when a directory object could be qualified.
    pub id: Option<AccountingProjectId>,
    object: Option<String>,
}

fn directory_object(path: &Path) -> Option<String> {
    let metadata = std::fs::metadata(path).ok()?;
    metadata
        .is_dir()
        .then(|| format!("{}:{}", metadata.dev(), metadata.ino()))
}

/// Resolves an already eligible root against a prepared accounting snapshot.
/// Canonicalization or object mismatch fails unattributed, never to an ancestor.
pub fn accounting_project_for_root<'a>(
    root: &Path,
    mappings: impl IntoIterator<Item = &'a ProjectMapping>,
) -> Option<AccountingProjectId> {
    let root = std::fs::canonicalize(root).ok()?;
    let object = directory_object(&root)?;
    mappings
        .into_iter()
        .find(|row| row.root == root && row.object.as_ref() == Some(&object))
        .and_then(|row| row.id.clone())
}

impl TokenUsageStore {
    /// Qualifies caller-selected roots in one ledger writer transaction.
    /// Returns one inert result per input, in input order, including missing roots.
    /// Neither mapping a root nor receiving an ID establishes trust.
    pub fn prepare_project_mappings<'a>(
        &self,
        roots: impl IntoIterator<Item = &'a Path>,
    ) -> Result<Vec<ProjectMapping>, UsageStoreError> {
        prepare_project_mappings(&mut self.open()?, roots)
    }
}

fn prepare_project_mappings<'a>(
    connection: &mut Connection,
    roots: impl IntoIterator<Item = &'a Path>,
) -> Result<Vec<ProjectMapping>, UsageStoreError> {
    let tx = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let mut rows = Vec::new();
    for root in roots {
        let root = std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
        let object = directory_object(&root);
        let id = if let Some(object) = object.as_ref() {
            let bytes = root.as_os_str().as_bytes();
            let existing: Option<String> = tx
                .query_row(
                    "SELECT id FROM accounting_projects WHERE root=?1 AND object=?2",
                    params![bytes, object],
                    |row| row.get(0),
                )
                .optional()?;
            let id = match existing {
                Some(id) => id,
                None => {
                    let id = new_token_usage_event_id();
                    tx.execute(
                        "INSERT INTO accounting_projects(id,root,object) VALUES(?1,?2,?3)",
                        params![id, bytes, object],
                    )?;
                    id
                }
            };
            Some(AccountingProjectId(id))
        } else {
            None
        };
        rows.push(ProjectMapping { id, root, object });
    }
    tx.commit()?;
    Ok(rows)
}
