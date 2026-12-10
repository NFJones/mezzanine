//! Ordinary daemon startup isolates refused transcript owners before hydration.
//!
//! No failed conversation is installed, repaired, acknowledged or deleted. The
//! original complete active checkpoint is backed up before later checkpoints can
//! replace its bindings. Qualified native restoration uses strict recovery and
//! never enters this fallback. A user shell may start a fresh conversation;
//! explicit resume of the refused source still performs ordinary integrity checks.

use super::*;

impl RuntimeSessionService {
    /// Prepares independently recoverable ordinary bindings and emits explicit
    /// diagnostics for withheld source. Persistent children of withheld parents
    /// are withheld too, without creating replacement parent/native ownership.
    pub(super) fn prepare_startup_transcript_restore(
        &mut self,
        store: &AgentTranscriptStore,
        records: Vec<AgentSessionMetadata>,
        check_required_raw: bool,
        catalog_refusals: std::collections::BTreeMap<
            String,
            mez_transcript_store::TranscriptStoreError,
        >,
    ) -> Result<Vec<AgentSessionMetadata>> {
        let mut required = std::collections::BTreeMap::<&str, u64>::new();
        if check_required_raw {
            for record in &records {
                if record.transcript_entries > 0
                    && runtime_pane_by_id(&self.session, &record.pane_id).is_ok()
                {
                    let count = required.entry(&record.conversation_id).or_default();
                    *count = (*count).max(record.transcript_entries);
                }
            }
        }
        let mut failures =
            store.recover_append_receipts_for_startup(&required, catalog_refusals)?;
        for record in &records {
            if store.startup_refusal_is_retained(&record.conversation_id)? {
                failures
                    .entry(record.conversation_id.clone())
                    .or_insert_with(|| {
                        MezError::conflict(
                            "conversation startup recovery was refused; repair the saved source and clear its startup refusal before resuming",
                        )
                        .into_transcript_store_error()
                    });
            }
            if check_required_raw
                && !failures.contains_key(&record.conversation_id)
                && runtime_pane_by_id(&self.session, &record.pane_id).is_ok()
                && store.startup_has_unterminated_presentation_tail(&record.conversation_id)?
            {
                failures.insert(
                    record.conversation_id.clone(),
                    mez_transcript_store::TranscriptStoreError::invalid_state(
                        "presentation tail has an unterminated row",
                    ),
                );
            }
        }
        if failures.is_empty() {
            return Ok(records);
        }
        loop {
            let before = failures.len();
            for record in &records {
                if failures.contains_key(&record.conversation_id)
                    || !record.persistent_subagent_owned
                {
                    continue;
                }
                if let Some(parent) =
                    store.persistent_subagent_parent_conversation(&record.conversation_id)?
                    && failures.contains_key(&parent)
                {
                    failures.insert(
                        record.conversation_id.clone(),
                        MezError::conflict("persistent parent transcript recovery was refused")
                            .into_transcript_store_error(),
                    );
                }
            }
            if failures.len() == before {
                break;
            }
        }
        let backup = if records
            .iter()
            .any(|record| failures.contains_key(&record.conversation_id))
        {
            Some(store.preserve_refused_startup_metadata(self.session.id.as_str(), &records)?)
        } else {
            None
        };
        for conversation in failures.keys() {
            store.retain_startup_refusal(conversation)?;
        }
        for (conversation, error) in &failures {
            let notice = format!(
                "agent: conversation {conversation} was not restored: {error}; saved history and append receipts retained; start a new conversation or repair the saved source before resuming"
            );
            self.append_runtime_diagnostic_event(
                serde_json::json!({
                    "kind": "transcript_startup_recovery_refused",
                    "conversation_id": conversation,
                    "detail": notice,
                    "metadata_backup": backup.as_ref().map(|path| path.display().to_string()),
                })
                .to_string(),
            )?;
            let pane = records
                .iter()
                .find(|record| &record.conversation_id == conversation)
                .map(|record| record.pane_id.clone())
                .filter(|pane| runtime_pane_by_id(&self.session, pane).is_ok())
                .or_else(|| self.active_pane_id().ok());
            if let Some(pane) = pane {
                self.append_agent_status_text_to_terminal_buffer(&pane, &notice)?;
            }
        }
        Ok(records
            .into_iter()
            .filter(|record| !failures.contains_key(&record.conversation_id))
            .collect())
    }
}
