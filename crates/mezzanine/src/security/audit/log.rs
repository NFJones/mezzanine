//! Append-only audit log writing and optional hash-chain maintenance.
//!
//! The writer is responsible for private filesystem permissions and monotonically
//! increasing event identifiers. Callers provide already-classified records.

use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::Path;

use crate::error::{MezError, Result};
use serde_json::Value;
use sha2::{Digest, Sha256};

use super::json::{insert_hash_field, record_json};
use super::time::current_timestamp;
use super::types::{
    AuditConfig, AuditDeferredWrite, AuditLog, AuditRecord, AuditRetentionPolicy, AuditWrite,
};

impl AuditLog {
    /// Runs the new operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    pub fn new(config: AuditConfig) -> Self {
        Self {
            config,
            retention: AuditRetentionPolicy::disabled(),
            next_event_id: 1,
            previous_hash: None,
            defer_writes: false,
            deferred_writes: Vec::new(),
            #[cfg(test)]
            reject_next_applied_disapproval_for_tests: false,
        }
    }

    #[cfg(test)]
    pub(crate) fn reject_next_applied_disapproval_for_tests(&mut self) {
        self.reject_next_applied_disapproval_for_tests = true;
    }

    /// Returns immutable writer policy for original action obligations. This
    /// snapshot is policy data, not writer identity or persistence evidence.
    pub(crate) fn configuration(&self) -> &AuditConfig {
        &self.config
    }

    /// Refuses an audit destination that names or aliases a config file.
    /// File identity catches hard links; canonical parents also cover an
    /// absent destination reached through a directory alias.
    pub(crate) fn validate_config_destination(&self, config_path: &Path) -> Result<()> {
        use std::os::unix::fs::MetadataExt;

        if !self.config.enabled {
            return Ok(());
        }
        let path = &self.config.path;
        match fs::symlink_metadata(path) {
            Ok(metadata) if metadata.file_type().is_symlink() => {
                return Err(MezError::config("audit destination must not be a symlink"));
            }
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
        if path
            .components()
            .any(|component| component == std::path::Component::ParentDir)
        {
            return Err(MezError::config(
                "audit path must not contain parent traversal",
            ));
        }
        let same_file = fs::metadata(path)
            .ok()
            .zip(fs::metadata(config_path).ok())
            .is_some_and(|(left, right)| left.dev() == right.dev() && left.ino() == right.ino());
        let canonical = |path: &Path| {
            fs::canonicalize(path).ok().or_else(|| {
                Some(
                    fs::canonicalize(path.parent()?)
                        .ok()?
                        .join(path.file_name()?),
                )
            })
        };
        if path == config_path
            || same_file
            || canonical(path)
                .zip(canonical(config_path))
                .is_some_and(|(left, right)| left == right)
        {
            return Err(MezError::config(
                "audit destination overlaps a configuration file",
            ));
        }
        Ok(())
    }

    /// Protects every supported primary filename and all named source layers.
    pub(crate) fn validate_config_destinations<'a>(
        &self,
        config_root: Option<&Path>,
        layers: impl IntoIterator<Item = &'a Path>,
    ) -> Result<()> {
        if let Some(root) = config_root {
            for name in mez_config::schema::PRIMARY_CONFIG_FILENAMES {
                self.validate_config_destination(&root.join(name))?;
            }
        }
        for path in layers {
            self.validate_config_destination(path)?;
        }
        Ok(())
    }

    /// A policy refusal before any append state can change. Callers deciding
    /// an entered phase must use this on the same writer, without yielding.
    pub(crate) fn required_disabled_refusal(&self) -> Option<MezError> {
        (!self.config.enabled && self.config.required)
            .then(|| MezError::forbidden("audit logging is required but disabled"))
    }

    /// Runs the with retention operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    pub fn with_retention(mut self, retention: AuditRetentionPolicy) -> Self {
        self.retention = retention;
        self
    }

    /// Runs the append operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    pub fn append(&mut self, record: AuditRecord) -> Result<Option<AuditWrite>> {
        self.append_inner(record, false)
    }

    /// Appends with allocation-bound physical custody through deferred or
    /// synchronous execution. Returned acceptance alone is not disk proof.
    pub(crate) fn append_tracked(&mut self, record: AuditRecord) -> Result<Option<AuditWrite>> {
        self.append_inner(record, true)
    }

    /// Encodes once and binds optional physical evidence before queue handoff.
    fn append_inner(
        &mut self,
        mut record: AuditRecord,
        tracked: bool,
    ) -> Result<Option<AuditWrite>> {
        if let Some(error) = self.required_disabled_refusal() {
            return Err(error);
        }
        if !self.config.enabled {
            return Ok(None);
        }

        #[cfg(test)]
        if record.event_type == "approval"
            && record.outcome == "applied"
            && record.approval_state == "disapprove"
            && std::mem::take(&mut self.reject_next_applied_disapproval_for_tests)
        {
            return Err(MezError::invalid_state(
                "injected applied disapproval audit refusal",
            ));
        }

        record.event_id = self.next_event_id;
        if record.timestamp.is_empty() {
            record.timestamp = current_timestamp();
        }
        let record = record.sanitized();
        let mut line = record_json(&record);
        let hash = if self.config.hash_chain {
            let hash = chained_hash(self.previous_hash.as_deref(), &line);
            line = insert_hash_field(line, &hash);
            self.previous_hash = Some(hash.clone());
            Some(hash)
        } else {
            None
        };
        line.push('\n');

        let receipt = tracked.then(|| {
            super::receipt::AuditAppendReceipt::new(
                &self.config.path,
                line.as_bytes(),
                &self.retention,
                self.defer_writes,
            )
        });
        let mut write = AuditWrite {
            receipt: receipt.clone(),
            event_id: self.next_event_id,
            hash,
        };

        if self.defer_writes {
            self.next_event_id += 1;
            self.deferred_writes.push(AuditDeferredWrite {
                receipt,
                path: self.config.path.clone(),
                bytes: line.into_bytes(),
                retention: self.retention.clone(),
            });
            return Ok(Some(write));
        }

        let guard = match &receipt {
            Some(receipt) => Some(
                receipt
                    .begin(&self.config.path, line.as_bytes(), &self.retention)?
                    .ok_or_else(|| {
                        MezError::invalid_state("fresh audit append was already entered")
                    })?,
            ),
            None => None,
        };
        let result = (|| {
            persist_audit_record(&self.config.path, line.as_bytes(), &self.retention)?;
            if self.config.hash_chain {
                let state = audit_hash_state_from_file(&self.config.path, self.next_event_id)?;
                self.previous_hash = state.last_hash;
                write.hash = state.event_hash;
            }

            self.next_event_id += 1;
            Ok(())
        })();
        if let Some(guard) = guard {
            guard.finish(result.clone());
        }
        result?;
        Ok(Some(write))
    }

    /// Enables or disables deferred audit JSONL writes.
    pub fn set_defer_writes(&mut self, defer: bool) {
        self.defer_writes = defer;
    }

    /// Reports whether audit JSONL writes are deferred to the effect adapter.
    ///
    /// The non-deferred path performs a per-record `sync_all`, a full-file
    /// retention scan, and a full-file hash rescan, so callers that own the
    /// daemon boundary assert this before their first append instead of paying
    /// that cost per record.
    pub(crate) fn writes_are_deferred(&self) -> bool {
        self.defer_writes
    }

    /// Drains audit JSONL records queued for asynchronous persistence.
    pub fn drain_deferred_writes(&mut self) -> Vec<AuditDeferredWrite> {
        std::mem::take(&mut self.deferred_writes)
    }

    /// Runs the path operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    #[cfg(test)]
    pub fn path(&self) -> &Path {
        &self.config.path
    }
}

/// Runs the chained hash operation for this subsystem.
///
/// The function keeps parsing, state changes, and error propagation in
/// the owning module so callers receive typed results instead of relying
/// on duplicated control-flow logic.
pub(super) fn chained_hash(previous_hash: Option<&str>, line: &str) -> String {
    let mut hasher = Sha256::new();
    if let Some(previous_hash) = previous_hash {
        hasher.update(previous_hash.as_bytes());
    }
    hasher.update(b"\0");
    hasher.update(line.as_bytes());
    hasher
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// Hash state recovered from a retained audit JSONL file.
struct AuditHashFileState {
    /// Last retained hash in file order.
    last_hash: Option<String>,
    /// Retained hash for the event that triggered the write, if still present.
    event_hash: Option<String>,
}

/// Reads retained audit hash state after synchronous retention enforcement.
fn audit_hash_state_from_file(path: &Path, event_id: u64) -> Result<AuditHashFileState> {
    let data = fs::read_to_string(path)?;
    let mut state = AuditHashFileState {
        last_hash: None,
        event_hash: None,
    };
    for line in data.lines() {
        let Ok(value) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        let Some(hash) = value.get("hash").and_then(Value::as_str) else {
            continue;
        };
        state.last_hash = Some(hash.to_string());
        if value.get("event_id").and_then(Value::as_u64) == Some(event_id) {
            state.event_hash = Some(hash.to_string());
        }
    }
    Ok(state)
}

/// Performs the actual synchronous append/sync/permissions/retention boundary.
/// Callers retain any tracked guard across this entire operation. An error can
/// follow a partial or complete append and never authorizes automatic replay.
pub(super) fn persist_audit_record(
    path: &Path,
    bytes: &[u8],
    retention: &AuditRetentionPolicy,
) -> Result<()> {
    persist_audit_record_with_directory_sync(path, bytes, retention, |directory| {
        File::open(directory)?.sync_all()?;
        Ok(())
    })
}

pub(super) fn persist_audit_record_with_directory_sync(
    path: &Path,
    bytes: &[u8],
    retention: &AuditRetentionPolicy,
    mut sync_directory: impl FnMut(&Path) -> Result<()>,
) -> Result<()> {
    let parent = path.parent().filter(|path| !path.as_os_str().is_empty());
    let mut created_ancestor_entries = Vec::new();
    if let Some(parent) = parent {
        // Remember the path components that need publication, not just the
        // directory containing the audit file. Sync from the leaf outward.
        for directory in parent.ancestors().take_while(|p| !p.as_os_str().is_empty()) {
            match fs::metadata(directory) {
                Ok(_) => break,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    created_ancestor_entries.push(directory);
                }
                Err(error) => return Err(error.into()),
            }
        }
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(parent)?;
        fs::set_permissions(parent, fs::Permissions::from_mode(0o700))?;
    }
    let mut file = OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)?;
    file.set_permissions(fs::Permissions::from_mode(0o600))?;
    file.write_all(bytes)?;
    file.sync_all()?;
    retention.enforce_jsonl(path)?;
    sync_directory(parent.unwrap_or_else(|| Path::new(".")))?;
    for directory in created_ancestor_entries {
        let owner = directory
            .parent()
            .filter(|path| !path.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        sync_directory(owner)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A file can already be visible when the final directory sync fails.
    /// Report that failure without deleting the original appended record.
    #[test]
    fn audit_first_append_reports_unconfirmed_ancestor_publication() {
        let root = std::env::temp_dir().join(format!(
            "mez-audit-first-publication-{:032x}",
            rand::random::<u128>()
        ));
        fs::create_dir(&root).unwrap();
        let parent = root.join("audit");
        let leaf = parent.join("session");
        let path = leaf.join("events.jsonl");
        let record = b"{\"event_id\":1}\n";
        let mut synced = Vec::new();
        let result = persist_audit_record_with_directory_sync(
            &path,
            record,
            &AuditRetentionPolicy::disabled(),
            |directory| {
                synced.push(directory.to_owned());
                if directory == root {
                    return Err(std::io::Error::other("audit directory sync failed").into());
                }
                File::open(directory)?.sync_all()?;
                Ok(())
            },
        );
        let installed = fs::read(&path).unwrap();
        fs::remove_dir_all(&root).unwrap();

        assert_eq!(synced, [leaf, parent, root]);
        assert_eq!(installed, record);
        assert!(
            result
                .unwrap_err()
                .message()
                .contains("audit directory sync failed")
        );
    }
}
