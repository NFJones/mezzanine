//! Control, diagnostics, process, terminal, permission, approval, and memory stores.

#[cfg(test)]
use super::ControlIdempotencyCache;
use super::{
    AuditActor, AuditRecord, BlockedApprovalQueue, BlockedApprovalRequest, EventKind,
    MEZ_ENV_FIELD_SEPARATOR, MemoryRecord, MessageService, MezError, PermissionPolicy, Result,
    RuntimeSessionService, SessionApprovalStore, SessionMemoryStore, current_unix_seconds,
    json_escape,
};
use mez_agent::permissions::{
    DEFAULT_COMMAND_SHELL_CLASSIFICATION, exact_command_sha256, normalize_exact_command_text,
};

impl RuntimeSessionService {
    #[cfg(test)]
    pub(crate) fn retains_in_flight_static_presentation_for_tests(
        &self,
        attempt: u64,
        row: &crate::storage::transcript::AgentPresentationEntry,
        path: &std::path::Path,
    ) -> bool {
        self.persistence
            .retains_in_flight_static_presentation_for_tests(attempt, row, path)
    }

    #[cfg(test)]
    pub(crate) fn failed_static_presentation_rows_for_tests(
        &self,
    ) -> impl Iterator<
        Item = (
            &crate::storage::transcript::AgentPresentationEntry,
            &std::path::Path,
            crate::runtime::PresentationAppendFailureStage,
        ),
    > {
        self.persistence.failed_static_presentation_rows_for_tests()
    }

    #[cfg(test)]
    pub(crate) fn failed_static_presentation_index_for_tests(
        &self,
        attempt: u64,
    ) -> Option<&mez_transcript_store::store::PendingPresentationIndex> {
        self.persistence
            .failed_static_presentation_index_for_tests(attempt)
    }

    #[cfg(test)]
    pub(crate) fn failed_static_presentation_batches_for_tests(
        &self,
    ) -> impl Iterator<Item = (u64, Option<&[u64]>)> {
        self.persistence
            .failed_static_presentation_batches_for_tests()
    }

    /// Queues one duplicate-suppressed active saved-session retention pass.
    pub(crate) fn queue_saved_session_retention_operation(
        &mut self,
        now_unix_seconds: u64,
        schedule_next: bool,
    ) -> Result<crate::runtime::RuntimeTransition> {
        let Some(store) = self.persistence.cloned_transcript_store() else {
            return Ok(crate::runtime::RuntimeTransition::default());
        };
        let protected_conversation_ids = self
            .agent_shell_store()
            .sessions()
            .filter(|session| !session.ephemeral)
            .map(|session| session.session_id.clone())
            .chain(
                self.persistence
                    .retained_presentation_conversations(&store)
                    .map(str::to_owned),
            )
            .collect();
        let queued = self.persistence.queue_saved_session_retention(
            crate::runtime::RuntimeSideEffect::PersistSavedSessionRetention {
                store,
                now_unix_seconds,
                protected_conversation_ids,
                schedule_next,
            },
        )?;
        Ok(crate::runtime::RuntimeTransition {
            applied: queued,
            side_effects: Vec::new(),
        })
    }

    /// Includes custody acquired since scheduling, before retention leaves the actor.
    /// Preserve the original exclusions and match the store captured in the effect.
    pub(crate) fn refresh_retention_presentation_protection(
        &self,
        effect: &mut crate::runtime::RuntimeSideEffect,
    ) {
        if let crate::runtime::RuntimeSideEffect::PersistSavedSessionRetention {
            store,
            protected_conversation_ids,
            ..
        } = effect
        {
            protected_conversation_ids.extend(
                self.persistence
                    .retained_presentation_conversations(store)
                    .map(str::to_owned),
            );
            protected_conversation_ids.extend(self.reuse_quarantined_conversations().cloned());
        }
    }

    /// Plans one saved-session archive lifecycle operation for the persistence worker.
    #[allow(
        dead_code,
        reason = "archive operation planning is consumed by the dependent resume browser work"
    )]
    pub(crate) fn queue_session_archive_operation(
        &mut self,
        conversation_id: &str,
        operation: crate::runtime::SessionArchiveOperation,
    ) -> Result<crate::runtime::RuntimeTransition> {
        mez_agent::transcript::validate_conversation_id(conversation_id)?;
        if self
            .reuse_quarantined_conversations()
            .any(|name| name.eq_ignore_ascii_case(conversation_id))
        {
            return Err(MezError::conflict(
                "original reuse history is quarantined; start a fresh conversation",
            ));
        }
        if matches!(
            operation,
            crate::runtime::SessionArchiveOperation::Archive { .. }
        ) && self
            .agent_shell_store()
            .sessions()
            .any(|session| !session.ephemeral && session.session_id == conversation_id)
        {
            return Err(MezError::conflict(
                "cannot archive a conversation bound to a live durable pane",
            ));
        }
        let store = self.persistence.cloned_transcript_store().ok_or_else(|| {
            MezError::invalid_state("session archival requires transcript storage")
        })?;
        let queued = self.persistence.queue_session_archive(
            crate::runtime::RuntimeSideEffect::PersistSessionArchive {
                store,
                conversation_id: conversation_id.to_string(),
                operation,
            },
        )?;
        Ok(crate::runtime::RuntimeTransition {
            applied: queued,
            side_effects: Vec::new(),
        })
    }

    /// Runs the control idempotency operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    #[cfg(test)]
    pub fn control_idempotency(&self) -> &ControlIdempotencyCache {
        self.control.idempotency()
    }

    /// Appends a runtime diagnostic event for async worker status that has
    /// re-entered the single-owner actor path.
    pub(crate) fn append_runtime_diagnostic_event(&mut self, payload: String) -> Result<()> {
        self.append_lifecycle_event(EventKind::Diagnostic, payload)
    }

    /// Applies one persistence-worker completion through the transport-neutral transition contract.
    pub(crate) fn apply_persistence_transition(
        &mut self,
        event: crate::runtime::PersistenceEvent,
    ) -> Result<crate::runtime::RuntimeTransition> {
        self.apply_persistence_transition_from_store(event, None, None, false)
    }

    /// A physical ordinary callback carries the store of the actor-authenticated
    /// writer claim. Its failure history carries prior RAW uncertainty and the
    /// first authenticated cause. Unqualified events use the compatibility path.
    pub(crate) fn apply_persistence_transition_from_store(
        &mut self,
        event: crate::runtime::PersistenceEvent,
        transcript_store: Option<&crate::storage::transcript::AgentTranscriptStore>,
        observed_write_failure: Option<(bool, MezError)>,
        defer_retained_trust_wake: bool,
    ) -> Result<crate::runtime::RuntimeTransition> {
        let completed_transcript = match &event {
            crate::runtime::PersistenceEvent::TranscriptCompleted {
                conversation_id,
                first_sequence,
                batch: entries,
                path,
                ..
            } => Some((
                conversation_id.clone(),
                *first_sequence,
                path.clone(),
                entries.clone(),
            )),
            _ => None,
        };
        let completed_initial = match &event {
            crate::runtime::PersistenceEvent::InitialTranscriptCompleted { batch, path } => {
                Some((batch.clone(), path.clone()))
            }
            _ => None,
        };
        let mut schedule_next_retention = false;
        let mut queued_retention_rerun = false;
        let mut queued_metadata_retry = false;
        let mut redispatch_presentation_resizes = false;
        let mut render_overlay = true;
        let mut retained_archive_refusal = false;
        let payload = match event {
            crate::runtime::PersistenceEvent::ReplayEpochCompleted { completion } => {
                return self.apply_replay_epoch_completion(completion);
            }
            crate::runtime::PersistenceEvent::ProjectRuleWriteObserved { receipt } => {
                let state = match self.observe_search_pane_denial_rule(&receipt) {
                    Ok(true) => "accepted",
                    Ok(false) => "unchanged_or_unowned",
                    Err(_) => "failed",
                };
                serde_json::json!({"worker":"async-persistence", "target":"tracked-project-rule", "state":state}).to_string()
            }
            crate::runtime::PersistenceEvent::AuditAppendObserved { receipt } => {
                use crate::security::audit::AuditAppendStatus;
                let denial = self.observe_search_pane_denial_audit(&receipt);
                let filesystem = self.observe_native_filesystem_audit(&receipt);
                let state = match denial.and_then(|denial| filesystem.map(|fs| denial || fs)) {
                    Ok(true) => "accepted",
                    Ok(false) => "unchanged_or_unowned",
                    Err(_) => "failed",
                };
                if !defer_retained_trust_wake
                    || !matches!(receipt.status(), AuditAppendStatus::Accepted)
                {
                    self.observe_retained_steering_trust_audit(&receipt)?;
                }
                // The physical failure is evidence in its own right. A Stop
                // can retire the prompt's wake claim, not its audit result.
                if receipt.worker_joined()
                    && let AuditAppendStatus::ReturnedFailure(error)
                    | AuditAppendStatus::Failed(error) = receipt.status()
                {
                    serde_json::json!({
                        "worker": "async-persistence",
                        "target": crate::runtime::PersistenceTarget::AuditLog.as_str(),
                        "path": receipt.destination().to_string_lossy(),
                        "state": "failed",
                        "error": error.message(),
                    })
                    .to_string()
                } else {
                    serde_json::json!({"worker":"async-persistence", "target":"tracked-audit", "state":state}).to_string()
                }
            }

            crate::runtime::PersistenceEvent::TranscriptCompleted {
                conversation_id,
                first_sequence,
                batch: entries,
                path,
                bytes,
            } => {
                if !self.persistence.owns_transcript_write_from_store(
                    &conversation_id,
                    first_sequence,
                    &path,
                    &entries,
                    transcript_store,
                ) {
                    return Ok(crate::runtime::RuntimeTransition::default());
                }
                serde_json::json!({
                    "worker": "async-persistence",
                    "target": "transcript",
                    "conversation_id": conversation_id,
                    "path": path.to_string_lossy(),
                    "state": "completed",
                    "bytes": bytes,
                })
                .to_string()
            }
            crate::runtime::PersistenceEvent::TranscriptFailed {
                conversation_id,
                first_sequence,
                batch: entries,
                path,
                error,
                evidence,
                retryable,
            } => {
                if !self.persistence.owns_transcript_write_from_store(
                    &conversation_id,
                    first_sequence,
                    &path,
                    &entries,
                    transcript_store,
                ) {
                    return Ok(crate::runtime::RuntimeTransition::default());
                }
                // A failed append may already have committed a prefix. Retain
                // the worker-owned rows for checked logical replay; only a
                // verified completion can retire their visibility.
                let prior_raw_possible = observed_write_failure.as_ref().map(|(prior, _)| *prior);
                if !retryable {
                    if let Some(store) = transcript_store
                        && let Some((prior_raw_possible, cause)) = observed_write_failure
                    {
                        let overlap = evidence == Some(crate::runtime::TranscriptWriteFailureEvidence::VerifiedReceiptOverlapMismatch);
                        retained_archive_refusal = self
                            .retain_native_filesystem_archive_write_failure(
                                store,
                                &path,
                                &entries,
                                cause,
                                overlap && !prior_raw_possible,
                            );
                    }
                    self.persistence.fail_terminal_bookkeeping_append(
                        &path,
                        &entries,
                        transcript_store,
                        &error,
                    );
                }
                self.persistence
                    .invalidate_transcript_admission_at_path(&path, &conversation_id);
                serde_json::json!({
                    "worker": "async-persistence",
                    "target": "transcript",
                    "conversation_id": conversation_id,
                    "first_sequence": first_sequence,
                    "path": path.to_string_lossy(),
                    "state": "failed",
                    "error": error,
                    "write_evidence": evidence.map(|evidence| format!("{evidence:?}")),
                    "prior_raw_possible": prior_raw_possible,
                    "retryable": retryable,
                })
                .to_string()
            }
            crate::runtime::PersistenceEvent::InitialTranscriptCompleted { batch, path } => {
                if !self
                    .persistence
                    .owns_initial_transcript_write_at_path(&batch, &path)
                {
                    return Ok(crate::runtime::RuntimeTransition::default());
                }
                serde_json::json!({"worker":"async-persistence","target":"initial-transcript","conversation_id":batch.conversation_id(),"path":path.to_string_lossy(),"state":"completed","raw_entries":batch.entries().len()}).to_string()
            }
            crate::runtime::PersistenceEvent::InitialTranscriptFailed {
                batch,
                path,
                error,
                retryable,
            } => {
                if !self
                    .persistence
                    .owns_initial_transcript_write_at_path(&batch, &path)
                {
                    return Ok(crate::runtime::RuntimeTransition::default());
                }
                self.persistence
                    .invalidate_transcript_admission_at_path(&path, batch.conversation_id());
                serde_json::json!({"worker":"async-persistence","target":"initial-transcript","conversation_id":batch.conversation_id(),"path":path.to_string_lossy(),"state":"failed","error":error,"retryable":retryable}).to_string()
            }
            crate::runtime::PersistenceEvent::ExternalSourceRenewalCompleted { work } => {
                let completed = self.complete_external_source_renewal(&work);
                match completed {
                    Some(true) => self.persistence.clear_token_usage_health_error(),
                    Some(false) => self.persistence.record_token_usage_write_gap(),
                    None => {}
                }
                serde_json::json!({ "worker":"async-persistence", "target":"token-usage",
                    "state":match completed { Some(true) => "completed", Some(false) => "failed", None => "discarded" },
                    "operation":work.operation_name() }).to_string()
            }
            crate::runtime::PersistenceEvent::Completed {
                target,
                path,
                bytes,
            } => {
                if target == crate::runtime::PersistenceTarget::TokenUsage {
                    self.persistence.clear_token_usage_health_error();
                }
                serde_json::json!({
                    "worker": "async-persistence",
                    "target": target.as_str(),
                    "path": path.to_string_lossy(),
                    "state": "completed",
                    "bytes": bytes,
                })
                .to_string()
            }
            crate::runtime::PersistenceEvent::Failed {
                target,
                path,
                error,
            } => {
                if target == crate::runtime::PersistenceTarget::PanePipe {
                    let _ =
                        self.stop_file_pane_pipes_for_path(path.as_path(), "persistence-failed")?;
                }
                if target == crate::runtime::PersistenceTarget::TokenUsage {
                    self.persistence.record_token_usage_write_gap();
                }
                serde_json::json!({
                    "worker": "async-persistence",
                    "target": target.as_str(),
                    "path": path.to_string_lossy(),
                    "state": "failed",
                    "error": error,
                })
                .to_string()
            }
            crate::runtime::PersistenceEvent::AgentSessionMetadataCompleted {
                mezzanine_session_id,
                generation,
                path,
                records,
                bytes,
            } => serde_json::json!({
                "worker": "async-persistence",
                "target": "agent_session_metadata",
                "session_id": mezzanine_session_id,
                "generation": generation,
                "path": path.to_string_lossy(),
                "state": "completed",
                "records": records,
                "bytes": bytes,
            })
            .to_string(),
            crate::runtime::PersistenceEvent::AgentSessionMetadataFailed {
                effect,
                path,
                error,
            } => {
                let retry = self.persistence.retry_agent_session_metadata(&effect);
                let retry_queued = retry.is_some();
                if let Some(retry) = retry {
                    self.persistence.queue_transcript(retry);
                    queued_metadata_retry = true;
                }
                serde_json::json!({
                    "worker": "async-persistence",
                    "target": "agent_session_metadata",
                    "path": path.to_string_lossy(),
                    "state": "failed",
                    "retry_queued": retry_queued,
                    "error": error,
                })
                .to_string()
            }
            crate::runtime::PersistenceEvent::SteeringPresentationSettled {
                conversation_id,
                receipt_id,
                generation,
                path,
                success,
            } => {
                if !self.persistence.settle_steering_presentation(
                    &conversation_id,
                    &receipt_id,
                    generation,
                    &path,
                    success,
                ) {
                    return Ok(crate::runtime::RuntimeTransition::default());
                }
                queued_metadata_retry = !success;
                self.presentation
                    .invalidate_agent_presentation_replay_cache(&conversation_id);
                if success
                    && !self
                        .persistence
                        .presentation_reconstruction_pending(&conversation_id)
                {
                    let panes = self
                        .agent_shell_store()
                        .sessions()
                        .filter(|session| {
                            !session.ephemeral && session.session_id == conversation_id
                        })
                        .map(|session| session.pane_id.clone())
                        .collect::<Vec<_>>();
                    for pane in panes {
                        self.presentation
                            .redispatch_pending_agent_presentation_resize(&pane);
                    }
                    redispatch_presentation_resizes = true;
                }
                serde_json::json!({
                    "worker":"async-persistence", "target":"steering-presentation",
                    "conversation_id":conversation_id, "generation":generation,
                    "state":if success { "completed" } else { "failed" },
                })
                .to_string()
            }
            crate::runtime::PersistenceEvent::PresentationCompleted {
                conversation_id,
                path,
                attempts,
                entries,
                bytes,
            } => {
                let Some((conversation_clear, _)) = self.persistence.finish_presentation_write(
                    &conversation_id,
                    &path,
                    &attempts,
                    entries,
                    None,
                    None,
                ) else {
                    return Ok(crate::runtime::RuntimeTransition::default());
                };
                if conversation_clear {
                    self.settle_received_peer_message_presentations(&conversation_id)?;
                    self.presentation
                        .invalidate_agent_presentation_replay_cache(&conversation_id);
                    let pane_ids = self
                        .agent_shell_store()
                        .sessions()
                        .filter(|session| {
                            !session.ephemeral && session.session_id == conversation_id
                        })
                        .map(|session| session.pane_id.clone())
                        .collect::<Vec<_>>();
                    for pane_id in pane_ids {
                        self.presentation
                            .redispatch_pending_agent_presentation_resize(&pane_id);
                    }
                    redispatch_presentation_resizes = true;
                }
                serde_json::json!({
                    "worker": "async-persistence",
                    "target": "transcript",
                    "conversation_id": conversation_id,
                    "path": path.to_string_lossy(),
                    "state": "completed",
                    "entries": entries,
                    "bytes": bytes,
                })
                .to_string()
            }
            crate::runtime::PersistenceEvent::PresentationFailed {
                conversation_id,
                path,
                attempts,
                entries,
                stage,
                evidence,
                error,
            } => {
                let Some((conversation_clear, screen_owners)) =
                    self.persistence.finish_presentation_write(
                        &conversation_id,
                        &path,
                        &attempts,
                        entries,
                        Some(stage),
                        evidence,
                    )
                else {
                    return Ok(crate::runtime::RuntimeTransition::default());
                };
                if !screen_owners.is_empty() {
                    self.mark_ordinary_presentation_write_failed(&conversation_id, &screen_owners);
                }
                if conversation_clear {
                    self.presentation
                        .invalidate_agent_presentation_replay_cache(&conversation_id);
                    let pane_ids = self
                        .agent_shell_store()
                        .sessions()
                        .filter(|session| {
                            !session.ephemeral && session.session_id == conversation_id
                        })
                        .map(|session| session.pane_id.clone())
                        .collect::<Vec<_>>();
                    for pane_id in pane_ids {
                        self.presentation
                            .redispatch_pending_agent_presentation_resize(&pane_id);
                    }
                    redispatch_presentation_resizes = true;
                }
                serde_json::json!({
                    "worker": "async-persistence",
                    "target": "transcript",
                    "conversation_id": conversation_id,
                    "path": path.to_string_lossy(),
                    "state": "failed",
                    "entries": entries,
                    "append_stage": stage.as_str(),
                    "assigned_sequences": stage.assigned_sequences(),
                    "error": error,
                })
                .to_string()
            }
            crate::runtime::PersistenceEvent::SessionArchiveCompleted {
                conversation_id,
                operation,
                bytes,
            } => {
                self.persistence.finish_session_archive(&conversation_id);
                let resume = self
                    .persistence
                    .take_session_archive_resume(&conversation_id);
                self.refresh_saved_session_overlay_after_archive(&conversation_id, None)?;
                if matches!(operation, crate::runtime::SessionArchiveOperation::Restore)
                    && let Some((client_id, pane_id)) = resume
                {
                    let resume_error = if !self.session.is_attached_primary(&client_id) {
                        Some("restore completed, but the requesting primary client detached before resume".to_string())
                    } else {
                        self.execute_agent_shell_resume_command(
                            &pane_id,
                            &format!("/resume {conversation_id}"),
                        )
                        .err()
                        .map(|error| error.message().to_string())
                    };
                    if let Some(error) = resume_error {
                        self.refresh_saved_session_overlay_after_archive(
                            &conversation_id,
                            Some(&error),
                        )?;
                    } else {
                        self.dismiss_primary_display_overlay();
                    }
                }
                self.invalidate_agent_prompt_selector_extra_candidates();
                serde_json::json!({
                    "worker": "async-persistence",
                    "target": "session_archive",
                    "conversation_id": conversation_id,
                    "operation": operation.as_str(),
                    "state": "completed",
                    "bytes": bytes,
                })
                .to_string()
            }
            crate::runtime::PersistenceEvent::SessionArchiveFailed {
                conversation_id,
                operation,
                error,
            } => {
                self.persistence.finish_session_archive(&conversation_id);
                self.persistence
                    .take_session_archive_resume(&conversation_id);
                self.refresh_saved_session_overlay_after_archive(
                    &conversation_id,
                    Some(error.as_str()),
                )?;
                serde_json::json!({
                    "worker": "async-persistence",
                    "target": "session_archive",
                    "conversation_id": conversation_id,
                    "operation": operation.as_str(),
                    "state": "failed",
                    "error": error,
                })
                .to_string()
            }
            crate::runtime::PersistenceEvent::SavedSessionRetentionCompleted {
                report,
                schedule_next,
            } => {
                let rerun = self.persistence.finish_saved_session_retention();
                if !report.deleted_conversation_ids.is_empty() {
                    self.invalidate_agent_prompt_selector_extra_candidates();
                    self.refresh_saved_session_overlay_after_retention()?;
                }
                schedule_next_retention = schedule_next && rerun.is_none();
                if let Some(rerun_schedule_next) = rerun {
                    self.queue_saved_session_retention_operation(
                        current_unix_seconds(),
                        schedule_next || rerun_schedule_next,
                    )?;
                    queued_retention_rerun = true;
                }
                render_overlay = !report.deleted_conversation_ids.is_empty();
                serde_json::json!({
                    "worker": "async-persistence",
                    "target": "saved_session_retention",
                    "state": if report.failures.is_empty() { "completed" } else { "partial" },
                    "deleted": report.deleted_conversation_ids.len(),
                    "failures": report.failures.len(),
                })
                .to_string()
            }
            crate::runtime::PersistenceEvent::SavedSessionRetentionFailed {
                error,
                schedule_next,
            } => {
                let rerun = self.persistence.finish_saved_session_retention();
                schedule_next_retention = schedule_next && rerun.is_none();
                if let Some(rerun_schedule_next) = rerun {
                    self.queue_saved_session_retention_operation(
                        current_unix_seconds(),
                        schedule_next || rerun_schedule_next,
                    )?;
                    queued_retention_rerun = true;
                }
                render_overlay = false;
                serde_json::json!({
                    "worker": "async-persistence",
                    "target": "saved_session_retention",
                    "state": "failed",
                    "error": error,
                })
                .to_string()
            }
            crate::runtime::PersistenceEvent::TranscriptClaim { .. } => {
                return Err(crate::error::MezError::invalid_state(
                    "transcript claim must be fenced by the actor before service settlement",
                ));
            }
        };
        // A completed transcript write is already durable. Diagnostic delivery
        // must not strand its actor-owned receipt when the event log rejects a
        // payload (for example because its configured byte limit is small).
        if completed_transcript.is_some() || completed_initial.is_some() || retained_archive_refusal
        {
            let _ = self.append_runtime_diagnostic_event(payload);
        } else {
            self.append_runtime_diagnostic_event(payload)?;
        }
        if let Some((conversation_id, first_sequence, path, entries)) = completed_transcript
            && self.persistence.settle_transcript_write_from_store(
                &conversation_id,
                first_sequence,
                &path,
                &entries,
                transcript_store,
            )
        {
            self.retire_archived_detached_action_receipts();
        }
        if let Some((batch, path)) = completed_initial {
            self.persistence
                .settle_initial_transcript_write_at_path(&batch, &path);
        }
        let mut transition = self.runtime_transition_with_render(
            true,
            render_overlay.then_some(crate::runtime::RenderInvalidationReason::Overlay),
        );
        if schedule_next_retention {
            transition
                .side_effects
                .push(saved_session_retention_schedule_effect(
                    current_unix_seconds(),
                ));
        }
        if queued_retention_rerun {
            transition
                .side_effects
                .extend(self.drain_transcript_persistence_transition().side_effects);
        }
        if queued_metadata_retry {
            transition
                .side_effects
                .extend(self.drain_transcript_persistence_transition().side_effects);
        }
        if redispatch_presentation_resizes {
            transition.side_effects.extend(
                self.presentation
                    .take_agent_presentation_resize_dispatch_effects(),
            );
        }
        Ok(transition)
    }

    /// Refreshes an open saved-session browser after one archive lifecycle settlement.
    fn refresh_saved_session_overlay_after_archive(
        &mut self,
        conversation_id: &str,
        error: Option<&str>,
    ) -> Result<()> {
        let Some(source) = self.active_saved_session_browser_source() else {
            return Ok(());
        };
        // The settlement status and the row to keep both ride the claim, and the
        // catalog read runs off the actor like every other picker refresh.
        self.begin_record_browser_preserving_claim(
            source,
            error.is_some().then(|| conversation_id.to_string()),
            false,
            error.map(str::to_string),
        )?;
        Ok(())
    }

    /// Refreshes an open active-session browser after retention removes rows.
    ///
    /// The rebuild runs in the overlay refresh lane, so rows retention removed
    /// stay on screen until the rebuilt page installs; selecting one of them in
    /// that window fails its store lookup, and the page self-heals when the
    /// refresh lands.
    fn refresh_saved_session_overlay_after_retention(&mut self) -> Result<()> {
        let Some(source) = self.active_saved_session_browser_source() else {
            return Ok(());
        };
        self.begin_record_browser_preserving_claim(source, None, false, None)?;
        Ok(())
    }

    /// Queues one saved-session page rebuild after a derived title changed.
    ///
    /// The current page anchor and the focused row are preserved, so a title
    /// refresh never moves an operator who is browsing a later page. The rebuild
    /// runs in the overlay refresh lane, because the row read is the same store
    /// walk `/resume` opens with and does not belong inside the actor request.
    pub(crate) fn refresh_saved_session_overlay_after_title_change(&mut self) -> Result<()> {
        self.begin_record_browser_refresh_claim(crate::runtime::SAVED_SESSION_OVERLAY_REFRESH_KEY);
        Ok(())
    }

    /// Runs the message service operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    pub fn message_service(&self) -> &MessageService {
        self.control.message_service()
    }

    /// Runs the message service mut operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    pub fn message_service_mut(&mut self) -> &mut MessageService {
        self.control.message_service_mut()
    }

    /// Runs the record pane transcript ref operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    pub fn record_pane_transcript_ref(
        &mut self,
        pane_id: impl Into<String>,
        transcript_ref: impl Into<String>,
    ) -> Result<()> {
        let pane_id = pane_id.into();
        let transcript_ref = transcript_ref.into();
        if self.find_pane_descriptor(&pane_id).is_none() {
            return Err(MezError::new(
                crate::error::MezErrorKind::NotFound,
                "pane not found for transcript reference",
            ));
        }
        if transcript_ref.trim().is_empty() {
            return Err(MezError::invalid_args(
                "pane transcript reference must not be empty",
            ));
        }
        if transcript_ref.contains(MEZ_ENV_FIELD_SEPARATOR) {
            return Err(MezError::invalid_args(
                "pane transcript reference contains reserved separator",
            ));
        }
        self.persistence
            .record_pane_transcript_ref(pane_id, transcript_ref);
        Ok(())
    }

    /// Runs the permission policy operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    pub fn permission_policy(&self) -> &PermissionPolicy {
        self.integration.permission_policy()
    }

    /// Returns the complete configured authorization and confinement state.
    pub(crate) fn configured_permissions(&self) -> &crate::runtime::config::ConfiguredPermissions {
        self.integration.configured_permissions()
    }

    /// Runs the permission policy mut operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    pub fn permission_policy_mut(&mut self) -> &mut PermissionPolicy {
        self.integration.permission_policy_mut()
    }

    /// Sets or clears the preset override explicitly owned by one pane.
    pub(crate) fn set_pane_permission_preset_override(
        &mut self,
        pane_id: &str,
        value: Option<mez_agent::PermissionPreset>,
    ) {
        self.integration
            .set_pane_permission_preset_override(pane_id, value);
    }

    /// Sets or clears the approval-policy override explicitly owned by one pane.
    pub(crate) fn set_pane_approval_policy_override(
        &mut self,
        pane_id: &str,
        value: Option<mez_agent::ApprovalPolicy>,
    ) {
        self.integration
            .set_pane_approval_policy_override(pane_id, value);
    }

    /// Applies an explicit user-selected approval-bypass state.
    ///
    /// # Parameters
    /// - `active`: Whether approval bypass should be active after the change.
    pub fn set_live_approval_bypass_override(&mut self, active: bool) {
        self.integration
            .set_live_approval_bypass_override(Some(active));
        self.integration
            .permission_policy_mut()
            .set_approval_bypass(active);
    }

    /// Runs the blocked approvals operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    pub fn blocked_approvals(&self) -> &BlockedApprovalQueue {
        self.integration.blocked_approvals()
    }

    /// Runs the session approvals operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    pub fn session_approvals(&self) -> &SessionApprovalStore {
        self.integration.session_approvals()
    }

    /// Runs the session approvals mut operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    #[cfg(test)]
    #[allow(
        dead_code,
        reason = "test-only adapter retained for focused boundary coverage"
    )]
    pub fn session_approvals_mut(&mut self) -> &mut SessionApprovalStore {
        self.integration.session_approvals_mut()
    }

    /// Runs the queue blocked approval operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    pub fn queue_blocked_approval(&mut self, request: BlockedApprovalRequest) -> Result<String> {
        let binding = self
            .agent_effective_working_directory(&request.pane_id)
            .map(|working_directory| {
                (
                    crate::security::project::discover_project_root(&working_directory),
                    working_directory,
                    exact_command_sha256(
                        DEFAULT_COMMAND_SHELL_CLASSIFICATION,
                        &normalize_exact_command_text(&request.action_summary, false),
                    ),
                )
            });
        let approval_id = self
            .integration
            .blocked_approvals_mut()
            .create_at(request, current_unix_seconds())?;
        if let Some((project_root, working_directory, command_sha256)) = binding {
            self.control.insert_approval_binding(
                approval_id.clone(),
                project_root,
                working_directory,
                command_sha256,
            );
        }
        let approval = self
            .integration
            .blocked_approvals()
            .get(&approval_id)
            .cloned()
            .ok_or_else(|| MezError::invalid_state("blocked approval was not retained"))?;
        self.append_blocked_approval_prompt_audit(&approval)?;
        self.append_primary_lifecycle_event(
            EventKind::ApprovalChanged,
            format!(
                r#"{{"approval_id":"{}","state":"pending"}}"#,
                json_escape(&approval_id)
            ),
        )?;
        Ok(approval_id)
    }

    /// Runs the append blocked approval prompt audit operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    pub(super) fn append_blocked_approval_prompt_audit(
        &mut self,
        approval: &BlockedApprovalRequest,
    ) -> Result<()> {
        let Some(audit_log) = self.persistence.audit_log_mut() else {
            return Ok(());
        };
        let scope = if approval.read_scopes.is_empty() && approval.write_scopes.is_empty() {
            "none".to_string()
        } else {
            format!(
                "read=[{}];write=[{}]",
                approval.read_scopes.join(","),
                approval.write_scopes.join(",")
            )
        };
        let record = AuditRecord::approval_prompt(
            self.session.id.to_string(),
            AuditActor {
                kind: "agent".to_string(),
                id: approval.requesting_agent_id.clone(),
            },
            approval.id.clone(),
            approval.requesting_agent_id.clone(),
            approval.action_kind.clone(),
            scope,
            "prompted",
        );
        let _ = audit_log.append(record)?;
        Ok(())
    }

    /// Runs the session memory operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    #[cfg(test)]
    pub fn session_memory(&self) -> &SessionMemoryStore {
        self.integration.session_memory()
    }

    /// Runs the session memory mut operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    pub fn session_memory_mut(&mut self) -> &mut SessionMemoryStore {
        self.integration.session_memory_mut()
    }

    /// Returns a full snapshot for tests that check session-memory contents.
    #[cfg(test)]
    pub fn memory_records(&self) -> Vec<MemoryRecord> {
        self.integration.session_memory().export()
    }

    /// Runs the upsert session memory operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    pub fn upsert_session_memory(&mut self, record: MemoryRecord) -> Result<()> {
        self.require_live()?;
        self.integration.session_memory_mut().upsert(record)?;
        Ok(())
    }

    /// Runs the delete session memory operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    #[cfg(test)]
    #[allow(
        dead_code,
        reason = "test-only adapter retained for focused boundary coverage"
    )]
    pub fn delete_session_memory(&mut self, id: &str) -> Result<bool> {
        self.require_live()?;
        Ok(self.integration.session_memory_mut().delete(id))
    }
}

/// Builds the next daily active saved-session retention timer effect.
fn saved_session_retention_schedule_effect(
    now_unix_seconds: u64,
) -> crate::runtime::RuntimeSideEffect {
    const RETENTION_INTERVAL_SECONDS: u64 = 24 * 60 * 60;
    let delay_ms = RETENTION_INTERVAL_SECONDS.saturating_mul(1_000);
    crate::runtime::RuntimeSideEffect::ScheduleTimer {
        key: crate::runtime::RuntimeTimerKey::new(
            crate::runtime::RuntimeTimerKind::SavedSessionRetention,
            "saved-sessions",
            now_unix_seconds
                .saturating_mul(1_000)
                .saturating_add(delay_ms),
        ),
        delay_ms,
    }
}

#[cfg(test)]
mod transcript_settlement_tests {
    use mez_agent::transcript::{TranscriptEntry, TranscriptRole};

    /// An uncertain worker failure keeps the exact batch available for checked
    /// replay; only its matching successful settlement removes those rows.
    #[test]
    fn failed_transcript_event_preserves_uncertain_rows() {
        let mut service = crate::test_support::runtime::RuntimeServiceFixture::new().build();
        let root = std::env::temp_dir().join(format!(
            "mez-uncertain-transcript-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let store = crate::storage::transcript::AgentTranscriptStore::new(root.clone());
        let path = store.transcript_path("uncertain-write").unwrap();
        let row = TranscriptEntry {
            conversation_id: "uncertain-write".to_string(),
            sequence: 1,
            created_at_unix_seconds: 1,
            role: TranscriptRole::User,
            turn_id: "turn-1".to_string(),
            agent_id: "agent-%1".to_string(),
            pane_id: "%1".to_string(),
            content: "accepted text".to_string(),
        };
        let batch =
            crate::storage::transcript::TranscriptAppendBatch::owned_rows(vec![row.clone()])
                .unwrap();
        service.persistence.queue_transcript(
            crate::runtime::RuntimeSideEffect::PersistTranscriptEntries {
                store,
                path: path.clone(),
                batch: batch.clone(),
            },
        );
        service.persistence.take_transcript_effects();
        service
            .apply_persistence_transition(crate::runtime::PersistenceEvent::TranscriptFailed {
                conversation_id: row.conversation_id.clone(),
                first_sequence: 1,
                batch: batch.clone(),
                path: path.clone(),
                error: "uncertain write".to_string(),
                evidence: None,
                retryable: true,
            })
            .unwrap();
        assert_eq!(
            service
                .persistence
                .pending_transcript_entries("uncertain-write"),
            vec![row.clone()]
        );
        service
            .apply_persistence_transition(crate::runtime::PersistenceEvent::TranscriptCompleted {
                conversation_id: row.conversation_id.clone(),
                first_sequence: 1,
                batch: batch.clone(),
                path,
                bytes: 1,
            })
            .unwrap();
        assert!(
            service
                .persistence
                .pending_transcript_entries("uncertain-write")
                .is_empty()
        );
        let _ = std::fs::remove_dir_all(root);
    }

    /// A completion naming a different destination cannot retire this
    /// service-owned batch, even if its conversation and rows are identical.
    #[test]
    fn transcript_completion_rejects_wrong_destination() {
        let mut service = crate::test_support::runtime::RuntimeServiceFixture::new().build();
        let root = std::env::temp_dir().join(format!(
            "mez-transcript-wrong-destination-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let store = crate::storage::transcript::AgentTranscriptStore::new(root.clone());
        let row = TranscriptEntry {
            conversation_id: "wrong-destination".to_string(),
            sequence: 1,
            created_at_unix_seconds: 1,
            role: TranscriptRole::User,
            turn_id: "turn-1".to_string(),
            agent_id: "agent-%1".to_string(),
            pane_id: "%1".to_string(),
            content: "accepted".to_string(),
        };
        let path = store.transcript_path(&row.conversation_id).unwrap();
        service.persistence.queue_transcript(
            crate::runtime::RuntimeSideEffect::PersistTranscriptEntries {
                store,
                path: path.clone(),
                batch: crate::storage::transcript::TranscriptAppendBatch::owned_rows(vec![
                    row.clone(),
                ])
                .unwrap(),
            },
        );
        service.persistence.take_transcript_effects();
        let failure = service
            .apply_persistence_transition(crate::runtime::PersistenceEvent::TranscriptFailed {
                conversation_id: row.conversation_id.clone(),
                first_sequence: row.sequence,
                batch: crate::storage::transcript::TranscriptAppendBatch::owned_rows(vec![
                    row.clone(),
                ])
                .unwrap(),
                path: path.with_extension("wrong"),
                error: "foreign destination".to_string(),
                evidence: None,
                retryable: false,
            })
            .unwrap();
        assert!(!failure.applied);
        let transition = service
            .apply_persistence_transition(crate::runtime::PersistenceEvent::TranscriptCompleted {
                conversation_id: row.conversation_id.clone(),
                first_sequence: row.sequence,
                batch: crate::storage::transcript::TranscriptAppendBatch::owned_rows(vec![
                    row.clone(),
                ])
                .unwrap(),
                path: path.with_extension("wrong"),
                bytes: 1,
            })
            .unwrap();
        assert!(!transition.applied);
        assert_eq!(
            service
                .persistence
                .pending_transcript_entries(&row.conversation_id),
            vec![row]
        );
        let _ = std::fs::remove_dir_all(root);
    }

    /// A duplicate completion must not claim that an unowned transcript write
    /// was settled after its exact batch has already left the in-flight view.
    #[test]
    fn duplicate_transcript_completion_reports_ignored_settlement() {
        let mut service = crate::test_support::runtime::RuntimeServiceFixture::new().build();
        let row = TranscriptEntry {
            conversation_id: "duplicate-write".to_string(),
            sequence: 1,
            created_at_unix_seconds: 1,
            role: TranscriptRole::User,
            turn_id: "turn-1".to_string(),
            agent_id: "agent-%1".to_string(),
            pane_id: "%1".to_string(),
            content: "accepted text".to_string(),
        };
        let transition = service
            .apply_persistence_transition(crate::runtime::PersistenceEvent::TranscriptCompleted {
                conversation_id: row.conversation_id.clone(),
                first_sequence: row.sequence,
                batch: crate::storage::transcript::TranscriptAppendBatch::owned_rows(vec![row])
                    .unwrap(),
                path: std::path::PathBuf::from("/tmp/unowned-transcript"),
                bytes: 1,
            })
            .unwrap();
        assert!(
            !transition.applied,
            "unowned completion must not settle a write"
        );
    }

    /// Oversized diagnostics cannot prevent a durable completion from retiring
    /// its exact logical rows; a duplicate receipt remains ignored afterward.
    #[test]
    fn transcript_completion_survives_diagnostic_limit() {
        let mut service = crate::test_support::runtime::RuntimeServiceFixture::new()
            .max_payload_bytes(128)
            .build();
        let store = crate::storage::transcript::AgentTranscriptStore::new(
            std::env::temp_dir().join(format!("mez-transcript-diagnostic-{}", std::process::id())),
        );
        let row = TranscriptEntry {
            conversation_id: "diagnostic-limit".to_string(),
            sequence: 1,
            created_at_unix_seconds: 1,
            role: TranscriptRole::User,
            turn_id: "turn-1".to_string(),
            agent_id: "agent-%1".to_string(),
            pane_id: "%1".to_string(),
            content: "accepted text".to_string(),
        };
        let path = store.transcript_path(&row.conversation_id).unwrap();
        let batch =
            crate::storage::transcript::TranscriptAppendBatch::owned_rows(vec![row.clone()])
                .unwrap();
        service.persistence.queue_transcript(
            crate::runtime::RuntimeSideEffect::PersistTranscriptEntries {
                store,
                path: path.clone(),
                batch: batch.clone(),
            },
        );
        service.persistence.take_transcript_effects();
        let completed = crate::runtime::PersistenceEvent::TranscriptCompleted {
            conversation_id: row.conversation_id.clone(),
            first_sequence: row.sequence,
            batch: batch.clone(),
            path,
            bytes: 1,
        };
        assert!(
            service
                .apply_persistence_transition(completed.clone())
                .unwrap()
                .applied
        );
        assert!(
            service
                .persistence
                .pending_transcript_entries(&row.conversation_id)
                .is_empty()
        );
        assert!(
            !service
                .apply_persistence_transition(completed)
                .unwrap()
                .applied
        );
    }

    /// A late worker failure cannot report fresh settlement once the exact
    /// transcript batch has already completed.
    #[test]
    fn stale_transcript_failure_reports_ignored_settlement() {
        let mut service = crate::test_support::runtime::RuntimeServiceFixture::new().build();
        let row = TranscriptEntry {
            conversation_id: "stale-failure".to_string(),
            sequence: 1,
            created_at_unix_seconds: 1,
            role: TranscriptRole::User,
            turn_id: "turn-1".to_string(),
            agent_id: "agent-%1".to_string(),
            pane_id: "%1".to_string(),
            content: "accepted text".to_string(),
        };
        assert!(
            !service
                .apply_persistence_transition(crate::runtime::PersistenceEvent::TranscriptFailed {
                    conversation_id: row.conversation_id.clone(),
                    first_sequence: row.sequence,
                    batch: crate::storage::transcript::TranscriptAppendBatch::owned_rows(vec![row])
                        .unwrap(),
                    path: std::path::PathBuf::from("/tmp/unowned-transcript"),
                    error: "late failure".to_string(),
                    evidence: None,
                    retryable: true,
                },)
                .unwrap()
                .applied
        );
    }
}
