//! Journal-qualified ordinary placement publishes under the raw append lease.
//!
//! New proposals cannot adopt previously committed implicit legacy rows. Exact
//! retained receipts may finish their own interrupted raw/map publication. Cold
//! canonical replay repairs those accepted receipts before exposing occurrence
//! identities, so a crash cannot briefly lend the archive-slot fallback ID to a
//! row whose actual producer already owns a different occurrence.

use super::{
    AgentTranscriptStore, AppendReceipt, Result, TranscriptAppendBatch, TranscriptStoreError,
};
use crate::OrdinaryAppendFailureStage as Stage;
use mez_agent::{ContextBlockOccurrenceId, TranscriptEntry};
use rusqlite::{Connection, OptionalExtension, params};
use std::os::unix::fs::MetadataExt;
use std::{collections::BTreeMap, fs::File, path::PathBuf};

pub(super) type StoredReceipt = (PathBuf, AppendReceipt, Vec<TranscriptEntry>);
pub(super) type ReceiptRowClaims<'a> = BTreeMap<(&'a str, u64), &'a TranscriptEntry>;

/// Original RAW source and placement connection for one accounted write.
/// The separate placement descriptor prevents inode reuse during settlement.
/// It does not bind SQLite's VFS or journal I/O to a directory descriptor.
pub(super) struct ReconciledOrdinaryAppend {
    pub(super) raw: crate::store::ReconciledRawTranscript,
    pub(super) connection: Connection,
    placement: PlacementSelection,
}

impl ReconciledOrdinaryAppend {
    pub(super) fn check_placement(&self) -> Result<()> {
        self.placement.check()
    }

    pub(super) fn verify_accounting(
        &self,
        store: &AgentTranscriptStore,
        batch: &TranscriptAppendBatch,
    ) -> Result<()> {
        store.verify_ordinary_accounting_on_connection(batch, &self.connection)
    }
}

struct PlacementSelection {
    path: PathBuf,
    file: File,
}

impl PlacementSelection {
    fn check(&self) -> Result<()> {
        let changed = || {
            TranscriptStoreError::conflict("transcript placement changed during ordinary append")
        };
        let selected = match std::fs::symlink_metadata(&self.path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Err(changed()),
            Err(error) => return Err(error.into()),
        };
        let original = self.file.metadata()?;
        if !selected.is_file()
            || selected.nlink() != 1
            || original.nlink() != 1
            || (selected.dev(), selected.ino()) != (original.dev(), original.ino())
        {
            return Err(changed());
        }
        Ok(())
    }
}

/// Checks all retained raw and occurrence claims before any publication. This
/// pure check is shared by global recovery and one already-locked replay lane.
pub(super) fn ordinary_receipt_claims(receipts: &[StoredReceipt]) -> Result<ReceiptRowClaims<'_>> {
    let mut rows = BTreeMap::new();
    let mut origins = BTreeMap::new();
    let mut placements = BTreeMap::new();
    for (_, receipt, entries) in receipts {
        for entry in entries {
            let key = (receipt.conversation_id.as_str(), entry.sequence);
            if rows
                .insert(key, entry)
                .is_some_and(|previous| previous != entry)
            {
                return Err(TranscriptStoreError::conflict(
                    "transcript recovery receipts conflict at the same sequence",
                ));
            }
        }
        if let Some(accounting) = &receipt.row_accounting {
            for (sequence, origin) in accounting.origins() {
                if placements
                    .insert((receipt.conversation_id.as_str(), *origin), *sequence)
                    .is_some_and(|previous| previous != *sequence)
                {
                    return Err(TranscriptStoreError::conflict(
                        "recovery append occurrence has multiple placements",
                    ));
                }
                let key = (receipt.conversation_id.as_str(), *sequence);
                if origins
                    .insert(key, *origin)
                    .is_some_and(|previous| previous != *origin)
                {
                    return Err(TranscriptStoreError::conflict(
                        "recovery append occurrences conflict",
                    ));
                }
            }
        }
    }
    for (_, receipt, entries) in receipts {
        for entry in entries {
            if let Some(origin) = origins.get(&(receipt.conversation_id.as_str(), entry.sequence))
                && receipt
                    .row_accounting
                    .as_ref()
                    .and_then(|owner| owner.origins().get(&entry.sequence))
                    != Some(origin)
            {
                return Err(TranscriptStoreError::conflict(
                    "recovery append has conflicting unaccounted ownership",
                ));
            }
        }
    }
    Ok(rows)
}

impl AgentTranscriptStore {
    /// Checks the original committed rows together with the exact receipt
    /// proposals before recovery may publish or retire any of those rows.
    pub(super) fn check_receipt_origin_chain_locked(
        &self,
        cid: &str,
        committed: u64,
        interrupted: bool,
        receipts: &[StoredReceipt],
        receipt_covers: impl FnMut(u64) -> bool,
    ) -> Result<()> {
        let proposed = receipts
            .iter()
            .flat_map(|(_, receipt, rows)| {
                rows.iter().map(|row| {
                    let origin = receipt
                        .row_accounting
                        .as_ref()
                        .and_then(|accounting| accounting.origins().get(&row.sequence))
                        .copied();
                    (row.sequence, (row, origin))
                })
            })
            .collect();
        self.check_revalidation_origin_chain_locked(
            cid,
            committed,
            interrupted,
            receipt_covers,
            Some(&proposed),
        )
    }

    /// Reads existing explicit placement and available costs without migration.
    /// Missing overrides are repairable only by an actual retained receipt.
    pub(super) fn ordinary_accounting_state_locked(
        &self,
        batch: &TranscriptAppendBatch,
    ) -> Result<BTreeMap<u64, ContextBlockOccurrenceId>> {
        let Some(accounting) = batch.row_accounting() else {
            return Ok(BTreeMap::new());
        };
        accounting.validate(batch.entries())?;
        let cid = batch.conversation_id();
        if !self.root.join(cid).join("row-origins.sqlite3").exists() {
            if self.row_origins_required_locked(cid)? {
                return Err(TranscriptStoreError::invalid_state(
                    "required ordinary row placement is missing",
                ));
            }
            return Ok(BTreeMap::new());
        }
        let connection = self.open_row_origins_locked(cid)?;
        let (placed, version) = Self::read_ordinary_placement(accounting, &connection)?;
        if version >= 2 {
            Self::read_row_costs(&connection, accounting.origins())?;
        }
        Ok(placed)
    }

    fn read_ordinary_placement(
        accounting: &crate::TranscriptAppendAccounting,
        connection: &Connection,
    ) -> Result<(BTreeMap<u64, ContextBlockOccurrenceId>, u32)> {
        let version: u32 = connection.query_row("PRAGMA user_version", [], |row| row.get(0))?;
        let (costs, inheritance): (bool, bool) = connection.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='row_costs'), EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='initial_inheritance')",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        if (version == 1 && costs)
            || (version >= 2 && !costs)
            || (version < 3 && inheritance)
            || (version >= 3 && !inheritance)
        {
            return Err(TranscriptStoreError::invalid_state(
                "ordinary row accounting schema conflicts with its version",
            ));
        }
        let mut select =
            connection.prepare_cached("SELECT origin FROM origins WHERE sequence=?1")?;
        let mut sql =
            String::from("SELECT EXISTS(SELECT 1 FROM origins WHERE origin=?1 AND sequence<>?2");
        if version >= 4 {
            sql.push_str(" UNION SELECT 1 FROM row_digests WHERE origin=?1 AND sequence<>?2");
        }
        if version >= 5 {
            sql.push_str(" UNION SELECT 1 FROM execution_sources WHERE origin=?1 AND sequence<>?2");
        }
        sql.push(')');
        let mut original_placement = connection.prepare_cached(&sql)?;
        let mut placed = BTreeMap::new();
        for (sequence, expected) in accounting.origins() {
            // Detect an existing occurrence at another position before raw
            // append or receipt admission. SQLite publication is too late: its
            // rollback cannot undo bytes already appended to history.tsv.
            let elsewhere: bool = original_placement.query_row(
                params![String::from(*expected), sequence.to_string()],
                |row| row.get(0),
            )?;
            if elsewhere {
                return Err(TranscriptStoreError::conflict(
                    "ordinary append occurrence already has a different original placement",
                ));
            }
            let current: Option<String> = select
                .query_row([sequence.to_string()], |row| row.get(0))
                .optional()?;
            if let Some(current) = current {
                let current = ContextBlockOccurrenceId::try_from(current)?;
                if current != *expected {
                    return Err(TranscriptStoreError::conflict(
                        "ordinary append occurrence is already owned",
                    ));
                }
                placed.insert(*sequence, current);
            }
        }
        Ok((placed, version))
    }

    /// Rejects overlapping owners before a journal can create recovery rights.
    pub(super) fn check_ordinary_accounting_admission_locked(
        &self,
        batch: &TranscriptAppendBatch,
        pending: &[StoredReceipt],
        committed: u64,
    ) -> Result<()> {
        let Some(accounting) = batch.row_accounting() else {
            return Ok(());
        };
        let placed = self.ordinary_accounting_state_locked(batch)?;
        let matching = pending.iter().any(|(_, receipt, rows)| {
            receipt.conversation_id == batch.conversation_id()
                && receipt.row_accounting.as_ref() == Some(accounting)
                && rows == batch.entries()
        });
        for (_, receipt, rows) in pending {
            if receipt.conversation_id != batch.conversation_id() {
                continue;
            }
            if let Some(previous) = &receipt.row_accounting {
                for (sequence, origin) in accounting.origins() {
                    if previous.origins().iter().any(|(old_sequence, old_origin)| {
                        old_origin == origin && old_sequence != sequence
                    }) {
                        return Err(TranscriptStoreError::conflict(
                            "pending append occurrence already has a different placement",
                        ));
                    }
                }
            }
            for row in rows {
                if let Some(expected) = accounting.origins().get(&row.sequence)
                    && receipt
                        .row_accounting
                        .as_ref()
                        .and_then(|owner| owner.origins().get(&row.sequence))
                        != Some(expected)
                {
                    return Err(TranscriptStoreError::conflict(
                        "pending append has a different occurrence owner",
                    ));
                }
            }
        }
        if !matching
            && (batch
                .entries()
                .iter()
                .any(|row| row.sequence <= committed && !placed.contains_key(&row.sequence))
                || placed.keys().any(|sequence| *sequence > committed))
        {
            return Err(TranscriptStoreError::conflict(
                "ordinary append requires original placement or its retained receipt",
            ));
        }
        Ok(())
    }

    /// Commits raw rows and their original placement before releasing the lease.
    /// Receipt publication precedes this operation, retaining partial failure.
    fn reconcile_ordinary_accounting_locked(
        &self,
        batch: &TranscriptAppendBatch,
        lease: &File,
        mut extension: Option<crate::store::ValidatedRawExtension>,
        receipt: &AppendReceipt,
        check_owner: impl Fn() -> Result<()>,
    ) -> Result<(usize, ReconciledOrdinaryAppend)> {
        let Some(accounting) = batch.row_accounting() else {
            return Err(TranscriptStoreError::invalid_args(
                "ordinary append is missing its occurrence proposal",
            )
            .at_ordinary_append_stage(Stage::BeforeRawReconciliation));
        };
        let before_raw = |error: TranscriptStoreError| {
            error.at_ordinary_append_stage(Stage::BeforeRawReconciliation)
        };
        check_owner().map_err(before_raw)?;
        self.ordinary_accounting_state_locked(batch)
            .map_err(before_raw)?;
        self.ensure_custody_receipts_settled_locked(batch.conversation_id())
            .map_err(before_raw)?;
        #[cfg(any(test, feature = "test-support"))]
        self.check_transcript_append_failure_for_tests()
            .map_err(before_raw)?;
        if let Some(extension) = &mut extension {
            self.check_acquired_conversation_lock(batch.conversation_id(), lease)
                .map_err(before_raw)?;
            check_owner().map_err(before_raw)?;
            extension.present = self
                .arm_sealed_suffix(batch, extension, &receipt.suffix_owner())
                .map_err(before_raw)?;
        }
        let rows = batch.entries().iter().collect::<Vec<_>>();
        let (bytes, source) = self
            .reconcile_conversation_rows_locked(
                batch.conversation_id(),
                &rows,
                lease,
                true,
                extension,
                &check_owner,
            )
            .and_then(|(bytes, source)| {
                source.map(|source| (bytes, source)).ok_or_else(|| {
                    TranscriptStoreError::invalid_state(
                        "ordinary append has no reconciled raw source",
                    )
                })
            })
            .map_err(|error| error.at_ordinary_append_stage(Stage::RawReconciliation))?;
        check_owner().map_err(|error| error.at_ordinary_append_stage(Stage::RowAccounting))?;
        let (connection, placement) = self
            .publish_reconciled_ordinary_accounting_locked(
                batch,
                accounting,
                &source,
                receipt,
                lease,
                &check_owner,
            )
            .map_err(|error| error.at_ordinary_append_stage(Stage::RowAccounting))?;
        Ok((
            bytes,
            ReconciledOrdinaryAppend {
                raw: source,
                connection,
                placement,
            },
        ))
    }

    /// Publishes and verifies placement after raw reconciliation has succeeded.
    fn publish_reconciled_ordinary_accounting_locked(
        &self,
        batch: &TranscriptAppendBatch,
        accounting: &crate::TranscriptAppendAccounting,
        source: &crate::store::ReconciledRawTranscript,
        receipt: &AppendReceipt,
        lease: &File,
        check_owner: &impl Fn() -> Result<()>,
    ) -> Result<(Connection, PlacementSelection)> {
        self.check_reconciled_raw_source_locked(batch.conversation_id(), source)?;
        let path = self
            .session_dir_path(batch.conversation_id())?
            .join("row-origins.sqlite3");
        let (mut connection, file) = self.open_row_origins_with_selection_locked(
            batch.conversation_id(),
            lease,
            check_owner,
        )?;
        let placement = PlacementSelection { path, file };
        placement.check()?;
        check_owner()?;
        Self::ensure_row_cost_schema(&mut connection)?;
        placement.check()?;
        let transaction = connection.transaction()?;
        let existing = Self::read_row_costs(&transaction, accounting.origins())?;
        for (sequence, origin) in accounting.origins() {
            transaction.execute(
                "INSERT INTO origins VALUES (?1, ?2) ON CONFLICT(sequence) DO NOTHING",
                params![sequence.to_string(), String::from(*origin)],
            )?;
        }
        for (sequence, record) in accounting.records() {
            if !existing.contains_key(sequence) {
                transaction.execute(
                    "INSERT INTO row_costs VALUES (?1, ?2)",
                    params![
                        String::from(record.occurrence_id()),
                        serde_json::to_string(record).map_err(|_| {
                            TranscriptStoreError::invalid_state("ordinary row cost encode failed")
                        })?
                    ],
                )?;
            }
        }
        self.publish_row_digests_in_transaction(&transaction, batch)?;
        self.publish_raw_cut(&transaction, batch, source, &receipt.suffix_owner())?;
        placement.check()?;
        check_owner()?;
        self.check_acquired_conversation_lock(batch.conversation_id(), lease)?;
        transaction.commit()?;
        placement.check()?;
        check_owner()?;
        self.require_row_origins_for_reconciled_raw_locked(batch.conversation_id(), source)?;
        if batch.entries().iter().any(|entry| {
            entry.role == mez_agent::TranscriptRole::System
                && entry
                    .content
                    .starts_with(super::super::compaction_handoff::MARKER)
        }) {
            self.validate_terminal_compaction_handoffs_locked(batch.conversation_id())?;
        }
        placement.check()?;
        Ok((connection, placement))
    }

    /// Checks already-published accounting without resolving another database
    /// name. The caller still checks that the original file remains selected.
    fn verify_ordinary_accounting_on_connection(
        &self,
        batch: &TranscriptAppendBatch,
        connection: &Connection,
    ) -> Result<()> {
        let accounting = batch.row_accounting().ok_or_else(|| {
            TranscriptStoreError::invalid_state("reconciled append is missing row accounting")
        })?;
        accounting.validate(batch.entries())?;
        let (placed, _) = Self::read_ordinary_placement(accounting, connection)?;
        if placed != *accounting.origins()
            || !self.row_origins_required_locked(batch.conversation_id())?
        {
            return Err(TranscriptStoreError::invalid_state(
                "ordinary append occurrence publication is incomplete",
            ));
        }
        let costs = Self::read_row_costs(connection, accounting.origins())?;
        let images =
            self.read_indexed_row_origins(connection, batch.conversation_id(), batch.entries())?;
        Self::verify_ordinary_costs_and_images(batch, accounting, &costs, &images)
    }

    /// Requires original placement and available proposal costs before receipt
    /// retirement; a valid later rendering cache is never rolled back.
    pub fn verify_ordinary_accounting_committed_locked(
        &self,
        batch: &TranscriptAppendBatch,
    ) -> Result<()> {
        let Some(accounting) = batch.row_accounting() else {
            return Ok(());
        };
        if self.ordinary_accounting_state_locked(batch)? != *accounting.origins()
            || !self.row_origins_required_locked(batch.conversation_id())?
        {
            return Err(TranscriptStoreError::invalid_state(
                "ordinary append occurrence publication is incomplete",
            ));
        }
        let costs =
            self.transcript_row_records_locked(batch.conversation_id(), accounting.origins())?;
        let images =
            self.available_indexed_row_origins_locked(batch.conversation_id(), batch.entries())?;
        Self::verify_ordinary_costs_and_images(batch, accounting, &costs, &images)
    }

    fn verify_ordinary_costs_and_images(
        batch: &TranscriptAppendBatch,
        accounting: &crate::TranscriptAppendAccounting,
        costs: &crate::row_origins::TranscriptRowRecords,
        images: &crate::row_origins::TranscriptRowOrigins,
    ) -> Result<()> {
        if accounting
            .records()
            .keys()
            .any(|sequence| !costs.contains_key(sequence))
        {
            return Err(TranscriptStoreError::invalid_state(
                "ordinary append cost publication is incomplete",
            ));
        }
        if images.len() == batch.entries().len() && images != accounting.origins() {
            return Err(TranscriptStoreError::invalid_state(
                "ordinary append fingerprint owner changed",
            ));
        }
        Ok(())
    }

    /// Checks every accounted proposal before recovery can mutate an unrelated
    /// archive, including equal-byte claims with conflicting original IDs.
    pub(super) fn preflight_ordinary_accounting_receipts<'a>(
        &self,
        receipts: &'a [StoredReceipt],
    ) -> Result<ReceiptRowClaims<'a>> {
        let claimed = ordinary_receipt_claims(receipts)?;
        for (_, receipt, _) in receipts {
            let batch = receipt.batch()?;
            if batch.row_accounting().is_some() {
                let _lease = self.acquire_conversation_lock(batch.conversation_id())?;
                self.ordinary_accounting_state_locked(&batch)?;
            }
        }
        Ok(claimed)
    }

    /// Writes one original ordinary proposal and retires its receipt while
    /// holding the same append lane across raw and placement publication.
    pub fn commit_accounted_transcript_batch(
        &self,
        batch: &TranscriptAppendBatch,
        generation: u64,
    ) -> Result<usize> {
        self.commit_accounted_transcript_batch_inner(batch, generation, None)
    }

    /// Writes a live claim only at its admitted receipt selection. Recovery
    /// without a live selection must use the standalone checked entry point.
    pub fn commit_selected_ordinary_receipt(
        &self,
        batch: &TranscriptAppendBatch,
        generation: u64,
        selection: &super::OrdinaryReceiptSelection,
    ) -> Result<usize> {
        self.commit_accounted_transcript_batch_inner(batch, generation, Some(selection))
    }

    /// Verifies an already retired live receipt without entering append or
    /// recovery. A live receipt is not proof, even if some rows are present.
    pub fn verify_retired_ordinary_receipt(
        &self,
        batch: &TranscriptAppendBatch,
        generation: u64,
        selection: &super::OrdinaryReceiptSelection,
    ) -> Result<()> {
        let receipt = AppendReceipt::from_batch(batch, generation)?;
        self.verify_retired_ordinary_receipt_inner(batch, &receipt, selection, true)
    }

    fn verify_retired_ordinary_receipt_inner(
        &self,
        batch: &TranscriptAppendBatch,
        receipt: &AppendReceipt,
        selection: &super::OrdinaryReceiptSelection,
        bounded: bool,
    ) -> Result<()> {
        if !selection
            .admitted
            .settled
            .load(std::sync::atomic::Ordering::Acquire)
        {
            return Err(TranscriptStoreError::conflict(
                "original transcript receipt was not retired",
            ));
        }
        self.check_retired_ordinary_receipt(selection, receipt)?;
        let lease = if bounded {
            self.try_acquire_conversation_lock_without_recovery(batch.conversation_id())?
        } else {
            self.acquire_conversation_lock_without_recovery(batch.conversation_id())?
        };
        let verify = || {
            self.check_retired_ordinary_receipt(selection, receipt)?;
            self.check_acquired_conversation_lock(batch.conversation_id(), &lease)
        };
        verify()?;
        // Ordinary commit callers retain their established settlement contract.
        // Only detached reuse verification must avoid all accounting writes.
        if !bounded {
            self.verify_missing_append_receipt(batch)?;
            return verify();
        }
        let conversation = batch.conversation_id();
        let directory = self.root.join(conversation);
        crate::row_origins::check_ordinary_placement_destination(&directory)?;
        let path = directory.join("row-origins.sqlite3");
        use rustix::fs::{Mode, OFlags};
        let file = File::from(
            rustix::fs::open(
                &path,
                OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
                Mode::empty(),
            )
            .map_err(std::io::Error::from)?,
        );
        let placement = PlacementSelection { path, file };
        placement.check()?;
        use rusqlite::OpenFlags;
        let connection = Connection::open_with_flags(
            &placement.path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )?;
        placement.check()?;
        Self::validate_placement_schema(&connection)?;
        let (count, exact) = self.inspect_receipt_overlap_locked(conversation, batch.entries())?;
        if !exact
            || batch
                .entries()
                .last()
                .is_some_and(|row| row.sequence > count)
        {
            return Err(TranscriptStoreError::conflict(
                "retired transcript receipt does not match the committed archive",
            ));
        }
        self.verify_ordinary_accounting_on_connection(batch, &connection)?;
        placement.check()?;
        verify()
    }

    fn commit_accounted_transcript_batch_inner(
        &self,
        batch: &TranscriptAppendBatch,
        generation: u64,
        selection: Option<&super::OrdinaryReceiptSelection>,
    ) -> Result<usize> {
        let prepare = |error: TranscriptStoreError| error.at_ordinary_append_stage(Stage::Prepare);
        if batch.row_accounting().is_none() {
            return Err(prepare(TranscriptStoreError::invalid_args(
                "ordinary append is missing its occurrence proposal",
            )));
        }
        let receipt = AppendReceipt::from_batch(batch, generation).map_err(prepare)?;
        if let Some(selection) = selection
            && selection
                .admitted
                .settled
                .load(std::sync::atomic::Ordering::Acquire)
        {
            self.verify_retired_ordinary_receipt_inner(batch, &receipt, selection, false)
                .map_err(|error| error.at_ordinary_append_stage(Stage::ReceiptSettlement))?;
            return Ok(0);
        }
        let check_selection = || {
            if let Some(selection) = selection {
                self.check_ordinary_receipt_selection(selection, &receipt)?;
            }
            Ok(())
        };
        let (lease, recovered_history) = self.acquire_ordinary_transcript_lock(
            batch.conversation_id(),
            selection.map(|_| &check_selection as &dyn Fn() -> Result<()>),
        )?;
        self.commit_accounted_locked(batch, receipt, &lease, selection, recovered_history)
    }

    /// A custody worker already owns the conversation lock. Use the ordinary
    /// receipt, raw reconciliation and placement protocol without relocking.
    pub(crate) fn commit_custody_prefix_locked(
        &self,
        batch: &TranscriptAppendBatch,
        lease: &File,
    ) -> Result<()> {
        let generation = batch
            .entries()
            .first()
            .ok_or_else(|| TranscriptStoreError::invalid_args("empty custody prefix segment"))?
            .sequence;
        let receipt = AppendReceipt::from_batch(batch, generation)?;
        self.commit_accounted_locked(batch, receipt, lease, None, false)
            .map(drop)
    }

    pub(super) fn commit_accounted_locked(
        &self,
        batch: &TranscriptAppendBatch,
        receipt: AppendReceipt,
        lease: &File,
        selection: Option<&super::OrdinaryReceiptSelection>,
        recovered_history: bool,
    ) -> Result<usize> {
        let recovered =
            |error: TranscriptStoreError| error.after_prior_history_recovery(recovered_history);
        let mut admitted = match selection {
            Some(selection) => {
                self.retain_selected_ordinary_receipt_locked(batch, &receipt, lease, selection)
            }
            None => self.accept_prepared_transcript_receipt_locked(batch, &receipt, lease, true),
        }
        .map_err(|error| recovered(error.at_ordinary_append_stage(Stage::ReceiptAdmission)))?;
        let extension = admitted.extension.take();
        let (bytes, source) = self
            .reconcile_ordinary_accounting_locked(batch, lease, extension, &receipt, || {
                self.check_append_receipt_root(&admitted.root)?;
                if let Some(selection) = selection {
                    self.check_ordinary_receipt_selection(selection, &receipt)?;
                }
                Ok(())
            })
            .map_err(recovered)?;
        self.settle_append_receipt_in_directory(
            batch,
            &receipt,
            lease,
            Some(&source),
            &admitted.directory,
            Some(&admitted),
        )
        .map_err(|error| recovered(error.at_ordinary_append_stage(Stage::ReceiptSettlement)))?;
        if let Some(selection) = selection {
            selection
                .admitted
                .settled
                .store(true, std::sync::atomic::Ordering::Release);
        }
        Ok(bytes)
    }

    /// Repairs this conversation's unfinished ordinary or typed-initial accounting before
    /// canonical replay. Complete original accounting wholly inside a
    /// validated typed cut needs no replay repair; leave those receipts with the
    /// actual ordinary settlement owner rather than derive ACK from that cut.
    /// A typed initial receipt reconciles its exact original root before source
    /// selection. No new candidate, native action or unrelated archive is
    /// published. An unsafe partial source remains a local explicit error.
    /// Returns true when recovery could have changed the checked archive image.
    pub fn recover_accounted_appends_for_replay_locked(
        &self,
        cid: &str,
        lease: &File,
    ) -> Result<bool> {
        let mut receipts = self.read_locked_append_receipts(&[cid])?;
        let pending = self.preflight_sealed_suffix(
            cid,
            receipts
                .iter()
                .map(|(_, r, rows)| (r.suffix_owner(), rows.as_slice())),
        )?;
        if !receipts.iter().any(|(_, receipt, _)| {
            receipt.row_accounting.is_some() || receipt.initial_replay_epoch.is_some()
        }) {
            return Ok(false);
        }
        let claimed = ordinary_receipt_claims(&receipts)?;
        let mut already_complete = pending.is_none()
            && receipts
                .iter()
                .all(|(_, receipt, _)| receipt.row_accounting.is_some());
        for (_, receipt, _) in &receipts {
            if receipt.row_accounting.is_some() {
                let batch = receipt.batch()?;
                self.ordinary_accounting_state_locked(&batch)?;
                if pending.is_none() {
                    already_complete &=
                        self.replay_cut_covers_complete_accounting_locked(&batch)?;
                }
            }
        }
        if already_complete {
            // Every retained claim was preflighted. The cut permits model I/O
            // omission, not physical receipt settlement or a synthetic ACK.
            // Actual off-actor settlement still validates exact archive bytes.
            return Ok(false);
        }
        self.check_verified_receipt_placements_locked(cid, &receipts, pending.is_some())?;
        let committed_count = if let Some((count, _, _)) = &pending {
            *count
        } else {
            match self.inspect_claimed_transcript_rows_locked(cid, |sequence| {
                claimed.get(&(cid, sequence)).copied()
            }) {
                Ok((count, true)) => count,
                Ok((_, false)) => {
                    return Err(TranscriptStoreError::conflict(
                        "replay recovery receipt conflicts with durable source",
                    ));
                }
                Err(error) if error.kind() == crate::TranscriptStoreErrorKind::NotFound => 0,
                Err(error) => return Err(error),
            }
        };
        // Preflight every typed initial claim before changing rows or roots.
        // These helpers share this held lease; global preflight would reacquire
        // it and deadlock. Only the exact retained receipt owns partial writes.
        self.check_receipt_origin_chain_locked(
            cid,
            committed_count,
            pending.is_some(),
            &receipts,
            |_| true,
        )?;
        for (_, receipt, _) in &receipts {
            if receipt.initial_replay_epoch.is_some() {
                self.check_initial_projection_admission_locked(
                    &receipt.batch()?,
                    &receipts,
                    committed_count,
                )?;
            }
        }
        receipts.sort_by_key(|(_, receipt, _)| {
            (
                pending
                    .as_ref()
                    .is_some_and(|(_, id, _)| receipt.suffix_owner() != *id),
                receipt.first_sequence,
                receipt.generation,
            )
        });
        for (_, receipt, _) in receipts {
            if receipt.initial_replay_epoch.is_some() {
                let batch = receipt.batch()?;
                self.reconcile_initial_projection_locked(&batch, lease)?;
                self.settle_prepared_transcript_receipt_locked(&batch, &receipt, lease, None)?;
            } else if receipt.row_accounting.is_some() {
                let batch = receipt.batch()?;
                let extension = match self.warm_overlap(cid, batch.entries(), true)? {
                    Some((_, true, extension)) => extension,
                    Some(_) => {
                        return Err(TranscriptStoreError::conflict("replay overlap changed"));
                    }
                    None => None,
                };
                let (_, source) = self.reconcile_ordinary_accounting_locked(
                    &batch,
                    lease,
                    extension,
                    &receipt,
                    || Ok(()),
                )?;
                self.settle_prepared_transcript_receipt_locked(
                    &batch,
                    &receipt,
                    lease,
                    Some(&source),
                )?;
            }
        }
        Ok(true)
    }
}
