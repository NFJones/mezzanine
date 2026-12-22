//! Provider/auth/audit stores and transcript checkpoint and restoration behavior.
//!
//! Restart hydration reads a checked logical frontier, raw replay count, and
//! terminal presentation under one conversation mutation lease. That lease stays
//! owned through installation of the matching actor projection; later durable
//! interruption diagnostics and presentation writes acquire the lane separately.
//! Failed adoption restores prior pane state and never resumes interrupted work.
//! Checkpoint codecs remain the durable authority; runtime counters are derived
//! from validated archive and compaction state rather than archive display totals.

use super::mcp_helpers::runtime_agent_session_metadata_visibility;
use super::{
    AgentLogLevel, AgentSessionMetadata, AgentTranscriptStore, AgentTurnRecord, AgentTurnState,
    AgentTurnTrigger, AuditLog, AuthStore, EventKind, MezError, PathBuf, PermissionAuthorityChange,
    Result, RuntimeProviderRegistry, RuntimeSessionService, RuntimeTransition,
    agent_shell_visibility_json_name, audit_persistence_effect,
    coalesce_config_persistence_effects, compare_approval_policy_authority, current_unix_seconds,
    json_escape, runtime_agent_token_usage_by_model_from_metadata,
    runtime_agent_total_token_usage_by_model, runtime_approval_policy_name, runtime_pane_by_id,
    runtime_parse_approval_policy,
};
use crate::integrations::agent::actions::next_transcript_sequence;
use crate::runtime::{runtime_parse_permission_preset, runtime_permission_preset_name};
use mez_agent::transcript::{TranscriptEntry, TranscriptRole};
use mez_agent::{AgentShellSession, ApprovalPolicy, AutoSizingRoutingPolicy, PermissionPreset};

/// Maximum model transcript entries rendered when restart hydration has no presentation log.
const AGENT_RESTART_TRANSCRIPT_REPLAY_ENTRIES: usize = 64;
/// Maximum model transcript bytes read for restart hydration fallback.
const AGENT_RESTART_TRANSCRIPT_REPLAY_BYTES: u64 = 2 * 1024 * 1024;

/// Validated saved-session metadata ready for one transactional `/resume` commit.
#[derive(Debug, Clone)]
pub(crate) struct PreparedAgentResumeState {
    metadata: AgentSessionMetadata,
    pub(crate) project_scope: Option<mez_agent::messaging::ProjectMembership>,
    root_routing_policy: Option<AutoSizingRoutingPolicy>,
    permission_preset: Option<PermissionPreset>,
    approval_policy: Option<ApprovalPolicy>,
}

impl RuntimeSessionService {
    /// Runs the provider registry operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    pub fn provider_registry(&self) -> &RuntimeProviderRegistry {
        self.integration.provider_registry()
    }

    /// Runs the auth store operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    pub fn auth_store(&self) -> Option<&AuthStore> {
        self.integration.auth_store()
    }

    /// Returns the configured provider auth refresh leeway in seconds.
    pub fn provider_auth_refresh_leeway_seconds(&self) -> u64 {
        self.integration.provider_auth_refresh_leeway_seconds()
    }

    /// Runs the set auth store operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    pub fn set_auth_store(&mut self, store: AuthStore) {
        self.integration.set_auth_store(Some(store));
    }

    /// Runs the set audit log operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    pub fn set_audit_log(&mut self, mut audit_log: AuditLog) {
        if let Some(existing) = self.persistence.audit_log_mut() {
            let pending = existing.drain_deferred_writes();
            for write in pending {
                self.persistence
                    .queue_audit(audit_persistence_effect(write));
            }
        }
        audit_log.set_defer_writes(self.persistence.audit_uses_adapter());
        let policy = audit_log.configuration();
        if policy.required && !policy.enabled {
            self.revoke_program_hook_launch_offers();
        }
        self.persistence.set_audit_log(audit_log);
    }

    /// Clears the active audit writer while preserving deferred writes.
    pub(in crate::runtime) fn clear_audit_log(&mut self) {
        if let Some(existing) = self.persistence.audit_log_mut() {
            let pending = existing.drain_deferred_writes();
            for write in pending {
                self.persistence
                    .queue_audit(audit_persistence_effect(write));
            }
        }
        self.persistence.clear_audit_log();
    }

    /// Runs the audit log operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    #[cfg(test)]
    pub fn audit_log(&self) -> Option<&AuditLog> {
        self.persistence.audit_log()
    }

    /// Drains queued audit persistence through the transport-neutral transition contract.
    pub(crate) fn drain_audit_persistence_transition(&mut self) -> RuntimeTransition {
        self.drain_installed_audit_log();
        RuntimeTransition {
            applied: false,
            side_effects: self.persistence.take_audit_effects(),
        }
    }

    /// Moves the installed writer's records ahead of a staged replacement's records.
    pub(in crate::runtime) fn drain_installed_audit_log(&mut self) {
        if let Some(audit_log) = self.persistence.audit_log_mut() {
            let pending = audit_log.drain_deferred_writes();
            for write in pending {
                self.queue_encoded_audit_write(write);
            }
        }
    }

    /// Preserves an encoded record's original physical ownership on queue handoff.
    pub(in crate::runtime) fn queue_encoded_audit_write(
        &mut self,
        write: crate::security::audit::AuditDeferredWrite,
    ) {
        self.persistence
            .queue_audit(audit_persistence_effect(write));
    }

    /// Borrows the actual canonical store selected by application setup. Native
    /// receive work captures this handle before context/namespace replacement;
    /// callers must offload its filesystem operations to the owned root worker.
    pub(crate) fn agent_transcript_store(&self) -> Option<&AgentTranscriptStore> {
        self.persistence.transcript_store()
    }

    /// Runs the set agent transcript store operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    pub fn set_agent_transcript_store(&mut self, store: AgentTranscriptStore) {
        self.persistence.set_transcript_store(store);
        self.presentation.clear_agent_presentation_replay_cache();
        self.advance_agent_prompt_selector_source_epoch();
        self.invalidate_agent_prompt_selector_extra_candidates();
    }

    /// Restores pane-scoped active agent shell metadata for this live session.
    ///
    /// Transcript files hold the durable conversation content, but the runtime
    /// also needs a small pane binding record to recover which pane owned which
    /// conversation after a daemon restart. Records are scoped by Mezzanine
    /// session id so a fresh daemon or different pane cannot inherit another
    /// session's context automatically.
    pub fn restore_agent_sessions_from_transcript_store(&mut self) -> Result<usize> {
        self.restore_active_agent_sessions(false, None, Default::default())
    }

    /// Ordinary Initial startup can withhold a binding whose counted raw
    /// history cannot be recovered, while preserving the original checkpoint.
    pub(crate) fn restore_agent_sessions_for_initial_startup(
        &mut self,
        captured_records: Option<Vec<AgentSessionMetadata>>,
        catalog_refusals: std::collections::BTreeMap<
            String,
            mez_transcript_store::TranscriptStoreError,
        >,
    ) -> Result<usize> {
        self.restore_active_agent_sessions(true, captured_records, catalog_refusals)
    }

    fn restore_active_agent_sessions(
        &mut self,
        check_required_raw: bool,
        captured_records: Option<Vec<AgentSessionMetadata>>,
        catalog_refusals: std::collections::BTreeMap<
            String,
            mez_transcript_store::TranscriptStoreError,
        >,
    ) -> Result<usize> {
        self.begin_subagent_cleanup_restore();
        let Some(store) = self.persistence.cloned_transcript_store() else {
            return Ok(0);
        };
        let session_id = self.session.id.as_str().to_string();
        let records = store.load_agent_session_metadata(&session_id)?;
        if captured_records.is_some_and(|captured| captured != records) {
            return Err(MezError::conflict(
                "startup checkpoint changed during catalog import",
            ));
        }
        let records = self.prepare_startup_transcript_restore(
            &store,
            records,
            check_required_raw,
            catalog_refusals,
        )?;
        self.restore_agent_sessions_from_records(store, records, true)
    }

    /// Native whole-session startup reuses actual transcript hydration while
    /// retaining the original active checkpoint until qualified epochs install.
    pub(super) fn restore_agent_sessions_from_records(
        &mut self,
        store: AgentTranscriptStore,
        records: Vec<AgentSessionMetadata>,
        checkpoint: bool,
    ) -> Result<usize> {
        // This restoration runs during session startup before the actor owns
        // the service. Reconcile accepted worker receipts before validating
        // counted history; missing or conflicting rows still fail closed.
        if !checkpoint {
            store.recover_append_receipts()?;
        }
        let budget_records = records
            .iter()
            .filter(|record| runtime_pane_by_id(&self.session, &record.pane_id).is_ok())
            .collect::<Vec<_>>();
        let mut budget_restore =
            self.prepare_restored_budget_memberships(&store, budget_records)?;
        let session_id = self.session.id.as_str().to_string();
        if let Some(notice) = store.agent_session_metadata_recovery_notice(&session_id)? {
            self.append_runtime_diagnostic_event(
                serde_json::json!({
                    "kind": "active_metadata_legacy_recovery", "detail": notice,
                })
                .to_string(),
            )?;
            if let Ok(pane_id) = self.active_pane_id().map(|id| id.to_string()) {
                self.append_agent_status_text_to_terminal_buffer(&pane_id, &notice)?;
            }
        }
        // Reserve every restored name before backfilling any legacy root.
        for record in &records {
            if let Some(name) = store
                .conversation_primary_display_name(&record.conversation_id)?
                .or_else(|| record.primary_display_name.clone())
            {
                self.reserve_primary_agent_name(&record.conversation_id, &name);
            }
            if let Some(lineage) = store.conversation_subagent_lineage(&record.conversation_id)? {
                self.reserve_primary_agent_name(&record.conversation_id, &lineage.display_name);
            }
        }
        let restored_bindings = records
            .iter()
            .filter(|record| runtime_pane_by_id(&self.session, &record.pane_id).is_ok())
            .map(|record| {
                (
                    format!("agent-{}", record.pane_id),
                    record.conversation_id.clone(),
                )
            })
            .collect::<std::collections::BTreeSet<_>>();
        let restored_at = current_unix_seconds();
        let mut restored = 0usize;
        let mut interrupted = 0usize;
        let mut installed_cleanup_bindings = std::collections::BTreeSet::new();
        for metadata in records {
            if runtime_pane_by_id(&self.session, &metadata.pane_id).is_err() {
                continue;
            }
            let pane_id = metadata.pane_id.clone();
            let conversation_id = metadata.conversation_id.clone();
            let conversation_allowed_actions =
                store.conversation_allowed_actions(&conversation_id)?;
            let conversation_kind = store.conversation_kind(&conversation_id)?;
            let subagent_lineage = store.conversation_subagent_lineage(&conversation_id)?;
            let subagent_lifetime = store.subagent_lifetime(&conversation_id)?;
            if conversation_kind == mez_agent::AgentConversationKind::Subagent
                && subagent_lineage.is_none()
            {
                return Err(MezError::invalid_state(
                    "subagent conversation cannot restore without durable lineage",
                ));
            }
            let persistent_owner = if metadata.persistent_subagent_owned
                && subagent_lifetime == mez_agent::SubagentLifetime::Persistent
            {
                let lineage = subagent_lineage.as_ref().ok_or_else(|| {
                    MezError::invalid_state("persistent subagent restore requires durable lineage")
                })?;
                let parent_conversation_id = store
                    .persistent_subagent_parent_conversation(&conversation_id)?
                    .ok_or_else(|| {
                        MezError::invalid_state(
                            "persistent subagent restore requires an owner conversation",
                        )
                    })?;
                if !restored_bindings.contains(&(
                    lineage.parent_agent_id.clone(),
                    parent_conversation_id.clone(),
                )) {
                    continue;
                }
                Some(parent_conversation_id)
            } else {
                None
            };
            let persistent_scope = if persistent_owner.is_some() {
                Some(
                    store
                        .persistent_subagent_scope(&conversation_id)?
                        .ok_or_else(|| {
                            MezError::invalid_state(
                                "persistent subagent restore requires a durable scope declaration",
                            )
                        })?,
                )
            } else {
                None
            };
            let prepared_objective = store.effective_persisted_objective(&conversation_id)?;
            let prepared_model_identity = store.conversation_model_identity(&conversation_id)?;
            let prepared_parent_objective = if persistent_owner.is_some() {
                Some(store.parent_objective(&conversation_id)?.ok_or_else(|| {
                    MezError::invalid_state(
                        "persistent subagent restore requires a parent objective",
                    )
                })?)
            } else {
                None
            };
            let visibility = runtime_agent_session_metadata_visibility(&metadata.visibility)?;
            let log_level = AgentLogLevel::parse(&metadata.log_level).ok_or_else(|| {
                MezError::invalid_args("agent session metadata log level is invalid")
            })?;
            let running_turn_id = metadata.running_turn_id.clone();
            let running_turn_kind = metadata.running_turn_kind.clone();
            let root_routing_policy = metadata
                .root_routing_policy
                .as_deref()
                .map(|policy| {
                    AutoSizingRoutingPolicy::parse(policy).ok_or_else(|| {
                        MezError::invalid_args(
                            "agent session metadata root routing policy is invalid",
                        )
                    })
                })
                .transpose()?;
            let (permission_preset, approval_policy) = self
                .prepare_agent_permission_overrides_from_metadata(
                    metadata.pane_permission_preset_override.as_deref(),
                    metadata.pane_approval_policy_override.as_deref(),
                    metadata.approval_policy.as_deref(),
                )?;
            let target_project_scope =
                Self::runtime_project_scope_from_persisted_root(metadata.project_root.as_deref())?;
            let prompt_history = match store.structured_prompt_history(&conversation_id) {
                Ok(history) => history,
                Err(error)
                    if crate::error::MezErrorKind::from(error.kind())
                        == crate::error::MezErrorKind::NotFound =>
                {
                    Vec::new()
                }
                Err(error) => return Err(error.into()),
            };
            let snapshot = store
                .lock_resume_replay_snapshot(&conversation_id, metadata.transcript_entries > 0)?;
            let position = snapshot.position;
            let presentation_entries = snapshot.presentation_entries;
            let snapshot_lease = snapshot.lease;
            if position.logical_high_water < metadata.transcript_entries {
                return Err(MezError::invalid_state(
                    "restored conversation has incomplete required transcript history",
                ));
            }
            let transcript_fallback_entries =
                if presentation_entries.is_empty() && metadata.transcript_entries > 0 {
                    store.inspect_recent(
                        &conversation_id,
                        AGENT_RESTART_TRANSCRIPT_REPLAY_ENTRIES,
                        AGENT_RESTART_TRANSCRIPT_REPLAY_BYTES,
                    )?
                } else {
                    Vec::new()
                };
            let descriptor = self.find_pane_descriptor(&pane_id).ok_or_else(|| {
                MezError::new(
                    crate::error::MezErrorKind::NotFound,
                    "agent session restore target pane not found",
                )
            })?;
            let fresh_screen = mez_terminal::TerminalScreen::new_with_history_config(
                descriptor.size,
                self.terminal_history_limit(),
                self.terminal_history_rotate_lines(),
            )?;
            let target_session = AgentShellSession {
                session_id: conversation_id.clone(),
                // Saved epoch bytes remain inert on generic transcript restore;
                // continuity requires the original-store whole-session path.
                native_message_incarnation: Default::default(),
                budget_conversation_birth: Default::default(),
                pane_id: pane_id.clone(),
                native_working_directory: None,
                project_scope: target_project_scope.clone(),
                conversation_kind,
                display_name: store
                    .conversation_primary_display_name(&conversation_id)?
                    .or_else(|| metadata.primary_display_name.clone()),
                prompt_cache_lineage_id: metadata.prompt_cache_lineage_id.clone(),
                visibility,
                running_turn_id: None,
                transcript_entries: position.active_raw_entries,
                transcript_high_water: position.logical_high_water,
                log_level,
                directive: metadata.directive.clone(),
                allowed_actions: conversation_allowed_actions
                    .or_else(|| metadata.allowed_actions.clone()),
                ephemeral: false,
                ephemeral_transcript_source_conversation_id: None,
                ephemeral_transcript_source_entries: 0,
            };
            let staged_ledger = if let Some(turn_id) = running_turn_id.as_deref() {
                let mut ledger = self.agent_turn_ledger().clone();
                ledger.start_turn(AgentTurnRecord {
                    turn_id: turn_id.to_string(),
                    conversation_id: conversation_id.clone(),
                    agent_id: format!("agent-{pane_id}"),
                    pane_id: pane_id.clone(),
                    trigger: AgentTurnTrigger::ScheduledTask,
                    started_at_unix_seconds: restored_at,
                    deadline_at_unix_millis: 0,
                    policy_profile: "agent-session-restore".to_string(),
                    model_profile: "default".to_string(),
                    parent_turn_id: None,
                    state: AgentTurnState::Queued,
                    cooperation_mode: None,
                    initial_capability: None,
                })?;
                ledger.finish_turn(turn_id, AgentTurnState::Interrupted)?;
                Some(ledger)
            } else {
                None
            };
            let diagnostic = (running_turn_id.is_some()
                && running_turn_kind.as_deref() == Some("routed-workflow"))
            .then_some(
                "routed workflow was interrupted by runtime restart; retry requires a fresh user action",
            );
            let diagnostic_already_recorded = if let (Some(turn_id), Some(diagnostic)) =
                (running_turn_id.as_deref(), diagnostic)
            {
                let recent = match store.inspect_recent(
                    &conversation_id,
                    AGENT_RESTART_TRANSCRIPT_REPLAY_ENTRIES,
                    AGENT_RESTART_TRANSCRIPT_REPLAY_BYTES,
                ) {
                    Ok(entries) => entries,
                    Err(error)
                        if crate::error::MezErrorKind::from(error.kind())
                            == crate::error::MezErrorKind::NotFound =>
                    {
                        Vec::new()
                    }
                    Err(error) => return Err(error.into()),
                };
                recent.iter().any(|entry| {
                    entry.turn_id == turn_id
                        && entry.role == TranscriptRole::System
                        && entry.content == diagnostic
                })
            } else {
                false
            };
            let diagnostic_already_presented = diagnostic.is_some_and(|diagnostic| {
                presentation_entries.iter().any(|entry| {
                    entry.source_text.as_deref() == Some(diagnostic)
                        || entry
                            .display_lines
                            .iter()
                            .any(|line| line.contains(diagnostic))
                })
            });

            let previous_session = self.agent_shell_store().get(&pane_id).cloned();
            let previous_authority = subagent_lineage
                .as_ref()
                .map(|_| self.snapshot_subagent_authority_state(&format!("agent-{pane_id}")));
            let previous_agent_screen = self.agent_pane_screen_state(&pane_id).cloned();
            let previous_presentation = self.snapshot_agent_resume_presentation(&pane_id);
            let previous_transcript_refs = self.persistence.pane_transcript_refs(&pane_id);
            let previous_working_directory = self.pane_current_working_directory(&pane_id);
            let mut installed_peer_identities = std::collections::BTreeSet::new();
            let hydrate_result = (|| -> Result<()> {
                #[cfg(test)]
                store.verify_restart_replay_lease_for_tests(&conversation_id)?;
                self.agent_shell_store_mut()
                    .restore_session(&pane_id, target_session)?;
                self.rebind_runtime_message_project_scope(
                    &pane_id,
                    target_project_scope
                        .as_ref()
                        .map(|membership| membership.scope_id()),
                )?;
                self.presentation
                    .suspend_agent_presentation_state(&pane_id, &previous_presentation)?;
                self.set_agent_pane_screen(&pane_id, &conversation_id, fresh_screen);
                self.set_agent_prompt_history_for_pane(&pane_id, prompt_history);
                let (replayed, installed) = self
                    .replay_agent_presentation_entries_with_peer_installations(
                        &pane_id,
                        &presentation_entries,
                    )?;
                installed_peer_identities = installed;
                if !replayed && !transcript_fallback_entries.is_empty() {
                    self.replay_agent_transcript_fallback_to_terminal_buffer(
                        &pane_id,
                        Self::runtime_resume_transcript_presentation(
                            &conversation_id,
                            usize::try_from(metadata.transcript_entries).unwrap_or(usize::MAX),
                            &transcript_fallback_entries,
                        ),
                        false,
                    )?;
                }
                self.record_pane_transcript_ref(
                    &pane_id,
                    format!("transcript:{pane_id}:{conversation_id}"),
                )?;
                if let Some(working_directory) = metadata.working_directory.as_ref() {
                    self.set_pane_current_working_directory(
                        pane_id.clone(),
                        PathBuf::from(working_directory),
                    );
                }

                // The position and terminal projection are now installed from
                // the same locked source. Release only at this adoption point:
                // subsequent diagnostic/presentation appends acquire this lane
                // themselves and must not recursively lock our descriptor.
                drop(snapshot_lease);

                if let (Some(turn_id), Some(diagnostic)) = (running_turn_id.as_deref(), diagnostic)
                    && !diagnostic_already_recorded
                {
                    #[cfg(test)]
                    store.run_restart_intervening_append_for_tests()?;
                    let sequence = next_transcript_sequence(&store, &conversation_id)?;
                    let entry = TranscriptEntry {
                        conversation_id: conversation_id.clone(),
                        sequence,
                        created_at_unix_seconds: restored_at,
                        role: TranscriptRole::System,
                        turn_id: turn_id.to_string(),
                        agent_id: format!("agent-{pane_id}"),
                        pane_id: pane_id.clone(),
                        content: diagnostic.to_string(),
                    };
                    store.append(&entry)?;
                    self.agent_shell_store_mut()
                        .record_transcript_append(&pane_id, std::slice::from_ref(&entry))?;
                    self.invalidate_agent_prompt_selector_extra_candidates();
                }
                if let Some(diagnostic) = diagnostic
                    && !diagnostic_already_presented
                {
                    self.append_agent_status_text_to_terminal_buffer(
                        &pane_id,
                        &format!("agent: {diagnostic}"),
                    )?;
                }

                self.sync_prepared_runtime_agent_objective_for_conversation(
                    &pane_id,
                    &conversation_id,
                    prepared_objective.as_deref(),
                )?;
                self.hydrate_composer_title(&conversation_id);
                self.set_agent_planning_enabled(&pane_id, metadata.planning_enabled);
                self.set_agent_response_style(&pane_id, metadata.response_style.clone());
                self.set_agent_routing_override(&pane_id, metadata.routing_enabled);
                self.set_agent_root_routing_policy_override(&pane_id, root_routing_policy);
                self.set_pane_permission_preset_override(&pane_id, permission_preset);
                self.set_pane_approval_policy_override(&pane_id, approval_policy);
                let token_usage_by_model =
                    runtime_agent_token_usage_by_model_from_metadata(&metadata);
                self.replace_restored_agent_token_usage(
                    &conversation_id,
                    &pane_id,
                    token_usage_by_model,
                );
                self.restore_project_usage(
                    &conversation_id,
                    &pane_id,
                    metadata.project_token_usage.clone(),
                    false,
                );
                self.restore_agent_context_usage(
                    &conversation_id,
                    metadata.context_usage.clone(),
                    metadata.context_usage_snapshot,
                );
                self.restore_agent_latest_request_usage(
                    &conversation_id,
                    metadata.latest_request_usage.clone(),
                );
                if let Some(ledger) = staged_ledger {
                    *self.agent_turn_ledger_mut() = ledger;
                    self.reconcile_active_turn_sleep_inhibition();
                }
                self.restore_steering_recovery(
                    &pane_id,
                    &conversation_id,
                    &metadata.steering_recovery,
                )?;
                #[cfg(test)]
                self.check_budget_restore_after_install_for_tests()?;
                if let Some(lineage) = subagent_lineage {
                    let agent_id = format!("agent-{pane_id}");
                    let runtime_lineage = crate::runtime::RuntimeSubagentLineage {
                        parent_agent_id: lineage.parent_agent_id.clone(),
                        root_agent_id: lineage.root_agent_id,
                        depth: lineage.depth,
                        display_name: lineage.display_name,
                        terminal: lineage.terminal,
                    };
                    if persistent_owner.is_some() {
                        self.set_subagent_lineage(agent_id.clone(), runtime_lineage);
                    } else {
                        self.set_restored_subagent_lineage(agent_id.clone(), runtime_lineage);
                    }
                    if let Some(parent_conversation_id) = persistent_owner {
                        let objective = prepared_parent_objective.ok_or_else(|| {
                            MezError::invalid_state("prepared persistent objective unavailable")
                        })?;
                        self.set_persistent_subagent(
                            agent_id.clone(),
                            crate::runtime::RuntimePersistentSubagent {
                                conversation_id: conversation_id.clone(),
                                parent_agent_id: lineage.parent_agent_id,
                                parent_conversation_id,
                                objective,
                                close_authority_revoked: false,
                            },
                        );
                        self.restore_persistent_subagent_scope(
                            &agent_id,
                            persistent_scope.expect("validated persistent scope"),
                        )?;
                        let agent_id =
                            mez_core::ids::AgentId::opaque(agent_id).ok_or_else(|| {
                                MezError::invalid_state(
                                    "restored persistent subagent id is invalid for MMP",
                                )
                            })?;
                        if self
                            .control
                            .message_service()
                            .subscription(&agent_id)
                            .is_none()
                        {
                            self.control
                                .message_service_mut()
                                .subscribe_from_retained_start(&agent_id)?;
                        }
                    }
                }
                // All fallible hydration/authority steps precede custody
                // adoption. Failure still owns the preflight proposal and
                // executes the same previous-pane rollback below.
                if let Some(budget) = budget_restore.remove(&conversation_id) {
                    self.adopt_restored_budget_membership(&pane_id, budget)?;
                }
                Ok(())
            })();
            if let Err(error) = hydrate_result {
                if let Some(authority) = previous_authority {
                    self.restore_subagent_authority_state(&format!("agent-{pane_id}"), authority);
                }
                if let Some(previous_session) = previous_session {
                    self.agent_shell_store_mut()
                        .restore_session(&pane_id, previous_session.clone())?;
                    self.rebind_runtime_message_project_scope(
                        &pane_id,
                        previous_session
                            .project_scope
                            .as_ref()
                            .map(|membership| membership.scope_id()),
                    )?;
                } else {
                    self.retire_subagent_cleanup_pane_binding(&pane_id);
                    self.agent_shell_store_mut().remove_session(&pane_id);
                    self.rebind_runtime_message_project_scope(&pane_id, None)?;
                }
                self.restore_agent_pane_screen_after_rollback(&pane_id, previous_agent_screen);
                self.restore_agent_resume_presentation_after_screen_rollback(
                    &pane_id,
                    previous_presentation,
                );
                self.persistence
                    .replace_pane_transcript_refs(&pane_id, previous_transcript_refs);
                if let Some(path) = previous_working_directory {
                    self.set_pane_current_working_directory(&pane_id, path);
                } else {
                    self.remove_pane_current_working_directory(&pane_id);
                }
                return Err(error);
            }
            self.reconcile_restored_peer_message_installation(
                &pane_id,
                &conversation_id,
                &installed_peer_identities,
            );
            self.commit_agent_resume_progress_replacement(&pane_id, &previous_presentation);
            self.restore_pane_model_profile_identity(
                &pane_id,
                metadata.pane_model_profile.as_deref(),
                metadata.pane_model_profile_selection.as_ref(),
            );
            // The identity is installed only once every skip decision and
            // validation in this iteration has passed, so a skipped conversation
            // cannot leave its profile override behind for the next conversation
            // restored onto the same pane.
            if let Some((profile_name, selection)) = prepared_model_identity {
                self.restore_agent_model_profile_identity(
                    &pane_id,
                    &profile_name,
                    selection.as_ref(),
                );
            }
            if running_turn_id.is_some() {
                interrupted = interrupted.saturating_add(1);
            }
            installed_cleanup_bindings.insert((format!("agent-{pane_id}"), conversation_id));
            restored = restored.saturating_add(1);
        }
        if restored > 0 || interrupted > 0 {
            self.append_lifecycle_event(
                EventKind::AgentStatus,
                format!(
                    r#"{{"source":"agent-session-restore","restored_agent_sessions":{},"interrupted_agent_turns":{},"retry_requires_confirmation":{}}}"#,
                    restored,
                    interrupted,
                    interrupted > 0
                ),
            )?;
        }
        if restored > 0 {
            let root_panes = self
                .agent_shell_store()
                .sessions()
                .filter(|session| {
                    !session.ephemeral
                        && session.conversation_kind == mez_agent::AgentConversationKind::Root
                })
                .map(|session| session.pane_id.clone())
                .collect::<Vec<_>>();
            for pane in root_panes {
                self.ensure_primary_agent_name(&pane)?;
            }
            if checkpoint {
                self.checkpoint_agent_session_metadata_for_restore(
                    Some(&installed_cleanup_bindings),
                    None,
                    None,
                )?;
            }
            let panes = self
                .agent_shell_store()
                .sessions()
                .map(|session| session.pane_id.clone())
                .collect::<Vec<_>>();
            for pane in panes {
                self.request_steering_presentation(&pane);
            }
        }
        self.qualify_subagent_cleanup_restore(&installed_cleanup_bindings);
        Ok(restored)
    }

    /// Restores snapshot-resume agent session bindings without blocking startup.
    ///
    /// Snapshot resume restores durable pane-to-agent bindings before pane
    /// processes restart so a bound restored pane is re-created through the
    /// agent-owned creation path. That restore is best-effort at this boundary:
    /// a malformed or unreadable metadata store reports one diagnostic and
    /// leaves restored panes on the user-shell creation path instead of failing
    /// daemon startup.
    pub fn restore_agent_sessions_for_restored_snapshot(
        &mut self,
        reconstruct_peer_presentations_from_transport: bool,
    ) -> Result<()> {
        if let Err(error) = self.restore_agent_sessions_from_transcript_store() {
            self.append_lifecycle_event(
                EventKind::Diagnostic,
                format!(
                    r#"{{"diagnostic":"snapshot resume agent session restore failed; restored panes fall back to the user-shell creation path","error":"{}"}}"#,
                    json_escape(&error.to_string())
                ),
            )?;
        }
        self.reconstruct_received_peer_message_presentations_after_restore(
            reconstruct_peer_presentations_from_transport,
        )?;
        Ok(())
    }

    /// Validates generic message snapshots before restored bindings become
    /// observable. An attached original durable ledger/root is preserved; only
    /// an unattached service installs inert reconstructed display/transport data.
    pub fn restore_message_state_for_restored_snapshot(
        &mut self,
        payload: &crate::storage::snapshot::SessionSnapshotPayload,
    ) -> Result<()> {
        let Some(snapshot) = payload.message_state.as_ref() else {
            return Ok(());
        };
        let discarded_retained_messages =
            (snapshot.schema_version == 1).then_some(snapshot.retained_messages.len());
        let discarded_accepted_messages =
            (snapshot.schema_version == 1).then_some(snapshot.accepted_messages.len());
        // Generic bytes are validated but cannot replace an attached original
        // ledger or recreate its opaque storage scope and live capabilities.
        // Cold factory reconstruction has its own sealed root-bound path.
        let restored =
            mez_agent::messaging::MessageService::from_snapshot_state_for_ephemeral_restore(
                snapshot,
            )?;
        if self.message_service().payload_observer().is_some()
            || self.message_service().has_delivery_leases()
        {
            return Ok(());
        }
        self.retire_runtime_message_transfers_for_restore()?;
        *self.control.message_service_mut() = restored;
        if self.message_pressure_enabled() {
            self.message_service_mut().enable_dependency_reserve();
        }
        self.retire_unbound_external_message_identities();
        if payload.payload_version >= 6 {
            self.restore_snapshot_unsettled_received_peer_message_presentations(
                &payload.unsettled_peer_presentations,
            )?;
        }
        if let (Some(retained), Some(accepted)) =
            (discarded_retained_messages, discarded_accepted_messages)
            && (retained > 0 || accepted > 0)
        {
            self.append_lifecycle_event(
                EventKind::Diagnostic,
                format!(
                    r#"{{"diagnostic":"schema-v1 MMP traffic discarded because resolved audience metadata is unavailable","discarded_retained_messages":{},"discarded_accepted_messages":{}}}"#,
                    retained, accepted
                ),
            )?;
        }
        Ok(())
    }

    /// Persists the active pane-to-agent-session bindings for crash recovery.
    ///
    /// The checkpoint is intentionally metadata-only. Conversation content
    /// remains in per-conversation transcript files, while this file records
    /// which pane should point at which conversation when the same Mezzanine
    /// session is restored.
    pub(crate) fn checkpoint_agent_session_metadata(&mut self) -> Result<usize> {
        self.checkpoint_agent_session_metadata_for_restore(None, None, None)
    }

    /// Runs the final fallible step of a binding change before queuing its
    /// checkpoint. A synchronous checkpoint must instead be written before
    /// that step, so the caller must restore the old checkpoint on refusal.
    pub(crate) fn checkpoint_agent_session_metadata_with_commit(
        &mut self,
        commit: impl FnOnce(&mut Self) -> Result<()>,
    ) -> Result<usize> {
        self.checkpoint_agent_session_metadata_with_qualification(None, None, None, false, commit)
    }

    /// Refuses metadata that cannot fit the native checkpoint writer before a
    /// new live binding can open the session-wide registration barrier. This
    /// projects only; it does not queue, publish or commit any metadata.
    pub(crate) fn preflight_native_registration_metadata(&mut self) -> Result<()> {
        self.checkpoint_agent_session_metadata_with_qualification(
            None,
            None,
            None,
            true,
            |_| Ok(()),
        )
        .map(|_| ())
    }

    /// Publishes qualified native epochs only if the original private checkpoint
    /// still agrees under the compound writer's actual session lock.
    pub(super) fn checkpoint_native_custody_metadata(
        &mut self,
        origin: &crate::storage::transcript::NativeMetadataOrigin,
    ) -> Result<usize> {
        self.checkpoint_agent_session_metadata_for_restore(None, None, Some(origin))
    }

    /// Captures the sealed real spawn's metadata after complete setup and before
    /// the final proof publication. Only the existing opaque prepared parent and
    /// validated actual native child can supply this inert qualification.
    pub(crate) fn checkpoint_agent_session_metadata_for_fresh(
        &mut self,
        parent: &crate::runtime::agent::RuntimePreparedCleanupParent,
        child: &str,
    ) -> Result<usize> {
        self.checkpoint_agent_session_metadata_for_restore(None, Some((parent, child)), None)
    }

    /// Captures metadata without durable reads on the actor. Only complete
    /// restore pairs or sealed actual fresh setup supply extra qualification;
    /// those contexts preserve inert evidence before proof publication. Live
    /// cleanup edges are still published only after successful restore and exact
    /// native qualification, never by this checkpoint marker alone.
    fn checkpoint_agent_session_metadata_for_restore(
        &mut self,
        restoring: Option<&std::collections::BTreeSet<(String, String)>>,
        fresh: Option<(&crate::runtime::agent::RuntimePreparedCleanupParent, &str)>,
        native_origin: Option<&crate::storage::transcript::NativeMetadataOrigin>,
    ) -> Result<usize> {
        self.checkpoint_agent_session_metadata_with_qualification(
            restoring,
            fresh,
            native_origin,
            false,
            |_| Ok(()),
        )
    }

    fn checkpoint_agent_session_metadata_with_qualification(
        &mut self,
        restoring: Option<&std::collections::BTreeSet<(String, String)>>,
        fresh: Option<(&crate::runtime::agent::RuntimePreparedCleanupParent, &str)>,
        native_origin: Option<&crate::storage::transcript::NativeMetadataOrigin>,
        preflight: bool,
        commit: impl FnOnce(&mut Self) -> Result<()>,
    ) -> Result<usize> {
        let Some(store) = self.persistence.cloned_transcript_store() else {
            commit(self)?;
            return Ok(0);
        };
        let mezzanine_session_id = self.session.id.as_str().to_string();
        let records = self
            .agent_shell_store()
            .sessions()
            .filter(|session| runtime_pane_by_id(&self.session, &session.pane_id).is_ok())
            .filter(|session| {
                session
                    .running_turn_id
                    .as_deref()
                    .is_none_or(|turn_id| self.routed_parent_turn_id_for_child(turn_id).is_none())
            })
            .filter(|session| {
                !session.ephemeral
                    || session
                        .ephemeral_transcript_source_conversation_id
                        .is_some()
                    || self.agent_loop_is_active(&session.pane_id)
            })
            .filter(|session| {
                !session.ephemeral
                    || self
                        .agent_loop_state(&session.pane_id)
                        .and_then(|state| state.parent_no_store_source.as_ref())
                        .is_none_or(|source| source.conversation_id.is_some())
            })
            .map(|session| {
                let fallback_parent = self.agent_loop_state(&session.pane_id);
                let no_store_parent = fallback_parent
                    .filter(|_| session.ephemeral)
                    .and_then(|state| state.parent_no_store_source.as_ref());
                // A loop inside an unsaved copy must still checkpoint only its
                // original saved anchor, never the unsaved intermediate CID.
                let saved_source = no_store_parent.map_or_else(
                    || session.ephemeral_transcript_source_conversation_id.clone(),
                    |source| source.conversation_id.clone(),
                );
                let conversation_id = saved_source
                    .clone()
                    .or_else(|| fallback_parent.map(|state| state.parent_conversation_id.clone()))
                    .unwrap_or_else(|| session.session_id.clone());
                let transcript_entries = if session.ephemeral {
                    saved_source
                        .as_ref()
                        .map(|_| {
                            no_store_parent
                                .map_or(session.ephemeral_transcript_source_entries, |source| {
                                    source.entries
                                })
                        })
                        .or_else(|| fallback_parent.map(|state| state.parent_transcript_entries))
                        .unwrap_or(session.transcript_entries)
                } else {
                    session.transcript_entries
                };
                let working_directory = self
                    .pane_current_working_directory(&session.pane_id)
                    .map(|path| path.to_string_lossy().into_owned());
                let project_root = session
                    .project_scope
                    .as_ref()
                    .map(|membership| membership.canonical_root().to_string_lossy().into_owned());
                let token_usage_by_model =
                    self.agent_token_usage_for_conversation(&conversation_id);
                Ok(AgentSessionMetadata {
                    mezzanine_session_id: mezzanine_session_id.clone(),
                    pane_id: session.pane_id.clone(),
                    conversation_id: conversation_id.clone(),
                    budget_reference: self.runtime_budget_checkpoint_reference(&conversation_id)?,
                    native_message_incarnation: Some(
                        session.native_message_incarnation.snapshot_identity(),
                    ),
                    persistent_subagent_owned: {
                        let agent_id = format!("agent-{}", session.pane_id);
                        self.persistent_subagent_checkpoint_is_owned(&agent_id, &conversation_id)
                            || fresh.is_some_and(|(parent, child)| {
                                self.prepared_fresh_subagent_checkpoint_is_owned(
                                    parent,
                                    child,
                                    &agent_id,
                                    &conversation_id,
                                )
                            })
                            || restoring.is_some_and(|installed| {
                                self.persistent_subagent(&agent_id)
                                    .is_some_and(|persistent| {
                                        !persistent.close_authority_revoked
                                            && persistent.conversation_id == conversation_id
                                            && installed.contains(&(
                                                agent_id.clone(),
                                                conversation_id.clone(),
                                            ))
                                            && installed.contains(&(
                                                persistent.parent_agent_id.clone(),
                                                persistent.parent_conversation_id.clone(),
                                            ))
                                    })
                            })
                    },
                    steering_recovery: self
                        .steering_recovery_checkpoint(&session.pane_id, &conversation_id)?,
                    primary_display_name: if session.ephemeral {
                        fallback_parent.and_then(|state| state.parent_display_name.clone())
                    } else {
                        session.display_name.clone()
                    },
                    prompt_cache_lineage_id: session.prompt_cache_lineage_id.clone(),
                    visibility: agent_shell_visibility_json_name(session.visibility).to_string(),
                    running_turn_id: session.running_turn_id.clone(),
                    running_turn_kind: session.running_turn_id.as_ref().and_then(|turn_id| {
                        self.has_active_routed_workflow(turn_id)
                            .then(|| "routed-workflow".to_string())
                    }),
                    transcript_entries,
                    log_level: session.log_level.as_str().to_string(),
                    pane_model_profile: self
                        .integration
                        .model_profile_overrides()
                        .pane_profiles
                        .get(&session.pane_id)
                        .cloned(),
                    pane_model_profile_selection: self
                        .integration
                        .model_profile_overrides()
                        .pane_profiles
                        .get(&session.pane_id)
                        .filter(|name| {
                            self.integration
                                .model_profile_overrides()
                                .runtime_generated_profiles
                                .contains(*name)
                        })
                        .and_then(|name| self.provider_registry().profile(name))
                        .map(|profile| mez_agent::transcript::PaneModelProfileSelection {
                            provider: profile.provider.clone(),
                            model: profile.model.clone(),
                            reasoning_profile: profile.reasoning_profile.clone(),
                            latency_preference: profile.latency_preference.clone(),
                            provider_options: profile.provider_options.clone(),
                            capabilities: profile
                                .provider_options
                                .get("model_capabilities")
                                .map(|value| value.split(',').map(ToOwned::to_owned).collect()),
                            model_capabilities: Some(profile.model_capabilities.clone()),
                            multimodal_required: Some(profile.multimodal_required),
                            safety_tier: profile.safety_tier.clone(),
                        }),
                    planning_enabled: self.agent_planning_enabled(&session.pane_id),
                    response_style: self
                        .agent_response_style(&session.pane_id)
                        .map(ToOwned::to_owned),
                    directive: session.directive.clone(),
                    routing_enabled: self.agent_routing_override(&session.pane_id),
                    root_routing_policy: self
                        .agent_root_routing_policy_override(&session.pane_id)
                        .map(|policy| policy.as_str().to_string()),
                    approval_policy: None,
                    pane_permission_preset_override: self
                        .integration
                        .pane_permission_override(&session.pane_id)
                        .and_then(|fields| fields.preset)
                        .map(runtime_permission_preset_name)
                        .map(ToOwned::to_owned),
                    pane_approval_policy_override: self
                        .integration
                        .pane_permission_override(&session.pane_id)
                        .and_then(|fields| fields.approval_policy)
                        .map(runtime_approval_policy_name)
                        .map(ToOwned::to_owned),
                    working_directory,
                    project_root,
                    token_usage: runtime_agent_total_token_usage_by_model(&token_usage_by_model),
                    token_usage_by_model,
                    project_token_usage: self.project_usage_for_conversation(&conversation_id),
                    context_usage: self.agent_context_usage_display(&conversation_id),
                    context_usage_snapshot: self.agent_context_usage_snapshot(&conversation_id),
                    latest_request_usage: self
                        .agent_latest_request_usage(&conversation_id)
                        .cloned(),
                    allowed_actions: if session.ephemeral {
                        fallback_parent.map(|state| state.parent_allowed_actions.clone())
                    } else {
                        session.allowed_actions.clone()
                    },
                })
            })
            .collect::<Result<Vec<_>>>()?;
        if preflight {
            store.preflight_native_session_metadata(&mezzanine_session_id, &records)?;
            return Ok(0);
        }
        if self.persistence.transcript_uses_adapter() {
            if native_origin.is_some() {
                return Err(MezError::invalid_state(
                    "native startup requires synchronous private publication",
                ));
            }
            commit(self)?;
            self.mark_steering_recovery_published();
            return Ok(self.persistence.queue_agent_session_metadata(
                store,
                mezzanine_session_id,
                records,
            ));
        }
        let count = store.save_agent_session_metadata_checkpoint_checked(
            &mezzanine_session_id,
            &records,
            native_origin,
        )?;
        commit(self)?;
        self.mark_steering_recovery_published();
        Ok(count)
    }

    /// Restores the durable agent-scoped model identity for one pane.
    ///
    /// A capture with no selection is configuration-owned, so a name that still
    /// resolves is installed as-is and configuration keeps precedence. A capture
    /// with a selection identifies a runtime-generated identity: it is
    /// re-materialized and compared structurally against the capture, the captured
    /// name is preferred when it is free or already describes that identity (so
    /// two siblings that collided at spawn cannot adopt each other's profile after
    /// a restart), and anything that cannot be reproduced is reported as an agent
    /// status event instead of silently changing the target.
    pub(crate) fn restore_agent_model_profile_identity(
        &mut self,
        pane_id: &str,
        profile_name: &str,
        selection: Option<&crate::storage::transcript::AgentModelProfileSelection>,
    ) {
        self.restore_model_profile_identity(pane_id, profile_name, selection, true);
    }

    /// Restores the model profile override owned by the resumed pane.
    ///
    /// Generated selections are re-materialized from their captured identity;
    /// configured profiles remain configuration-owned, and unresolved profiles
    /// are removed rather than left as dangling pane overrides.
    pub(crate) fn restore_pane_model_profile_identity(
        &mut self,
        pane_id: &str,
        profile_name: Option<&str>,
        selection: Option<&mez_agent::transcript::PaneModelProfileSelection>,
    ) {
        let Some(profile_name) = profile_name else {
            self.integration
                .model_profile_overrides_mut()
                .pane_profiles
                .remove(pane_id);
            return;
        };
        let selection =
            selection.map(
                |selection| crate::storage::transcript::AgentModelProfileSelection {
                    provider: selection.provider.clone(),
                    model: selection.model.clone(),
                    reasoning_profile: selection.reasoning_profile.clone(),
                    latency_preference: selection.latency_preference.clone(),
                    provider_options: selection.provider_options.clone(),
                    capabilities: selection.capabilities.clone(),
                    model_capabilities: selection.model_capabilities.clone(),
                    multimodal_required: selection.multimodal_required,
                    safety_tier: selection.safety_tier.clone(),
                },
            );
        self.restore_model_profile_identity(pane_id, profile_name, selection.as_ref(), false);
    }

    fn restore_model_profile_identity(
        &mut self,
        pane_id: &str,
        profile_name: &str,
        selection: Option<&crate::storage::transcript::AgentModelProfileSelection>,
        agent_scoped: bool,
    ) {
        let agent_id = format!("agent-{pane_id}");
        let Some(selection) = selection else {
            if self.provider_registry().profile(profile_name).is_some() {
                let overrides = self.integration.model_profile_overrides_mut();
                if agent_scoped {
                    overrides
                        .agent_profiles
                        .insert(agent_id, profile_name.to_string());
                } else {
                    overrides
                        .pane_profiles
                        .insert(pane_id.to_string(), profile_name.to_string());
                }
            } else {
                if !agent_scoped {
                    self.integration
                        .model_profile_overrides_mut()
                        .pane_profiles
                        .remove(pane_id);
                }
                self.report_agent_model_identity_degradation(
                    pane_id,
                    profile_name,
                    "profile no longer resolves and no selection was captured",
                );
            }
            return;
        };
        let definition = mez_agent::ModelProfileDefinition {
            provider: selection.provider.clone(),
            model: selection.model.clone(),
            reasoning_profile: selection.reasoning_profile.clone(),
            latency_preference: selection.latency_preference.clone(),
            reasoning_levels: selection
                .model_capabilities
                .as_ref()
                .and_then(|capabilities| {
                    (capabilities.metadata_policy
                        == mez_agent::ModelCapabilityMetadataPolicy::ModelMetadata
                        && capabilities.reasoning_efforts_explicit)
                        .then(|| capabilities.supported_reasoning_efforts.clone())
                }),
            capabilities: selection.capabilities.clone(),
            provider_options: selection.provider_options.clone(),
            multimodal_required: selection.multimodal_required,
            safety_tier: selection.safety_tier.clone(),
            ..mez_agent::ModelProfileDefinition::default()
        };
        // A captured name that resolves and is not a runtime-generated owner belongs
        // to configuration: installation by name keeps configuration authoritative,
        // nothing needs reporting, and the configured definition is never rewritten
        // by a selection that cannot represent its definition-level fields.
        let generated_owner = self
            .integration
            .model_profile_overrides()
            .runtime_generated_profiles
            .contains(profile_name);
        if !generated_owner && self.provider_registry().profile(profile_name).is_some() {
            let overrides = self.integration.model_profile_overrides_mut();
            if agent_scoped {
                overrides
                    .agent_profiles
                    .insert(agent_id, profile_name.to_string());
            } else {
                overrides
                    .pane_profiles
                    .insert(pane_id.to_string(), profile_name.to_string());
            }
            return;
        }
        let (derived_name, materialized) =
            match self.derive_runtime_generated_model_profile(&selection.provider, &definition) {
                Ok(restored) => restored,
                Err(error) => {
                    if !agent_scoped {
                        self.integration
                            .model_profile_overrides_mut()
                            .pane_profiles
                            .remove(pane_id);
                    }
                    self.report_agent_model_identity_degradation(
                        pane_id,
                        profile_name,
                        &format!("re-materialization failed: {error}"),
                    );
                    return;
                }
            };
        if let Some(differences) =
            Self::agent_model_profile_identity_differences(&materialized, selection)
        {
            // The identity the child ran is what must survive, so a difference in
            // any captured field - including an option only the restore-side catalog
            // contributes - is reported rather than installed silently.
            self.report_agent_model_identity_degradation(
                pane_id,
                profile_name,
                &format!("re-materialized identity differs from the capture: {differences}"),
            );
            if !agent_scoped {
                self.integration
                    .model_profile_overrides_mut()
                    .pane_profiles
                    .remove(pane_id);
                return;
            }
        }
        let installed =
            if self.agent_model_profile_name_describes_selection(profile_name, selection) {
                // The captured name is authoritative: register it when it is free, so
                // the restored identity cannot depend on which names happen to be free in
                // this process. An entry that already describes this identity stays.
                match self.register_runtime_generated_model_profile(
                    profile_name,
                    &selection.provider,
                    definition,
                ) {
                    Ok(_) => profile_name.to_string(),
                    Err(error) => {
                        self.report_agent_model_identity_degradation(
                            pane_id,
                            profile_name,
                            &format!("captured name could not be registered: {error}"),
                        );
                        derived_name
                    }
                }
            } else {
                self.report_agent_model_identity_degradation(
                    pane_id,
                    profile_name,
                    "captured name already describes a different identity",
                );
                if let Err(error) = self.register_runtime_generated_model_profile(
                    &derived_name,
                    &selection.provider,
                    definition,
                ) {
                    self.report_agent_model_identity_degradation(
                        pane_id,
                        profile_name,
                        &format!("derived name could not be registered: {error}"),
                    );
                }
                derived_name
            };
        if agent_scoped {
            self.integration
                .model_profile_overrides_mut()
                .agent_profiles
                .insert(agent_id, installed.clone());
        } else {
            if self
                .provider_registry()
                .profile(&installed)
                .is_none_or(|profile| {
                    Self::agent_model_profile_identity_differences(profile, selection).is_some()
                })
            {
                self.integration
                    .model_profile_overrides_mut()
                    .pane_profiles
                    .remove(pane_id);
                self.report_agent_model_identity_degradation(
                    pane_id,
                    profile_name,
                    "installed profile does not reproduce the captured identity",
                );
                return;
            }
            self.integration
                .model_profile_overrides_mut()
                .pane_profiles
                .insert(pane_id.to_string(), installed.clone());
        }
        // A captured selection identifies a runtime-generated name, so the marker
        // must be restored with it: a later spawn inheriting this identity has to
        // capture the selection again.
        self.integration
            .model_profile_overrides_mut()
            .runtime_generated_profiles
            .insert(installed);
    }

    /// Reports whether one profile name is free or already describes the captured
    /// identity, so registering under it cannot displace another identity.
    fn agent_model_profile_name_describes_selection(
        &self,
        profile_name: &str,
        selection: &crate::storage::transcript::AgentModelProfileSelection,
    ) -> bool {
        self.provider_registry()
            .profile(profile_name)
            .is_none_or(|profile| {
                Self::agent_model_profile_identity_differences(profile, selection).is_none()
            })
    }

    /// Returns the captured identity fields one profile does not reproduce.
    ///
    /// `None` means the profile reproduces every captured field; otherwise the
    /// returned text names the differing fields so a degradation event is
    /// actionable rather than a bare warning.
    fn agent_model_profile_identity_differences(
        profile: &mez_agent::ModelProfile,
        selection: &crate::storage::transcript::AgentModelProfileSelection,
    ) -> Option<String> {
        let mut differing = Vec::new();
        if profile.provider != selection.provider {
            differing.push("provider");
        }
        if profile.model != selection.model {
            differing.push("model");
        }
        if profile.reasoning_profile != selection.reasoning_profile {
            differing.push("reasoning_profile");
        }
        if profile.latency_preference != selection.latency_preference {
            differing.push("latency_preference");
        }
        if profile.provider_options != selection.provider_options {
            differing.push("provider_options");
        }
        if let Some(capabilities) = selection.model_capabilities.as_ref()
            && profile.model_capabilities != *capabilities
        {
            differing.push("model_capabilities");
        }
        if let Some(multimodal_required) = selection.multimodal_required
            && profile.multimodal_required != multimodal_required
        {
            differing.push("multimodal_required");
        }
        if let Some(safety_tier) = selection.safety_tier.as_ref()
            && profile.safety_tier.as_ref() != Some(safety_tier)
        {
            differing.push("safety_tier");
        }
        (!differing.is_empty()).then(|| differing.join(","))
    }

    /// Reports one unrecoverable agent model identity degradation.
    ///
    /// The event mirrors the environment-evidence degradation shape so existing
    /// status consumers surface it without a new channel; the fallback resolution
    /// stays in place because model identity is not authority.
    fn report_agent_model_identity_degradation(
        &mut self,
        pane_id: &str,
        profile_name: &str,
        reason: &str,
    ) {
        let _ = self.append_lifecycle_event(
            crate::runtime::EventKind::AgentStatus,
            format!(
                r#"{{"pane_id":"{}","model_profile":"degraded","profile":"{}","reason":"{}"}}"#,
                crate::runtime::json_escape(pane_id),
                crate::runtime::json_escape(profile_name),
                crate::runtime::json_escape(reason)
            ),
        );
    }

    /// Loads and validates persisted pane-local settings before `/resume` mutates live state.
    pub(crate) fn prepare_agent_resume_state_for_conversation(
        &self,
        conversation_id: &str,
    ) -> Result<Option<PreparedAgentResumeState>> {
        let Some(store) = self.persistence.cloned_transcript_store() else {
            return Ok(None);
        };
        let mezzanine_session_id = self.session.id.as_str().to_string();
        let metadata = store
            .load_agent_session_metadata(&mezzanine_session_id)?
            .into_iter()
            .find(|metadata| metadata.conversation_id == conversation_id);
        let metadata = match metadata {
            Some(mut metadata) => {
                if let Some(allowed_actions) =
                    store.conversation_allowed_actions(conversation_id)?
                {
                    metadata.allowed_actions = Some(allowed_actions);
                }
                Some(metadata)
            }
            None => None,
        };
        self.prepare_agent_resume_state_from_metadata(metadata)
    }

    /// Validates worker-loaded saved-session metadata before actor-owned resume mutations.
    pub(crate) fn prepare_agent_resume_state_from_metadata(
        &self,
        metadata: Option<AgentSessionMetadata>,
    ) -> Result<Option<PreparedAgentResumeState>> {
        let project_scope = metadata
            .as_ref()
            .map(|metadata| {
                Self::runtime_project_scope_from_persisted_root(metadata.project_root.as_deref())
            })
            .transpose()?
            .flatten();
        self.prepare_agent_resume_state_from_metadata_with_project_scope(metadata, project_scope)
    }

    /// Validates worker-loaded metadata with an already resolved trusted project scope.
    pub(crate) fn prepare_agent_resume_state_from_metadata_with_project_scope(
        &self,
        metadata: Option<AgentSessionMetadata>,
        project_scope: Option<mez_agent::messaging::ProjectMembership>,
    ) -> Result<Option<PreparedAgentResumeState>> {
        let Some(metadata) = metadata else {
            return Ok(None);
        };
        metadata.validate()?;
        let root_routing_policy = metadata
            .root_routing_policy
            .as_deref()
            .map(|policy| {
                AutoSizingRoutingPolicy::parse(policy).ok_or_else(|| {
                    MezError::invalid_args("agent session metadata root routing policy is invalid")
                })
            })
            .transpose()?;
        let (permission_preset, approval_policy) = self
            .prepare_agent_permission_overrides_from_metadata(
                metadata.pane_permission_preset_override.as_deref(),
                metadata.pane_approval_policy_override.as_deref(),
                metadata.approval_policy.as_deref(),
            )?;
        Ok(Some(PreparedAgentResumeState {
            metadata,
            project_scope,
            root_routing_policy,
            permission_preset,
            approval_policy,
        }))
    }

    /// Restores the action catalog owned by a durable conversation, if present.
    ///
    /// Active pane metadata is replaced whenever a pane rebinds, while the
    /// catalog sidecar remains owned by the conversation. Legacy conversations
    /// have no sidecar catalog and continue to capture live configuration.
    pub(crate) fn restore_agent_conversation_allowed_actions(
        &mut self,
        pane_id: &str,
        conversation_id: &str,
    ) -> Result<()> {
        let Some(store) = self.persistence.cloned_transcript_store() else {
            return Ok(());
        };
        let Some(allowed_actions) = store.conversation_allowed_actions(conversation_id)? else {
            return Ok(());
        };
        self.agent_shell_store_mut()
            .restore_allowed_actions(pane_id, allowed_actions)?;
        Ok(())
    }

    /// Commits one previously validated saved-session metadata plan.
    ///
    /// The caller performs every fallible presentation, directory, and
    /// transcript-reference operation before entering this commit. Session
    /// lookup is therefore the final fallible boundary; all mutations below
    /// it are in-memory replacements that cannot expose a partial plan.
    pub(crate) fn commit_prepared_agent_resume_state(
        &mut self,
        pane_id: &str,
        conversation_id: &str,
        prepared: Option<PreparedAgentResumeState>,
    ) -> Result<()> {
        let Some(prepared) = prepared else {
            return Ok(());
        };
        let metadata = prepared.metadata;
        {
            let session = self
                .agent_shell_store_mut()
                .ensure_session(pane_id.to_string())?;
            session.prompt_cache_lineage_id = metadata.prompt_cache_lineage_id.clone();
            session.directive = metadata.directive.clone();
            session.allowed_actions = metadata.allowed_actions.clone();
        }
        if metadata.allowed_actions.is_none() {
            self.capture_agent_session_allowed_actions_for_pane(pane_id)?;
        }
        self.restore_pane_model_profile_identity(
            pane_id,
            metadata.pane_model_profile.as_deref(),
            metadata.pane_model_profile_selection.as_ref(),
        );
        self.set_agent_planning_enabled(pane_id, metadata.planning_enabled);
        self.set_agent_response_style(pane_id, metadata.response_style.clone());
        self.set_agent_routing_override(pane_id, metadata.routing_enabled);
        self.set_agent_root_routing_policy_override(pane_id, prepared.root_routing_policy);
        self.set_pane_permission_preset_override(pane_id, prepared.permission_preset);
        self.set_pane_approval_policy_override(pane_id, prepared.approval_policy);
        let token_usage_by_model = runtime_agent_token_usage_by_model_from_metadata(&metadata);
        self.merge_restored_agent_token_usage(conversation_id, pane_id, token_usage_by_model);
        self.restore_project_usage(conversation_id, pane_id, metadata.project_token_usage, true);
        self.restore_agent_context_usage(
            conversation_id,
            metadata.context_usage,
            metadata.context_usage_snapshot,
        );
        self.restore_agent_latest_request_usage(conversation_id, metadata.latest_request_usage);
        self.restore_steering_recovery(pane_id, conversation_id, &metadata.steering_recovery)?;
        Ok(())
    }

    /// Parses saved permission metadata without mutating live pane authority.
    fn prepare_agent_permission_overrides_from_metadata(
        &self,
        permission_preset: Option<&str>,
        approval_policy: Option<&str>,
        legacy_approval_policy: Option<&str>,
    ) -> Result<(Option<PermissionPreset>, Option<ApprovalPolicy>)> {
        let permission_preset = permission_preset
            .filter(|value| !value.trim().is_empty())
            .map(|value| {
                runtime_parse_permission_preset(value).map_err(|_| {
                    MezError::invalid_args("agent session metadata permission preset is invalid")
                })
            })
            .transpose()?;
        let mut approval_policy = approval_policy
            .filter(|value| !value.trim().is_empty())
            .map(|value| {
                runtime_parse_approval_policy(value).map_err(|_| {
                    MezError::invalid_args("agent session metadata approval policy is invalid")
                })
            })
            .transpose()?;
        if approval_policy.is_none()
            && let Some(legacy) = legacy_approval_policy.filter(|value| !value.trim().is_empty())
        {
            let requested = runtime_parse_approval_policy(legacy).map_err(|_| {
                MezError::invalid_args("agent session metadata approval policy is invalid")
            })?;
            if !matches!(
                compare_approval_policy_authority(
                    self.permission_policy().approval_policy,
                    requested
                ),
                PermissionAuthorityChange::Narrowing
            ) {
                approval_policy = Some(requested);
            }
        }
        Ok((permission_preset, approval_policy))
    }

    /// Drains transcript and prompt-history persistence through one runtime transition.
    pub(crate) fn drain_transcript_persistence_transition(&mut self) -> RuntimeTransition {
        self.retry_completion_publications();
        self.retry_steering_presentations();
        if self.steering_recovery_needs_publication() {
            let panes = self
                .agent_shell_store()
                .sessions()
                .map(|session| session.pane_id.clone())
                .collect::<Vec<_>>();
            for pane in panes {
                self.request_steering_presentation(&pane);
            }
        }
        if self.steering_recovery_needs_publication()
            && self.persistence.transcript_store().is_some()
        {
            self.publish_steering_recovery_checkpoint();
        }
        RuntimeTransition {
            applied: false,
            side_effects: self.persistence.take_transcript_effects(),
        }
    }

    /// Drains durable token-accounting appends through one runtime transition.
    pub(crate) fn drain_token_usage_persistence_transition(&mut self) -> RuntimeTransition {
        RuntimeTransition {
            applied: false,
            side_effects: self.persistence.take_token_usage_effects(),
        }
    }

    /// Drains actor-validated provider persistence through one runtime transition.
    pub(crate) fn drain_provider_settlement_transition(&mut self) -> RuntimeTransition {
        RuntimeTransition {
            applied: false,
            side_effects: self.persistence.take_provider_settlement_effects(),
        }
    }

    /// Retires provider settlement work still owned by the service, not a worker.
    pub(crate) fn retire_queued_provider_settlement(&mut self, turn_id: &str, generation: u64) {
        self.persistence
            .retire_queued_provider_settlement(turn_id, generation);
    }

    /// Drains configuration persistence through one transport-neutral runtime transition.
    pub(crate) fn drain_config_persistence_transition(&mut self) -> RuntimeTransition {
        RuntimeTransition {
            applied: false,
            side_effects: coalesce_config_persistence_effects(
                self.persistence.take_config_effects(),
            ),
        }
    }

    /// Reports accepted transient source left behind by a fitting transfer.
    pub(crate) fn deferred_service_dispatches_pending(&self) -> bool {
        self.persistence.deferred_transient_effects_pending()
            || self.presentation.deferred_dispatches_pending()
    }

    /// Drains all queued external work through one transport-neutral transition.
    #[cfg(test)]
    pub(crate) fn drain_deferred_effects_transition(&mut self) -> RuntimeTransition {
        self.drain_deferred_effects_transition_up_to(usize::MAX)
    }

    /// Transfers only transient dispatches covered by an already reserved budget.
    ///
    /// The serialized actor computes `limit` before extraction. Excess dispatches
    /// stay at their original owners, not a second recovery queue. Durable writes
    /// are independently admissible; transcript receipt enrollment therefore runs
    /// once at transfer and is never repeated by a restore/re-drain operation.
    /// Repaint remains optional under the actor's existing eviction contract.
    pub(crate) fn drain_deferred_effects_transition_up_to(
        &mut self,
        limit: usize,
    ) -> RuntimeTransition {
        let mut side_effects = self.drain_audit_persistence_transition().side_effects;
        side_effects.extend(self.drain_transcript_persistence_transition().side_effects);
        side_effects.extend(self.drain_token_usage_persistence_transition().side_effects);
        side_effects.extend(self.drain_provider_settlement_transition().side_effects);
        side_effects.extend(self.drain_config_persistence_transition().side_effects);
        side_effects.extend(self.drain_pane_pipe_persistence_transition().side_effects);
        // Rotate only between families, never within their immutable FIFO or
        // canonical pane-I/O order. A one-slot drain still gives each pending
        // family a turn even while an earlier family is continuously refilled.
        let start = if limit == usize::MAX {
            0
        } else {
            self.persistence.deferred_transient_family_cursor
        };
        let mut remaining = limit;
        for offset in 0..5 {
            let family = (start + offset) % 5;
            let effects = match family {
                0 => self.persistence.take_pane_io_effects_up_to(remaining),
                1 => self
                    .presentation
                    .take_agent_presentation_resize_dispatch_effects_up_to(remaining),
                2 => self.persistence.take_program_hook_effects_up_to(remaining),
                3 => {
                    self.drain_host_clipboard_read_transition_up_to(remaining)
                        .side_effects
                }
                _ => {
                    self.drain_status_pill_refresh_transition_up_to(remaining)
                        .side_effects
                }
            };
            if !effects.is_empty() {
                self.persistence.deferred_transient_family_cursor = (family + 1) % 5;
            }
            remaining = remaining.saturating_sub(effects.len());
            side_effects.extend(effects);
        }
        // Display retries above can install a source without another input or
        // cleanup mutation. Deliver their coalesced repaint in this same drain.
        side_effects.extend(self.presentation.take_deferred_render_effects());
        RuntimeTransition {
            applied: false,
            side_effects,
        }
    }
}
