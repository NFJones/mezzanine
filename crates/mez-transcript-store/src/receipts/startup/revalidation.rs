//! Explicit, offline revalidation of one refused ordinary conversation.
//!
//! The original refusal owns its checkpoint. Neither a caller-selected backup
//! nor an absent marker is proof of repair. Keep the source obligation under
//! the same conversation lock through validation and atomic publication.

use super::*;
use crate::active_metadata::read_private_recovery_snapshot;

const STATE_LIMIT: u64 = 4096;
const RECEIPT_INVENTORY_BYTES: u64 = 128 * 1024 * 1024;
const RECEIPT_INVENTORY_COUNT: usize = 1024;

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct RefusalState {
    session: String,
    conversation: String,
    digest: String,
    required: u64,
    pub(super) verified: bool,
    ambiguous: bool,
    prefix: Option<VerifiedPrefix>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct VerifiedPrefix {
    through: u64,
    raw: [u8; 32],
    placement: [u8; 32],
    bind_namespace: bool,
}

impl RefusalState {
    /// Decodes only the bounded journal for this subject. An empty old hold
    /// still vetoes adoption but does not identify an original checkpoint.
    fn decode(conversation: &str, bytes: &[u8]) -> Result<Option<Self>> {
        if bytes.is_empty() {
            return Ok(None);
        }
        let state: Self = serde_json::from_slice(bytes)
            .map_err(|_| TranscriptStoreError::invalid_state("malformed startup refusal state"))?;
        if state.conversation != conversation {
            return Err(TranscriptStoreError::conflict(
                "startup refusal subject changed",
            ));
        }
        Ok(Some(state))
    }
}

impl AgentTranscriptStore {
    /// Captures the actual refused binding beside its already-synced backup.
    /// The caller owns the conversation and the original session checkpoint.
    pub(crate) fn bind_startup_refusal_locked(
        &self,
        session: &str,
        conversation: &str,
        digest: &str,
        records: &[mez_agent::transcript::AgentSessionMetadata],
        ordinary: bool,
    ) -> Result<()> {
        let path = self
            .prepare_startup_recovery_directory(OBLIGATION_DIRECTORY)?
            .join(conversation);
        let mut sources = records
            .iter()
            .filter(|row| row.conversation_id == conversation);
        let source = sources.next().ok_or_else(|| {
            TranscriptStoreError::invalid_state(
                "refused conversation is absent from its checkpoint",
            )
        })?;
        let ambiguous = !ordinary || source.persistent_subagent_owned || sources.next().is_some();
        let required = source.transcript_entries;
        let previous = self.read_startup_refusal(conversation)?;
        match previous {
            Some(Some(mut previous)) => {
                if previous.verified && !ambiguous {
                    previous.session = session.to_owned();
                    previous.digest = digest.to_owned();
                } else {
                    previous.ambiguous |=
                        ambiguous || previous.session != session || previous.digest != digest;
                }
                previous.required = previous.required.max(required);
                previous.verified = false;
                return self.write_startup_refusal_state(&path, &previous);
            }
            Some(None) => return Ok(()), // A legacy marker does not identify an owner.
            None => (),
        }
        self.write_startup_refusal_state(
            &path,
            &RefusalState {
                session: session.to_owned(),
                conversation: conversation.to_owned(),
                digest: digest.to_owned(),
                required,
                verified: false,
                ambiguous,
                prefix: None,
            },
        )?;
        self.ensure_startup_refusal_marker_locked(conversation)
    }

    /// Reads a verified frontier, without treating it as archive authority.
    /// Resume must still qualify the selected history under its source lease.
    pub(super) fn retain_bound_startup_refusal_locked(&self, conversation: &str) -> Result<()> {
        if let Some(mut state) = self.read_startup_refusal(conversation)?.flatten()
            && state.verified
        {
            state.verified = false;
            self.write_startup_refusal_state(
                &self.root.join(OBLIGATION_DIRECTORY).join(conversation),
                &state,
            )?;
        }
        Ok(())
    }

    /// Returns the saved minimum of an explicitly verified refusal.
    pub fn revalidated_startup_frontier(&self, conversation: &str) -> Result<Option<u64>> {
        Ok(self
            .read_startup_refusal(conversation)?
            .flatten()
            .filter(|state| state.verified)
            .map(|state| state.required))
    }

    /// Rechecks a verified archive under the caller's conversation lease.
    pub(crate) fn check_revalidated_startup_prefix_locked(&self, conversation: &str) -> Result<()> {
        if let Some(state) = self.read_startup_refusal(conversation)?.flatten()
            && state.verified
        {
            self.check_bound_startup_prefix_locked(conversation, &state, false, |_| None)?;
        }
        Ok(())
    }

    /// Checks only the committed rows consumed beyond a validated typed cut.
    /// The original full-field images remain required even if RAW is sealed.
    pub(crate) fn check_revalidated_typed_read_locked(
        &self,
        conversation: &str,
        cut: u64,
        tail: &[mez_agent::TranscriptEntry],
    ) -> Result<()> {
        let Some(state) = self
            .read_startup_refusal(conversation)?
            .flatten()
            .filter(|s| s.verified)
        else {
            return Ok(());
        };
        let committed = tail.last().map_or(cut, |row| row.sequence);
        let Some(prefix) = state
            .prefix
            .filter(|p| (state.required..=committed).contains(&p.through))
        else {
            return Err(TranscriptStoreError::conflict(
                "revalidated archive no longer meets its saved checkpoint frontier; repair the original source or use /new",
            ));
        };
        let verified = &tail[..tail.partition_point(|row| row.sequence <= prefix.through)];
        if self
            .indexed_row_origins_locked(conversation, verified)?
            .is_none()
        {
            return Err(TranscriptStoreError::conflict(
                "required verified startup tail image is missing",
            ));
        }
        Ok(())
    }

    /// Materializes only the verified portion of a publication's committed
    /// tail after the caller has checked the full bound proof under its lease.
    pub(crate) fn capture_verified_tail_for_publication_locked(
        &self,
        conversation: &str,
        cut: u64,
        tail: &[mez_agent::TranscriptEntry],
    ) -> Result<()> {
        if let Some(prefix) = self
            .read_startup_refusal(conversation)?
            .flatten()
            .filter(|state| state.verified)
            .and_then(|state| state.prefix)
            && prefix.through > cut
        {
            let verified = &tail[..tail.partition_point(|row| row.sequence <= prefix.through)];
            if verified.last().map(|row| row.sequence) != Some(prefix.through) {
                return Err(TranscriptStoreError::conflict(
                    "publication lost the verified startup tail",
                ));
            }
            self.capture_verified_tail_images_locked(conversation, verified)?;
        }
        Ok(())
    }

    /// Before replay reconciles retained accounting, require it to preserve
    /// every effective occurrence already bound by the verified prefix.
    pub(in crate::receipts) fn check_verified_receipt_placements_locked(
        &self,
        conversation: &str,
        receipts: &[ordinary_accounting::StoredReceipt],
        interrupted: bool,
    ) -> Result<()> {
        if let Some(state) = self.read_startup_refusal(conversation)?.flatten()
            && state.verified
        {
            self.check_bound_startup_prefix_locked(
                conversation,
                &state,
                interrupted,
                |sequence| {
                    receipts.iter().find_map(|(_, receipt, _)| {
                        receipt
                            .row_accounting
                            .as_ref()?
                            .origins()
                            .get(&sequence)
                            .copied()
                    })
                },
            )?;
        }
        Ok(())
    }

    /// Settles a verified conversation's interrupted writer under the model
    /// reader's lease. Other histories retain their original recovery path.
    pub(crate) fn recover_revalidated_interrupted_prefix_locked(
        &self,
        conversation: &str,
        lease: &fs::File,
    ) -> Result<bool> {
        if let Some(state) = self.read_startup_refusal(conversation)?.flatten()
            && state.verified
        {
            self.check_revalidation_presentation_locked(conversation)?;
            self.revalidate_startup_source_locked(conversation, state.required, lease, &state)?;
            return Ok(true);
        }
        Ok(false)
    }

    /// Rechecks original bytes and placement, not discovery metadata.
    fn check_bound_startup_prefix_locked(
        &self,
        conversation: &str,
        state: &RefusalState,
        interrupted: bool,
        proposed_origin: impl Fn(u64) -> Option<mez_agent::ContextBlockOccurrenceId>,
    ) -> Result<()> {
        let Some(prefix) = &state.prefix else {
            return Err(TranscriptStoreError::conflict(
                "verified startup prefix is missing",
            ));
        };
        let (actual, count) =
            self.checked_revalidation_prefix_locked(conversation, prefix.through, interrupted)?;
        let (placement, _) = self.revalidation_placement_digest_locked(
            conversation,
            prefix.through,
            prefix.bind_namespace,
            interrupted,
            proposed_origin,
        )?;
        if (state.verified && prefix.through < state.required)
            || actual != prefix.raw
            || placement != prefix.placement
        {
            return Err(TranscriptStoreError::conflict(
                "verified startup archive prefix changed; repair the original source or use /new",
            ));
        }
        if let Some((snapshot, _)) =
            self.inspect_replay_epoch_during_recovery_locked(conversation, interrupted)?
        {
            self.check_bound_replay_tail_locked(
                conversation,
                &snapshot,
                prefix.through,
                interrupted,
            )?;
        }
        self.check_revalidation_origins_locked(conversation, count, interrupted, |_| true)
    }

    /// Existing verified rows cannot be edited outside their original proof.
    pub(crate) fn require_unverified_edit_locked(&self, id: &str, sequence: u64) -> Result<()> {
        if self
            .read_startup_refusal(id)?
            .flatten()
            .and_then(|state| state.prefix)
            .is_some_and(|prefix| sequence <= prefix.through)
        {
            return Err(TranscriptStoreError::conflict(
                "cannot edit the verified startup prefix in place; keep the original conversation intact",
            ));
        }
        Ok(())
    }

    /// Resequencing replaces the origin namespace even if only a later row is removed.
    pub(crate) fn require_unverified_resequence_locked(&self, id: &str) -> Result<()> {
        if self
            .read_startup_refusal(id)?
            .flatten()
            .is_some_and(|state| state.prefix.is_some())
        {
            return Err(TranscriptStoreError::conflict(
                "cannot resequence verified startup history in place; keep the original conversation intact",
            ));
        }
        Ok(())
    }

    /// Distinguishes absence, legacy protection and an exact bound state.
    pub(super) fn read_startup_refusal(
        &self,
        conversation: &str,
    ) -> Result<Option<Option<RefusalState>>> {
        validate_conversation_id(conversation)?;
        let marker = self.root.join(REFUSAL_DIRECTORY);
        let has_marker = Self::check_startup_refusal_directory(&marker)?
            && read_private_recovery_snapshot(&marker.join(conversation), false, STATE_LIMIT)?
                .is_some();
        let directory = self.root.join(OBLIGATION_DIRECTORY);
        if Self::check_startup_refusal_directory(&directory)?
            && let Some(bytes) =
                read_private_recovery_snapshot(&directory.join(conversation), false, STATE_LIMIT)?
        {
            return Ok(Some(RefusalState::decode(conversation, &bytes)?));
        }
        Ok(has_marker.then_some(None))
    }

    /// Stages a complete bounded state before the single publication rename.
    fn write_startup_refusal_state(&self, path: &Path, state: &RefusalState) -> Result<()> {
        let bytes = serde_json::to_vec(state).map_err(|_| {
            TranscriptStoreError::invalid_state("cannot encode startup refusal state")
        })?;
        if bytes.len() as u64 > STATE_LIMIT {
            return Err(TranscriptStoreError::invalid_args(
                "startup refusal identity exceeds its size bound",
            ));
        }
        self.publish_startup_refusal_state(path, &bytes)
    }

    /// Checks the original ordinary checkpoint and settles only its exact
    /// retained append inventory. Success enables normal checked resume; it
    /// does not restore pane bindings or acknowledge any runtime work.
    pub fn revalidate_refused_conversation(
        &self,
        session: &str,
        conversation: &str,
        digest: &str,
    ) -> Result<u64> {
        validate_conversation_id(conversation)?;
        let lease = self.acquire_startup_revalidation_lock(conversation)?;
        let _checkpoint = self.lock_agent_session_metadata(session)?;
        let mut state = self
            .read_startup_refusal(conversation)?
            .flatten()
            .ok_or_else(|| {
                TranscriptStoreError::conflict(
                    "no exact bound startup refusal; the original refusal owner cannot be proved",
                )
            })?;
        if state.ambiguous {
            return Err(TranscriptStoreError::conflict(
                "multiple or non-ordinary checkpoint claims prevent revalidation",
            ));
        }
        if state.session != session || state.digest != digest {
            return Err(TranscriptStoreError::conflict(
                "session or checkpoint digest does not own this startup refusal",
            ));
        }
        let checkpoint_minimum =
            self.check_startup_revalidation_checkpoint(session, conversation, digest)?;
        let required = state.required;
        if checkpoint_minimum > required {
            return Err(TranscriptStoreError::conflict(
                "original startup refusal frontier changed",
            ));
        }
        if self.fork_target_recovery_artifacts_exist(conversation)?
            || crate::archive::archived_payloads_exist(self, conversation)?
            || self.conversation_subagent_lineage(conversation)?.is_some()
        {
            return Err(TranscriptStoreError::conflict(
                "deleted or dependent history is not eligible for ordinary revalidation",
            ));
        }
        self.check_revalidation_presentation_locked(conversation)?;
        let settled =
            self.revalidate_startup_source_locked(conversation, required, &lease, &state)?;
        self.publish_verified_startup_prefix_locked(conversation, &mut state, settled)?;
        self.settle_verified_legacy_receipts_locked(conversation, settled, &lease)?;
        Ok(required)
    }

    /// Binds the checked frontier before a row-only receipt can be retired.
    /// Preserve the original checkpoint identity and its required minimum.
    fn publish_verified_startup_prefix_locked(
        &self,
        conversation: &str,
        state: &mut RefusalState,
        settled: u64,
    ) -> Result<()> {
        if let Some((snapshot, _)) =
            self.inspect_replay_epoch_during_recovery_locked(conversation, false)?
        {
            self.capture_revalidated_replay_tail_locked(conversation, &snapshot, settled)?;
        }
        let (placement, bind_namespace) =
            self.revalidation_placement_digest_locked(conversation, settled, false, false, |_| {
                None
            })?;
        state.prefix = Some(VerifiedPrefix {
            through: settled,
            raw: self
                .checked_revalidation_prefix_locked(conversation, settled, false)?
                .0,
            placement,
            bind_namespace,
        });
        self.ensure_startup_refusal_marker_locked(conversation)?;
        state.verified = true;
        self.write_startup_refusal_state(
            &self.root.join(OBLIGATION_DIRECTORY).join(conversation),
            state,
        )
    }

    /// Uses the same committed-tail proof as model replay without writing a
    /// typed marker or inspecting any history covered by the checked cut.
    pub(super) fn check_verified_typed_startup_tail_locked(&self, id: &str) -> Result<()> {
        if self.revalidated_startup_frontier(id)?.is_some()
            && let Some((snapshot, _)) =
                self.inspect_replay_epoch_during_recovery_locked(id, false)?
        {
            self.check_revalidated_replay_tail_locked(id, &snapshot)?;
        }
        Ok(())
    }

    /// A legacy receipt may be the only independent image of its rows until
    /// the verified prefix is durable. Only then may exact settlement retire it.
    fn settle_verified_legacy_receipts_locked(
        &self,
        id: &str,
        through: u64,
        lease: &fs::File,
    ) -> Result<()> {
        let mut prefix_synced = false;
        for (_, receipt, rows) in self.read_revalidation_receipts_locked(id)? {
            if receipt.custody_plan().is_none()
                && !receipt.has_initial_authority()
                && receipt.row_accounting.is_none()
                && rows.last().is_some_and(|row| row.sequence <= through)
            {
                if !prefix_synced {
                    self.check_verified_typed_startup_tail_locked(id)?;
                    // A previous rename can be visible after its directory
                    // sync failed. Close that durability gap before unlinking.
                    fs::File::open(self.root.join(OBLIGATION_DIRECTORY))?.sync_all()?;
                    prefix_synced = true;
                }
                self.settle_prepared_transcript_receipt_locked(
                    &receipt.batch()?,
                    &receipt,
                    lease,
                    None,
                )?;
            }
        }
        Ok(())
    }

    /// Settles a previously verified archive under the scoped startup lease.
    pub(super) fn replay_revalidated_startup_receipts_locked(
        &self,
        id: &str,
        minimum: u64,
        lease: &fs::File,
    ) -> Result<()> {
        self.require_no_startup_refusal(id)?;
        let mut state = self.read_startup_refusal(id)?.flatten().ok_or_else(|| {
            TranscriptStoreError::conflict("startup verification disappeared before receipt replay")
        })?;
        // Startup qualifies and recovers presentation separately, in live
        // parent-before-child order. A pending display append is not a RAW veto.
        let settled =
            self.revalidate_startup_source_locked(id, minimum.max(state.required), lease, &state)?;
        let through = state.prefix.as_ref().map_or(0, |prefix| prefix.through);
        if settled > through
            && self
                .read_revalidation_receipts_locked(id)?
                .iter()
                .any(|(_, receipt, rows)| {
                    receipt.row_accounting.is_none()
                        && rows.last().is_some_and(|row| row.sequence > through)
                })
        {
            self.publish_verified_startup_prefix_locked(id, &mut state, settled)?;
        }
        self.settle_verified_legacy_receipts_locked(id, settled, lease)?;
        self.check_verified_typed_startup_tail_locked(id)
    }

    /// Preflights the complete selected receipt inventory before any write.
    /// Initial projection and custody owners require their own recovery paths.
    fn revalidate_startup_source_locked(
        &self,
        id: &str,
        required: u64,
        lease: &fs::File,
        state: &RefusalState,
    ) -> Result<u64> {
        self.check_ordinary_transcript_destination(id)?;
        self.check_replay_compatibility_locked(id)?;
        match fs::symlink_metadata(self.root.join(id).join(".raw-content-edit.json")) {
            Ok(_) => {
                return Err(TranscriptStoreError::conflict(
                    "resolve the original raw edit before revalidation",
                ));
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => (),
            Err(error) => return Err(error.into()),
        }
        let mut receipts = self.read_revalidation_receipts_locked(id)?;
        if receipts.iter().any(|(_, receipt, _)| {
            receipt.custody_plan().is_some() || receipt.has_initial_authority()
        }) {
            return Err(TranscriptStoreError::conflict(
                "startup revalidation cannot settle custody or initial projection authority",
            ));
        }
        let claims = ordinary_accounting::ordinary_receipt_claims(&receipts)?;
        for (_, receipt, _) in &receipts {
            self.ordinary_accounting_state_locked(&receipt.batch()?)?;
        }
        let (committed, frontier, pending, published) =
            self.checked_append_frontier_locked(id, &receipts, &claims)?;
        let verified_through = state.prefix.as_ref().map_or(0, |prefix| prefix.through);
        if state.prefix.is_some() {
            self.check_bound_startup_prefix_locked(id, state, pending.is_some(), |sequence| {
                receipts.iter().find_map(|(_, receipt, _)| {
                    receipt
                        .row_accounting
                        .as_ref()?
                        .origins()
                        .get(&sequence)
                        .copied()
                })
            })?;
        }
        if frontier < required {
            return Err(TranscriptStoreError::invalid_state(format!(
                "checked archive and receipts reach {frontier}, below the required frontier {required}"
            )));
        }
        self.check_receipt_origin_chain_locked(
            id,
            committed,
            pending.is_some(),
            &receipts,
            |seq| seq <= verified_through || claims.contains_key(&(id, seq)),
        )?;
        self.check_startup_revalidation_replay_locked(id, committed, pending.is_some())?;
        if receipts.iter().flat_map(|(_, _, rows)| rows).any(|row| {
            row.role == mez_agent::TranscriptRole::System
                && row.content.starts_with(crate::compaction_handoff::MARKER)
        }) {
            return Err(TranscriptStoreError::conflict(
                "terminal compaction handoff receipt requires its original recovery path",
            ));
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
        let repairable = receipts.first().is_some_and(|(_, first, _)| {
            first.row_accounting.is_some()
                && (first.first_sequence <= committed
                    || pending
                        .as_ref()
                        .is_some_and(|owner| first.suffix_owner() == *owner))
        });
        self.check_summary_for_startup_retry_locked(id, published, repairable)?;
        for (_, receipt, rows) in &receipts {
            let batch = receipt.batch()?;
            if batch.row_accounting().is_some() {
                self.commit_accounted_locked(
                    &batch,
                    AppendReceipt::from_batch(&batch, receipt.generation)?,
                    lease,
                    None,
                    false,
                )?;
            } else {
                self.append_conversation_rows_locked(id, &rows.iter().collect::<Vec<_>>(), lease)?;
            }
            #[cfg(any(test, feature = "test-support"))]
            self.check_active_metadata_fault(7)?;
        }
        let (settled, _, _, _) =
            self.checked_append_frontier_locked(id, &[], &Default::default())?;
        if settled < required || settled != frontier {
            return Err(TranscriptStoreError::conflict(
                "settled archive did not preserve the checked frontier",
            ));
        }
        // Unaccounted legacy receipts may be the only proof of these bytes.
        // Keep them as original evidence; normal startup can settle them once
        // the refusal is released. Never manufacture row origins from them.
        self.check_recovery_summary_frontier_locked(id, settled)?;
        self.check_revalidation_origins_locked(id, settled, false, |seq| {
            seq <= verified_through
                || receipts.iter().any(|(_, receipt, rows)| {
                    receipt.row_accounting.is_none()
                        && rows.first().zip(rows.last()).is_some_and(|(first, last)| {
                            (first.sequence..=last.sequence).contains(&seq)
                        })
                })
        })?;
        self.check_startup_revalidation_replay_locked(id, settled, false)?;
        self.check_acquired_conversation_lock(id, lease)?;
        Ok(settled)
    }

    /// Qualifies the shared routing namespace, then bounds and reads only the
    /// exact subject's original files through the selected receipt directory.
    fn read_revalidation_receipts_locked(
        &self,
        id: &str,
    ) -> Result<Vec<ordinary_accounting::StoredReceipt>> {
        let (directory, paths) = self.append_receipt_inventory(Some(id), None)?;
        if self.has_custody_staging_in_inventory(id, None, &paths, directory.as_ref())? {
            return Err(TranscriptStoreError::conflict(
                "startup revalidation cannot settle pending native custody staging",
            ));
        }
        let mut selected = Vec::new();
        let mut bytes = 0u64;
        for path in paths {
            if receipt_conversation_id(&path)? != Some(id) {
                continue;
            }
            let file = open_selected_receipt(&path, directory.as_ref())?;
            let metadata = file.metadata()?;
            if metadata.nlink() != 1
                || metadata.uid() != rustix::process::geteuid().as_raw()
                || metadata.mode() & 0o077 != 0
            {
                return Err(TranscriptStoreError::conflict(
                    "revalidation receipt is not an owned private single-link file",
                ));
            }
            bytes = bytes.saturating_add(metadata.len());
            if bytes > RECEIPT_INVENTORY_BYTES || selected.len() == RECEIPT_INVENTORY_COUNT {
                return Err(TranscriptStoreError::invalid_state(
                    "startup revalidation receipt inventory exceeds its size bound",
                ));
            }
            selected.push(path);
        }
        let receipts = self.read_selected_append_receipts(&[id], selected, directory.as_ref())?;
        if let Some(directory) = directory {
            check_receipt_directory_selection(&self.append_receipt_directory(), &directory)?;
        }
        Ok(receipts)
    }

    /// Checks typed payloads or legacy authority and its committed RAW boundary
    /// without promoting any metadata or interpreting a receipt as authority.
    fn check_startup_revalidation_replay_locked(
        &self,
        id: &str,
        committed: u64,
        interrupted: bool,
    ) -> Result<()> {
        let prefix = match self.inspect_replay_epoch_during_recovery_locked(id, interrupted)? {
            Some((snapshot, _)) => snapshot.covered_archive_frontier(),
            None => {
                let mut epoch = if interrupted {
                    let mut rows = Vec::new();
                    let count = Self::visit_validated_transcript(
                        id,
                        self.revalidation_committed_reader(id)?,
                        |row| rows.push(row),
                    )?;
                    if count != committed {
                        return Err(TranscriptStoreError::conflict(
                            "authenticated committed cut changed",
                        ));
                    }
                    let epoch = self.read_compaction_epoch_over_rows(id, Some(&rows))?;
                    self.validate_terminal_handoff_rows(id, &rows, Some(epoch.as_ref()))?;
                    epoch
                } else {
                    self.validate_terminal_compaction_handoffs_locked(id)?;
                    self.read_compaction_epoch_unmigrated(id)?
                };
                if let Some(epoch) = &mut epoch
                    && epoch.version == 3
                {
                    epoch.restore_summary_records()?;
                }
                epoch.map_or(0, |epoch| epoch.through_sequence)
            }
        };
        if prefix > committed {
            return Err(TranscriptStoreError::conflict(
                "compaction boundary exceeds the checked committed archive",
            ));
        }
        Ok(())
    }
}
