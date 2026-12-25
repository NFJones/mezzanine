//! Initial fork authority publishes with its exact durable append owner.
//!
//! Projection-bearing admission journals the complete payload before touching
//! the archive, then reconciles rows and the existing crash-safe sidecar under
//! one conversation lease before acknowledging readiness. Retries may repair
//! their own partial publication, but cannot adopt unrelated existing raw
//! history or replace a different epoch. Global recovery preflights every
//! captured projection before any replay changes an archive. The receipt stays
//! authoritative until rows, sidecar and its required-state marker all settle.

use super::{
    AgentTranscriptStore, AppendReceipt, Result, TranscriptAppendBatch, TranscriptStoreError,
};
use mez_agent::TranscriptEntry;
use std::{collections::BTreeMap, fs::File, path::PathBuf};

/// Checked receipt identity, path and decoded rows from the existing reader.
type StoredReceipt = (PathBuf, AppendReceipt, Vec<TranscriptEntry>);

/// New admission cannot create a retired selective authority. This is semantic
/// admission policy, not a codec restriction on existing durable receipts.
pub(super) fn require_supported_initial_projection(
    epoch: Option<&crate::AgentCompactionEpoch>,
) -> Result<()> {
    if epoch.is_some_and(|epoch| !epoch.ranges.is_empty()) {
        return Err(TranscriptStoreError::invalid_state(
            "legacy selective initial projection requires explicit single-head normalization",
        ));
    }
    Ok(())
}

impl AgentTranscriptStore {
    /// Reads original selective authority without persisting an accounting
    /// import. Receipt verification cannot normalize the historical source it
    /// is checking; supported prefix receipts retain their usual import owner.
    fn initial_receipt_authority_locked(
        &self,
        conversation_id: &str,
        expected: Option<&crate::AgentCompactionEpoch>,
    ) -> Result<Option<crate::AgentCompactionEpoch>> {
        if require_supported_initial_projection(expected).is_ok() {
            return self.compaction_epoch_locked(conversation_id);
        }
        let mut current = self.read_compaction_epoch_unmigrated(conversation_id)?;
        if let Some(epoch) = current.as_mut()
            && epoch.version == 3
        {
            epoch.restore_summary_records()?;
        }
        Ok(current)
    }

    /// Rejects unrelated archive adoption or different replay authority before
    /// writing a new journal. A matching retained receipt owns partial writes;
    /// an already identical durable epoch supports idempotent late admission.
    pub(super) fn check_initial_projection_admission_locked(
        &self,
        batch: &TranscriptAppendBatch,
        pending: &[StoredReceipt],
        committed_count: u64,
    ) -> Result<()> {
        if !batch.has_initial_authority() {
            return Ok(());
        }
        let epoch = batch.initial_compaction_epoch();
        let accounting = batch.initial_row_accounting();
        let initial = batch.initial_replay_epoch();
        let typed_committed = initial
            .map(|initial| self.initial_replay_matches_locked(initial))
            .transpose()?
            .unwrap_or(false);
        let current = if initial.is_some() {
            None
        } else {
            self.initial_receipt_authority_locked(batch.conversation_id(), epoch)?
        };
        if current
            .as_ref()
            .is_some_and(|existing| epoch.is_none_or(|epoch| !existing.matches_expected(epoch)))
        {
            return Err(TranscriptStoreError::conflict(
                "initial transcript projection differs from existing authority",
            ));
        }
        if pending.iter().any(|(_, receipt, rows)| {
            receipt.conversation_id == batch.conversation_id()
                && receipt.has_initial_authority()
                && (receipt.compaction_epoch.as_ref() != epoch
                    || receipt.initial_replay_epoch.as_ref() != initial
                    || receipt.initial_row_accounting.as_ref() != accounting
                    || rows != batch.entries())
        }) {
            return Err(TranscriptStoreError::conflict(
                "transcript receipts claim different complete initial payloads",
            ));
        }
        let owned_partial = pending.iter().any(|(_, receipt, rows)| {
            receipt.conversation_id == batch.conversation_id()
                && receipt.compaction_epoch.as_ref() == epoch
                && receipt.initial_replay_epoch.as_ref() == initial
                && receipt.initial_row_accounting.as_ref() == accounting
                && rows == batch.entries()
        });
        if initial.is_some()
            && !typed_committed
            && !owned_partial
            && self.compaction_epoch_marker_is_committed(batch.conversation_id())?
        {
            return Err(TranscriptStoreError::conflict(
                "required initial typed root has lost its original receipt",
            ));
        }
        let current_accounting =
            self.preflight_initial_row_accounting_locked(batch.conversation_id(), accounting)?;
        let durable_initial = if accounting.is_some() {
            current_accounting
        } else {
            current.is_some()
        };
        if !durable_initial
            && !owned_partial
            && self.transcript_path(batch.conversation_id())?.exists()
        {
            return Err(TranscriptStoreError::conflict(
                "initial transcript projection requires a fresh target or matching receipt",
            ));
        }
        if durable_initial && !owned_partial && committed_count < batch.entries().len() as u64 {
            return Err(TranscriptStoreError::conflict(
                "initial transcript replay cannot append new rows without its receipt",
            ));
        }
        Ok(())
    }

    /// Reconciles an initial receipt or saved-fork-owned bundle without releasing
    /// its mutation lane. Ordinary batches remain journal-only until their
    /// usual worker appends them. No historical actions or handoffs execute.
    pub fn reconcile_initial_projection_locked(
        &self,
        batch: &TranscriptAppendBatch,
        lease: &File,
    ) -> Result<()> {
        require_supported_initial_projection(batch.initial_compaction_epoch())?;
        if !batch.has_initial_authority() {
            return Ok(());
        }
        let previous = if let Some(initial) = batch.initial_replay_epoch() {
            self.initial_replay_matches_locked(initial)?;
            None
        } else {
            self.compaction_epoch_locked(batch.conversation_id())?
        };
        if previous.as_ref().is_some_and(|existing| {
            batch
                .initial_compaction_epoch()
                .is_none_or(|epoch| !existing.matches_expected(epoch))
        }) {
            return Err(TranscriptStoreError::conflict(
                "initial transcript projection changed before publication",
            ));
        }
        if batch.initial_replay_epoch().is_some() {
            // The initial receipt or fork generation owns this fresh target. Guard it
            // before any partial rows: losing that required owner must refuse
            // replay rather than silently select an incomplete raw archive.
            self.require_compaction_epoch_locked(batch.conversation_id())?;
        }
        let rows = batch.entries().iter().collect::<Vec<_>>();
        self.append_conversation_rows_locked(batch.conversation_id(), &rows, lease)?;
        if let Some(initial) = batch.initial_replay_epoch() {
            self.publish_initial_copy_accounting_locked(batch)?;
            return self.publish_initial_replay_locked(initial);
        }
        if batch.initial_row_accounting().is_some() {
            self.publish_initial_copy_accounting_locked(batch)?;
        }
        let Some(epoch) = batch.initial_compaction_epoch() else {
            return Ok(());
        };
        // The immutable batch and checked archive already match. The writer
        // validates range groups again and repairs a sidecar-before-marker
        // failure even when the exact sidecar is already present.
        let projection = if let Some(previous) = &previous {
            previous.clone()
        } else {
            let mut projection = epoch.clone();
            if matches!(projection.version, 1 | 2) {
                projection.import_legacy_summary_records()?;
            }
            projection
        };
        self.save_compaction_projection_locked(projection, None, Some(&previous))
    }

    /// Requires both exact replay bytes and the durable required-state marker
    /// before retiring initial ownership, including a metadata-only receipt.
    pub fn verify_initial_projection_committed_locked(
        &self,
        batch: &TranscriptAppendBatch,
    ) -> Result<()> {
        if let Some(initial) = batch.initial_replay_epoch() {
            self.verify_initial_replay_locked(initial)?;
        }
        if let Some(accounting) = batch.initial_row_accounting() {
            self.verify_initial_row_accounting_locked(
                batch.conversation_id(),
                batch.entries(),
                accounting,
            )?;
        }
        if let Some(epoch) = batch.initial_compaction_epoch()
            && (self
                .initial_receipt_authority_locked(batch.conversation_id(), Some(epoch))?
                .as_ref()
                .is_none_or(|current| !current.matches_expected(epoch))
                || !self.compaction_epoch_marker_is_committed(batch.conversation_id())?)
        {
            return Err(TranscriptStoreError::invalid_state(
                "transcript receipt initial projection is not fully committed",
            ));
        }
        Ok(())
    }

    /// Rejects mutually conflicting or superseded projection claims across the
    /// complete recovery snapshot before unrelated valid receipts are replayed.
    pub(super) fn preflight_initial_projection_receipts(
        &self,
        receipts: &[StoredReceipt],
    ) -> Result<()> {
        self.preflight_initial_projection_receipts_inner(receipts, true)
    }

    /// Checks a single conversation's inventory under its existing lease.
    pub(super) fn preflight_initial_projection_receipts_locked(
        &self,
        receipts: &[StoredReceipt],
    ) -> Result<()> {
        self.preflight_initial_projection_receipts_inner(receipts, false)
    }

    fn preflight_initial_projection_receipts_inner(
        &self,
        receipts: &[StoredReceipt],
        acquire_lease: bool,
    ) -> Result<()> {
        let mut projections = BTreeMap::new();
        for (_, receipt, rows) in receipts {
            let payload = (
                receipt.compaction_epoch.as_ref(),
                receipt.initial_replay_epoch.as_ref(),
                receipt.initial_row_accounting.as_ref(),
                rows,
            );
            if receipt.has_initial_authority()
                && projections
                    .insert(receipt.conversation_id.as_str(), payload)
                    .is_some_and(|previous| previous != payload)
            {
                return Err(TranscriptStoreError::conflict(
                    "transcript recovery receipts claim different complete initial payloads",
                ));
            }
        }
        // An original old receipt may retire if its whole promised projection
        // already exists. Incomplete old authority stays retained and cannot
        // cause any recovery writer, including another conversation, to run.
        for (_, receipt, _) in receipts {
            if require_supported_initial_projection(receipt.compaction_epoch.as_ref()).is_err() {
                let _lease = acquire_lease
                    .then(|| self.acquire_conversation_lock(&receipt.conversation_id))
                    .transpose()?;
                if self
                    .verify_missing_append_receipt(&receipt.batch()?)
                    .is_err()
                {
                    require_supported_initial_projection(receipt.compaction_epoch.as_ref())?;
                }
            }
        }
        for (conversation_id, (epoch, initial, accounting, _)) in projections {
            let _lease = acquire_lease
                .then(|| self.acquire_conversation_lock(conversation_id))
                .transpose()?;
            if let Some(initial) = initial {
                self.initial_replay_matches_locked(initial)?;
            } else if self
                .initial_receipt_authority_locked(conversation_id, epoch)?
                .as_ref()
                .is_some_and(|current| epoch.is_none_or(|epoch| !current.matches_expected(epoch)))
            {
                return Err(TranscriptStoreError::conflict(
                    "transcript recovery initial projection conflicts with durable authority",
                ));
            }
            self.preflight_initial_row_accounting_locked(conversation_id, accounting)?;
        }
        Ok(())
    }
}
