//! Ordinary daemon startup isolates refused transcript owners before hydration.
//!
//! An exact recorded presentation append can settle before ordinary hydration.
//! Refused conversations are not installed or acknowledged; the complete active
//! checkpoint is backed up before later checkpoints can replace its bindings.
//! Qualified native restoration never enters this fallback. A user shell may
//! start a fresh conversation; explicit resume still checks saved-source integrity.

use super::*;
use mez_transcript_store::TranscriptStoreError;
use std::collections::{BTreeMap, BTreeSet, VecDeque};

impl RuntimeSessionService {
    /// Prepares independently recoverable ordinary bindings and emits explicit
    /// diagnostics for withheld source. Persistent children of withheld parents
    /// are withheld too, without creating replacement parent/native ownership.
    pub(super) fn prepare_startup_transcript_restore(
        &mut self,
        store: &AgentTranscriptStore,
        records: Vec<AgentSessionMetadata>,
        check_required_raw: bool,
        catalog_refusals: BTreeMap<String, TranscriptStoreError>,
    ) -> Result<Vec<AgentSessionMetadata>> {
        let mut required = BTreeMap::<&str, u64>::new();
        for record in &records {
            if runtime_pane_by_id(&self.session, &record.pane_id).is_ok()
                && (check_required_raw
                    || store
                        .revalidated_startup_frontier(&record.conversation_id)?
                        .is_some())
            {
                let count = required.entry(&record.conversation_id).or_default();
                *count = (*count).max(record.transcript_entries);
            }
        }
        let mut failures = store.recover_scoped_append_receipts_for_startup(
            self.session.id.as_str(),
            &required,
            catalog_refusals,
        )?;
        for record in &records {
            if store.startup_refusal_is_retained(&record.conversation_id)? {
                failures
                    .entry(record.conversation_id.clone())
                    .or_insert_with(|| {
                        MezError::conflict(
                            "conversation startup recovery was refused; use checked session-catalog revalidation after repairing the saved source",
                        )
                        .into_transcript_store_error()
                    });
            }
        }
        let eligible = if check_required_raw {
            Some(self.prepare_startup_presentation(store, &records, &mut failures)?)
        } else {
            // Preserve the existing non-Initial refusal path without enabling
            // presentation repair there.
            Self::propagate_startup_refusals(store, &records, &mut failures)?;
            None
        };
        let backup = if records
            .iter()
            .any(|record| failures.contains_key(&record.conversation_id))
        {
            let refused = records
                .iter()
                .map(|record| record.conversation_id.as_str())
                .filter(|id| failures.contains_key(*id))
                .collect();
            Some(store.preserve_refused_startup_metadata(
                self.session.id.as_str(),
                &records,
                &refused,
            )?)
        } else {
            None
        };
        for conversation in failures.keys() {
            store.retain_startup_refusal(conversation)?;
        }
        for (conversation, error) in &failures {
            let notice = format!(
                "agent: conversation {conversation} was not restored: {error}; saved history and append receipts retained; repair and revalidate the saved source or use /new"
            );
            self.append_runtime_diagnostic_event(
                serde_json::json!({
                    "kind": "transcript_startup_recovery_refused",
                    "conversation_id": conversation,
                    "mezzanine_session_id": self.session.id.as_str(),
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
            .filter(|record| {
                !failures.contains_key(&record.conversation_id)
                    && eligible
                        .as_ref()
                        .is_none_or(|eligible| eligible.contains(&record.conversation_id))
            })
            .collect())
    }

    /// Evaluate parents before their children, independent of checkpoint order.
    /// Only eligible live bindings can mutate presentation evidence. Keep the
    /// full graph so a refusal can still flow through a missing pane.
    fn prepare_startup_presentation(
        &self,
        store: &AgentTranscriptStore,
        records: &[AgentSessionMetadata],
        failures: &mut BTreeMap<String, TranscriptStoreError>,
    ) -> Result<BTreeSet<String>> {
        let mut subjects = BTreeMap::<&str, (bool, bool)>::new();
        let mut live_bindings = BTreeSet::new();
        for record in records {
            let (live, owned) = subjects.entry(&record.conversation_id).or_default();
            if runtime_pane_by_id(&self.session, &record.pane_id).is_ok() {
                *live = true;
                live_bindings.insert((record.conversation_id.as_str(), record.pane_id.as_str()));
            }
            *owned |= record.persistent_subagent_owned;
        }
        let mut parents = BTreeMap::new();
        let mut children = BTreeMap::<&str, Vec<&str>>::new();
        let mut ready = VecDeque::new();
        for (&conversation, &(_, owned)) in &subjects {
            if owned
                && !failures.contains_key(conversation)
                && let Some(parent) = store.persistent_subagent_parent_conversation(conversation)?
            {
                if let Some((&parent, _)) = subjects.get_key_value(parent.as_str()) {
                    children.entry(parent).or_default().push(conversation);
                } else {
                    ready.push_back(conversation);
                }
                parents.insert(conversation, parent);
            } else {
                ready.push_back(conversation);
            }
        }
        let mut order = Vec::with_capacity(subjects.len());
        while let Some(conversation) = ready.pop_front() {
            order.push(conversation);
            if let Some(dependents) = children.remove(conversation) {
                ready.extend(dependents);
            }
        }
        if order.len() != subjects.len() {
            return Err(MezError::invalid_state(
                "persistent startup ownership contains a cycle",
            ));
        }
        let mut eligible = BTreeSet::new();
        for conversation in order {
            if failures.contains_key(conversation) {
                continue;
            }
            let parent = parents.get(conversation).map(String::as_str);
            if parent.is_some_and(|parent| failures.contains_key(parent)) {
                failures.insert(conversation.to_owned(), Self::startup_parent_refusal());
                continue;
            }
            let (live, owned) = subjects[conversation];
            if !live {
                continue;
            }
            if owned {
                let Some(parent) = parent.filter(|parent| eligible.contains(parent)) else {
                    continue;
                };
                // Hydration requires the original parent agent and conversation,
                // not just another live pane carrying the same conversation.
                let Some(lineage) = store.conversation_subagent_lineage(conversation)? else {
                    continue;
                };
                if !lineage
                    .parent_agent_id
                    .strip_prefix("agent-")
                    .is_some_and(|pane| live_bindings.contains(&(parent, pane)))
                {
                    continue;
                }
            }
            let failure = if let Some(error) =
                store.recover_pending_presentation_append_for_startup(conversation)?
            {
                Some(error)
            } else if store.startup_has_unterminated_presentation_tail(conversation)? {
                Some(TranscriptStoreError::invalid_state(
                    "presentation tail has an unterminated row",
                ))
            } else {
                None
            };
            if let Some(error) = failure {
                failures.insert(conversation.to_owned(), error);
            } else {
                eligible.insert(conversation);
            }
        }
        Ok(eligible.into_iter().map(str::to_owned).collect())
    }

    fn startup_parent_refusal() -> TranscriptStoreError {
        TranscriptStoreError::conflict("persistent parent transcript recovery was refused")
    }

    fn propagate_startup_refusals(
        store: &AgentTranscriptStore,
        records: &[AgentSessionMetadata],
        failures: &mut BTreeMap<String, TranscriptStoreError>,
    ) -> Result<()> {
        while !failures.is_empty() {
            let before = failures.len();
            for record in records {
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
                        Self::startup_parent_refusal(),
                    );
                }
            }
            if failures.len() == before {
                break;
            }
        }
        Ok(())
    }
}
