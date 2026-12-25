//! Conversation-local startup refusal without discarding accepted append source.
//!
//! Canonical filename routing establishes the affected conversation before its
//! receipt is read. Unroutable inventory remains fatal. Every healthy inventory
//! is preflighted before any replay; failed conversations retain all their files
//! and are excluded from automatic hydration by the runtime. Strict recovery and
//! qualified native restoration continue to propagate failures.

use super::*;
use std::collections::{BTreeMap, BTreeSet};

mod revalidation;

impl AgentTranscriptStore {
    /// Checks the raw source of an active binding before ordinary hydration.
    /// Lock and recovery failures remain startup errors. Only a missing,
    /// malformed, or incomplete raw archive is returned as a local refusal.
    fn preflight_startup_raw_transcript(
        &self,
        conversation: &str,
        required_entries: u64,
    ) -> Result<Option<TranscriptStoreError>> {
        let _lease = self.acquire_conversation_lock(conversation)?;
        use crate::error::TranscriptStoreErrorKind;
        if let Err(error) = self.check_revalidated_startup_prefix_locked(conversation) {
            return Ok(Some(error));
        }
        if let Err(error) = self.check_verified_typed_startup_tail_locked(conversation) {
            return Ok(Some(error));
        }
        // Resolve the archive before classifying read errors. Namespace and
        // recovery errors must never be interpreted as damage to raw rows.
        let path = self.selected_raw_path(conversation)?;
        let file = match self.sealed_reader(conversation) {
            Ok(Some(file)) => file,
            Err(error) => return Ok(Some(error)),
            Ok(None) => match fs::File::open(path) {
                Ok(file) => file,
                Err(error)
                    if required_entries == 0 && error.kind() == std::io::ErrorKind::NotFound =>
                {
                    return Ok(self
                        .check_revalidation_origins_locked(conversation, 0, false, |_| true)
                        .and_then(|()| self.check_recovery_summary_frontier_locked(conversation, 0))
                        .err());
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    return Ok(Some(TranscriptStoreError::new(
                        TranscriptStoreErrorKind::NotFound,
                        "required transcript archive is missing",
                    )));
                }
                Err(error) => return Err(error.into()),
            },
        };
        match Self::visit_validated_transcript(conversation, file, |_| {}) {
            Ok(count) if count >= required_entries => Ok(self
                .check_revalidation_origins_locked(conversation, count, false, |_| true)
                .and_then(|()| self.check_recovery_summary_frontier_locked(conversation, count))
                .err()),
            Ok(_) => Ok(Some(TranscriptStoreError::invalid_state(
                "required transcript archive is incomplete",
            ))),
            Err(error)
                if matches!(
                    error.kind(),
                    TranscriptStoreErrorKind::InvalidArgs | TranscriptStoreErrorKind::InvalidState
                ) || error.io_kind() == Some(std::io::ErrorKind::InvalidData) =>
            {
                Ok(Some(TranscriptStoreError::invalid_state(
                    "required transcript archive has malformed or unordered rows",
                )))
            }
            Err(error) => Err(error),
        }
    }

    /// Ordinary daemon startup does not settle another session's checkpoint
    /// obligations or publish an ownerless refusal in their place.
    pub fn recover_scoped_append_receipts_for_startup(
        &self,
        session: &str,
        required: &BTreeMap<&str, u64>,
        mut failures: BTreeMap<String, TranscriptStoreError>,
    ) -> Result<BTreeMap<String, TranscriptStoreError>> {
        let mut subjects = BTreeSet::new();
        for path in self.append_receipt_paths()? {
            if let Some(id) = receipt_conversation_id(&path)? {
                subjects.insert(id.to_owned());
            }
        }
        let mut ready = Vec::new();
        let mut checked_frontiers = BTreeSet::new();
        for id in subjects {
            if self.startup_refusal_is_retained(&id)? || failures.contains_key(&id) {
                continue;
            }
            let mut minimum = required
                .get(id.as_str())
                .copied()
                .unwrap_or_default()
                .max(self.revalidated_startup_frontier(&id)?.unwrap_or_default());
            let lease = match self.acquire_conversation_lock_without_recovery(&id) {
                Ok(lease) => lease,
                Err(error) => {
                    failures.insert(id, error);
                    continue;
                }
            };
            {
                let local = self.startup_checkpoint_frontier(session, &id)?;
                minimum = minimum.max(local.unwrap_or_default());
                if self.has_foreign_startup_checkpoint(session, &id, false)? {
                    if local.is_some() || required.contains_key(id.as_str()) {
                        match self.check_foreign_startup_history_locked(&id, minimum) {
                            Ok(()) => {
                                checked_frontiers.insert(id);
                            }
                            Err(error) => {
                                failures.insert(id, error);
                            }
                        }
                    }
                    continue;
                }
            }
            if let Err(error) = self
                .recover_replay_raw_revision_locked(&id)
                .and_then(|()| self.recover_row_origins_rewrite_locked(&id))
            {
                failures.insert(id, error);
                continue;
            }
            // Shared namespace failures are never attributed to this subject.
            // Revalidate after locking so a newly appeared unknown name cannot
            // hide inside a local source-read refusal.
            let paths = self.append_receipt_paths()?;
            for path in &paths {
                receipt_conversation_id(path)?;
            }
            let read = self.read_locked_append_receipts_at(&[&id], paths);
            drop(lease);
            let receipts = match read {
                Ok(receipts) => receipts
                    .into_iter()
                    .filter(|(_, receipt, _)| receipt.custody_plan().is_none())
                    .collect::<Vec<_>>(),
                Err(error) => {
                    failures.insert(id, error);
                    continue;
                }
            };
            match self.preflight_append_recovery(&receipts) {
                Ok(frontiers) => {
                    if let Some(&frontier) = frontiers.get(id.as_str()) {
                        if frontier < minimum {
                            failures.insert(id, TranscriptStoreError::invalid_state(
                                "required transcript archive is incomplete even with checked append receipts",
                            ));
                            continue;
                        }
                        checked_frontiers.insert(id.clone());
                    } else if let Some(error) =
                        self.preflight_startup_raw_transcript(&id, minimum)?
                    {
                        failures.insert(id, error);
                        continue;
                    }
                    ready.push((id, minimum));
                }
                Err(error) => {
                    failures.insert(id, error);
                }
            }
        }
        for (&id, &count) in required {
            if !checked_frontiers.contains(id)
                && !failures.contains_key(id)
                && !self.startup_refusal_is_retained(id)?
                && let Some(error) = self.preflight_startup_raw_transcript(
                    id,
                    count.max(self.revalidated_startup_frontier(id)?.unwrap_or_default()),
                )?
            {
                failures.insert(id.to_owned(), error);
            }
        }
        for (id, minimum) in ready {
            if self.startup_refusal_is_retained(&id)? {
                continue;
            }
            let lease = self.acquire_conversation_lock_without_recovery(&id)?;
            let mut minimum = minimum;
            {
                let local = self.startup_checkpoint_frontier(session, &id)?;
                minimum = minimum.max(local.unwrap_or_default());
                if self.has_foreign_startup_checkpoint(session, &id, false)? {
                    if (local.is_some() || required.contains_key(id.as_str()))
                        && let Err(error) = self.check_foreign_startup_history_locked(&id, minimum)
                    {
                        failures.insert(id, error);
                    }
                    continue;
                }
            }
            if self.startup_refusal_is_retained(&id)? {
                continue;
            }
            if let Err(error) = self.replay_scoped_startup_receipts_locked(&id, minimum, &lease) {
                failures.insert(id, error);
            }
        }
        Ok(failures)
    }

    /// A foreign owner fences mutation, not hydration of already committed
    /// history. Use the explicit-resume proof without retiring any receipts.
    fn check_foreign_startup_history_locked(&self, id: &str, minimum: u64) -> Result<()> {
        self.require_no_startup_refusal(id)?;
        let committed = self.validate_restored_transcript(id)?;
        self.check_revalidated_startup_prefix_locked(id)?;
        self.check_verified_typed_startup_tail_locked(id)?;
        self.check_revalidation_origins_locked(id, committed, false, |_| true)?;
        self.check_recovery_summary_frontier_locked(id, committed)?;
        if committed < minimum || self.has_checkpoint_beyond_resume_locked(id, committed)? {
            return Err(TranscriptStoreError::conflict(
                "saved transcript is shorter than a current session checkpoint",
            ));
        }
        self.check_direct_resume_receipts_locked(id, committed)
    }

    /// A summary is negative evidence of missing committed rows, never a
    /// source for reconstructing them. Count only physically qualified rows.
    pub(crate) fn check_recovery_summary_frontier_locked(
        &self,
        id: &str,
        published: u64,
    ) -> Result<()> {
        self.check_summary_for_startup_retry_locked(id, published, false)
    }

    /// A checked accounted retry with matching RAW can rebuild an undecodable
    /// summary. Decode failure does not excuse a valid ahead or foreign summary.
    fn check_summary_for_startup_retry_locked(
        &self,
        id: &str,
        published: u64,
        repairable: bool,
    ) -> Result<()> {
        let summary = match self.read_summary_sidecar(id) {
            Err(error)
                if repairable
                    && (error.kind() == crate::error::TranscriptStoreErrorKind::InvalidArgs
                        || error.io_kind() == Some(std::io::ErrorKind::InvalidData)) =>
            {
                return Ok(());
            }
            other => other?,
        };
        if summary.is_some_and(|summary| {
            summary.conversation_id != id || summary.entries as u64 > published
        }) {
            return Err(TranscriptStoreError::conflict(
                "saved summary identifies missing committed rows or a different archive owner",
            ));
        }
        Ok(())
    }

    /// Rechecks the current inventory and frontier under the same lease used
    /// for settlement. The scoped caller has already checked foreign ownership.
    fn replay_scoped_startup_receipts_locked(
        &self,
        id: &str,
        minimum: u64,
        lease: &fs::File,
    ) -> Result<()> {
        if self.revalidated_startup_frontier(id)?.is_some() {
            return self.replay_revalidated_startup_receipts_locked(id, minimum, lease);
        }
        let mut receipts = self.read_locked_append_receipts(&[id])?;
        receipts.retain(|(_, receipt, _)| receipt.custody_plan().is_none());
        let claims = ordinary_accounting::ordinary_receipt_claims(&receipts)?;
        let (committed, frontier, pending, published) =
            self.checked_append_frontier_locked(id, &receipts, &claims)?;
        if frontier < minimum {
            return Err(TranscriptStoreError::conflict(
                "current receipt inventory cannot reach the saved checkpoint frontier",
            ));
        }
        if !receipts.is_empty() {
            self.ensure_custody_receipts_settled_locked(id)?;
            // Exact overlap alone cannot settle a duplicate against divergent
            // committed history. A sealed interrupted writer may have
            // published its summary before its cut.
            self.check_receipt_origin_chain_locked(
                id,
                committed,
                pending.is_some(),
                &receipts,
                |_| true,
            )?;
        }
        self.preflight_initial_projection_receipts_locked(&receipts)?;
        for (_, receipt, _) in &receipts {
            let batch = receipt.batch()?;
            self.check_ordinary_accounting_admission_locked(&batch, &receipts, committed)?;
        }
        self.check_startup_receipt_peer_controls_locked(id, &receipts, pending.is_some())?;
        receipts.sort_by_key(|(_, receipt, _)| {
            (
                pending
                    .as_ref()
                    .is_some_and(|owner| receipt.suffix_owner() != *owner),
                receipt.first_sequence,
                receipt.generation,
            )
        });
        if let Some((_, first, _)) = receipts.first() {
            let repairable = first.row_accounting.is_some()
                && (first.first_sequence <= committed
                    || pending
                        .as_ref()
                        .is_some_and(|owner| first.suffix_owner() == *owner));
            self.check_summary_for_startup_retry_locked(id, published, repairable)?;
        }
        for (_, receipt, rows) in receipts {
            let batch = receipt.batch()?;
            if initial_projection::require_supported_initial_projection(
                batch.initial_compaction_epoch(),
            )
            .is_err()
            {
                self.settle_prepared_transcript_receipt_locked(&batch, &receipt, lease, None)?;
            } else if batch.row_accounting().is_some() {
                self.commit_accounted_locked(&batch, receipt, lease, None, false)?;
            } else {
                self.accept_prepared_transcript_receipt_locked(&batch, &receipt, lease, false)?;
                if !batch.has_initial_authority() {
                    self.append_conversation_rows_locked(
                        id,
                        &rows.iter().collect::<Vec<_>>(),
                        lease,
                    )?;
                    if rows.iter().any(|row| {
                        row.role == mez_agent::TranscriptRole::System
                            && row.content.starts_with(crate::compaction_handoff::MARKER)
                    }) {
                        self.validate_terminal_compaction_handoffs_locked(id)?;
                    }
                }
                self.settle_prepared_transcript_receipt_locked(&batch, &receipt, lease, None)?;
            }
        }
        Ok(())
    }

    /// Validates original peer custody before any receipt in the checked chain
    /// writes. A control may use an earlier source in another accepted receipt.
    fn check_startup_receipt_peer_controls_locked(
        &self,
        id: &str,
        receipts: &[ordinary_accounting::StoredReceipt],
        interrupted: bool,
    ) -> Result<()> {
        let rows = receipts.iter().flat_map(|(_, _, rows)| rows);
        self.check_startup_peer_control_sources_locked(id, rows, interrupted)
    }
}

#[cfg(test)]
mod tests;

/// Refused source and dependent children outlive their active pane bindings.
/// This journal grants no source/restore authority. A verified state retains
/// the original required frontier across daemon and destination sessions.
const REFUSAL_DIRECTORY: &str = ".startup-refusals-v1";
const OBLIGATION_DIRECTORY: &str = ".startup-refusal-obligations-v1";

impl AgentTranscriptStore {
    /// Durably protects isolated history from automatic age/count retention.
    /// Existing holds remain conservative even if the receipt was later repaired.
    pub fn retain_startup_refusal(&self, conversation: &str) -> Result<()> {
        validate_conversation_id(conversation)?;
        let _lease = self.acquire_conversation_lock_without_recovery(conversation)?;
        self.ensure_startup_refusal_marker_locked(conversation)?;
        self.retain_bound_startup_refusal_locked(conversation)
    }

    /// Keeps a separate conservative veto if a bound obligation is lost.
    fn ensure_startup_refusal_marker_locked(&self, conversation: &str) -> Result<()> {
        let directory = self.prepare_startup_refusal_directory()?;
        let path = directory.join(conversation);
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)
        {
            Ok(file) => file.sync_all()?,
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => (),
            Err(error) => return Err(error.into()),
        }
        fs::File::open(&directory)?.sync_all()?;
        Ok(())
    }

    /// Creates and syncs only the private refusal journal namespace.
    fn prepare_startup_refusal_directory(&self) -> Result<PathBuf> {
        self.prepare_startup_recovery_directory(REFUSAL_DIRECTORY)
    }

    /// Creates either private namespace without following aliases.
    fn prepare_startup_recovery_directory(&self, name: &str) -> Result<PathBuf> {
        use std::os::unix::fs::DirBuilderExt;
        self.ensure_store_dir()?;
        let directory = self.root.join(name);
        match fs::DirBuilder::new().mode(0o700).create(&directory) {
            Ok(()) => (),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => (),
            Err(error) => return Err(error.into()),
        }
        Self::check_startup_refusal_directory(&directory)?;
        fs::File::open(&self.root)?.sync_all()?;
        Ok(directory)
    }

    /// Rejects namespace aliases and distinguishes an uninitialized store.
    fn check_startup_refusal_directory(directory: &Path) -> Result<bool> {
        let metadata = match fs::symlink_metadata(directory) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
            Err(error) => return Err(error.into()),
        };
        if !metadata.is_dir() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::NotADirectory,
                "startup refusal namespace is not a real directory",
            )
            .into());
        }
        if metadata.uid() != rustix::process::geteuid().as_raw() || metadata.mode() & 0o077 != 0 {
            return Err(TranscriptStoreError::invalid_state(
                "startup refusal namespace must be an owned private directory",
            ));
        }
        Ok(true)
    }

    /// Presence is a conservative retention veto, never a restore capability.
    pub fn startup_refusal_is_retained(&self, conversation: &str) -> Result<bool> {
        Ok(self
            .read_startup_refusal(conversation)?
            .is_some_and(|state| state.is_none_or(|state| !state.verified)))
    }

    /// A retained refusal is an explicit model-history adoption veto. Clearing
    /// it after repair supplies no authority and never skips source validation.
    pub fn require_no_startup_refusal(&self, conversation: &str) -> Result<()> {
        if self.startup_refusal_is_retained(conversation)? {
            return Err(TranscriptStoreError::conflict(
                "conversation startup recovery was refused; repair and revalidate the saved source or use /new",
            ));
        }
        Ok(())
    }

    /// Invalidates the recovery owner under the same lease as explicit deletion.
    /// The original checkpoint backup remains inert and cannot be reused.
    pub(crate) fn retire_deleted_startup_refusal_locked(&self, conversation: &str) -> Result<()> {
        for name in [OBLIGATION_DIRECTORY, REFUSAL_DIRECTORY] {
            let directory = self.root.join(name);
            if !Self::check_startup_refusal_directory(&directory)? {
                continue;
            }
            match fs::remove_file(directory.join(conversation)) {
                Ok(()) => (),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => (),
                Err(error) => return Err(error.into()),
            }
            fs::File::open(directory)?.sync_all()?;
        }
        Ok(())
    }
}
