//! Deferred execution for runtime slash commands that read stores or files.
//!
//! Prompt slash commands are applied inside the attached-client actor request, so
//! a command that walks a store or the filesystem parks the serialized actor for
//! the whole read while every other client keystroke, pane output chunk, and
//! provider event waits behind it. This module owns the off-actor half of that
//! split: the actor captures owned inputs while it still owns the pane, a worker
//! renders the outcome, and the actor applies it through the same display path
//! the inline lane used, so presentation stays byte-identical.
//!
//! Families move here one at a time. Static metadata permits only commands
//! with prepared inputs; live policy further restricts their admission.

use super::{
    AgentShellCommandOutcome, AgentShellVisibility, MezError, Result, RuntimeSessionService,
    lists::{runtime_agent_macro_catalog_body, runtime_agent_skill_catalog_body},
    runtime_agent_shell_command_response_json,
    shell::agent_shell_invalid_command_response_json,
};
use crate::runtime::{
    RuntimeAgentCommandAsyncOutcome, RuntimeAgentCommandAsyncWork, RuntimeAgentCommandDispatch,
    RuntimeAgentCommandLifecyclePhase, RuntimeAgentCommandPrepared,
    runtime_agent_shell_deferred_command_response_json, runtime_agent_shell_display_output,
    runtime_agent_shell_visibility,
};

/// Prepared-input family one moved slash command consumes off the actor.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RuntimeAgentCommandFamily {
    /// Loop parent source and stale-controller objective capture.
    LoopSource,
    /// Native cwd, project configuration and instruction preparation.
    NativeDirectory,
    /// Captured status diagnostics and rolling accounting history.
    Status,
    /// Durable external pane-view resets; no SQLite runs on the actor.
    ResetStatus,
    /// Catalog displays that walk the configured and project catalogs.
    Catalog,
    /// Provider credential status reads.
    AuthStatus,
    /// Local project issue reads.
    IssueStore,
    /// Local issue browser reads.
    IssueBrowser,
    /// Persistent-memory browser reads.
    MemoryBrowser,
    /// Pane transcript reads backing the context browser.
    ContextBrowser,
    /// Context-document reads.
    ContextDocument,
    /// Managed built-in skill syncs.
    BuiltinSkillSync,
    /// Saved-session catalog reads for the `/resume` picker.
    SavedSessionsBrowser,
    /// Direct saved-session resume reads and durable presentation replay input.
    DirectResume,
    /// Saved-fork publication and generation-safe compensation.
    SavedFork,
    /// Pane-local modified-file summaries.
    ModifiedFiles,
    /// Pending-approval browser reads.
    ApprovalsBrowser,
    /// Personality-table browser reads.
    PersonalitiesBrowser,
}

/// Returns the prepared-input family for one moved command.
///
/// The claim uses this as the prepared-input authority, and the guard test pins
/// every metadata-marked off-actor command to a family, so a name cannot be added without
/// prepared inputs and then be acknowledged and silently dropped at claim time.
pub(crate) fn off_actor_command_family(
    command: &str,
    input: &str,
) -> Option<RuntimeAgentCommandFamily> {
    match command {
        "loop" => Some(RuntimeAgentCommandFamily::LoopSource),
        "cd" => Some(RuntimeAgentCommandFamily::NativeDirectory),
        "status" | "agent-status" => Some(RuntimeAgentCommandFamily::Status),
        "reset-status" => Some(RuntimeAgentCommandFamily::ResetStatus),
        "list-skills" | "list-macros" => Some(RuntimeAgentCommandFamily::Catalog),
        "auth-status" => Some(RuntimeAgentCommandFamily::AuthStatus),
        "issue" => Some(RuntimeAgentCommandFamily::IssueStore),
        "show-issues" => Some(RuntimeAgentCommandFamily::IssueBrowser),
        "show-memories" => Some(RuntimeAgentCommandFamily::MemoryBrowser),
        "show-context" => Some(RuntimeAgentCommandFamily::ContextBrowser),
        "context-doc" => Some(RuntimeAgentCommandFamily::ContextDocument),
        "sync-builtin-skills" => Some(RuntimeAgentCommandFamily::BuiltinSkillSync),
        "resume" if super::resume::runtime_agent_resume_args_are_picker(input) => {
            Some(RuntimeAgentCommandFamily::SavedSessionsBrowser)
        }
        "resume" => Some(RuntimeAgentCommandFamily::DirectResume),
        "fork" => Some(RuntimeAgentCommandFamily::SavedFork),
        "list-modified-files" => Some(RuntimeAgentCommandFamily::ModifiedFiles),
        "show-approvals" => Some(RuntimeAgentCommandFamily::ApprovalsBrowser),
        "list-personalities" => Some(RuntimeAgentCommandFamily::PersonalitiesBrowser),
        _ => None,
    }
}

impl RuntimeSessionService {
    /// Starts one actor-owned claim for a deferred slash command.
    ///
    /// The generation is stamped by the actor that dispatches the work and
    /// compared when the outcome settles, so resubmitting the same command while
    /// an earlier attempt is still in flight cannot apply a stale display.
    pub(crate) fn begin_agent_command_claim(
        &mut self,
        pane_id: &str,
        conversation_id: &str,
    ) -> Result<u64> {
        self.agent
            .begin_agent_command_claim(pane_id, conversation_id)
    }

    /// Reports whether the pane prompt is owned by a deferred command.
    pub(crate) fn agent_command_is_active(&self, pane_id: &str) -> bool {
        self.agent.agent_command_is_active(pane_id)
    }

    /// Reports whether one prompt command may run through the deferred lane.
    ///
    /// The dispatcher owns this decision because part of it depends on live
    /// service state: an `/issue` read needs the store enabled and a resolvable
    /// database, and its mutating forms stay inline because they also invalidate
    /// prompt selector candidates on the actor. A command this refuses keeps the
    /// inline path, so the user still receives a synchronous body instead of an
    /// acknowledgement that nothing ever settles.
    pub(crate) fn should_defer_agent_shell_command(&self, command: &str, input: &str) -> bool {
        // Terminal admission already validated typed tokens and captured the
        // report. This alias has no slash grammar or agent-mode authority.
        if command == "agent-status" {
            return true;
        }
        // An unknown name defaults to Deferred for classification but must
        // never gain off-actor admission without explicit prepared inputs.
        if !super::disposition::command_execution_metadata(command)
            .is_some_and(|entry| entry.off_actor)
        {
            return false;
        }
        if super::disposition::runtime_agent_slash_command_disposition(command)
            != super::disposition::RuntimeAgentSlashCommandDisposition::Deferred
        {
            return false;
        }
        match command {
            "loop" => self.agent_source_preparation_uses_adapter(),
            "reset-status" => true,
            "status" => super::parse_slash_command(input)
                .ok()
                .flatten()
                .and_then(|slash| mez_agent::slash::parse_status_options(&slash.args).ok())
                .is_some_and(|options| options.extended),
            "issue" => {
                super::issues::runtime_issues_enabled(self)
                    && self.integration.config_root().is_some()
                    && super::issues::runtime_agent_issue_args_are_read_only(input)
            }
            "show-issues" => {
                super::issues::runtime_issues_enabled(self)
                    && self.integration.config_root().is_some()
                    && super::show_records::show_issues_args_are_browser_form(input)
            }
            "show-memories" => {
                self.runtime_persistent_memory_enabled()
                    && self.integration.config_root().is_some()
                    && super::show_records::show_memories_args_are_browser_form(input)
            }
            "show-context" => {
                self.persistence.transcript_store().is_some()
                    && super::show_records::show_context_args_are_browser_form(input)
            }
            "context-doc" => {
                self.integration.config_root().is_some()
                    && super::context_documents::runtime_agent_context_document_args_are_read_only(
                        input,
                    )
            }
            "sync-builtin-skills" => self.integration.config_root().is_some(),
            "resume" | "fork" => self.persistence.transcript_store().is_some(),
            "list-personalities" => {
                super::preferences::runtime_agent_list_personalities_args_are_empty(input)
            }
            _ => true,
        }
    }

    /// Queues one deferred slash command for off-actor execution.
    ///
    /// Acceptance performs only bounded ownership checks and queues worker work.
    /// Project-layer discovery and file reads must not delay the terminal-step
    /// acknowledgement; prompt admission and explicit configuration refreshes
    /// remain responsible for installing current project configuration.
    pub(crate) fn dispatch_deferred_agent_shell_command(
        &mut self,
        primary_client_id: &mez_core::ids::ClientId,
        pane_id: &str,
        command: &str,
        input: &str,
    ) -> Result<String> {
        // A direct resume replaces the pane conversation when it settles. It
        // therefore supersedes any queued command owned by the current
        // conversation before claiming the preparation worker, matching the
        // established replacement-command behavior for inline resume.
        if command == "resume" && !super::resume::runtime_agent_resume_args_are_picker(input) {
            self.agent.cancel_agent_command(pane_id);
        }
        let status_report = if matches!(command, "status" | "reset-status") {
            let slash = super::parse_slash_command(input)?
                .ok_or_else(|| MezError::invalid_args("status requires slash input"))?;
            if command == "reset-status" && !slash.args.trim().is_empty() {
                return Err(MezError::invalid_args("reset-status accepts no arguments"));
            }
            let options = mez_agent::slash::parse_status_options(&slash.args)
                .map_err(MezError::invalid_args)?;
            Some(self.prepare_status_report(primary_client_id, pane_id, options)?)
        } else {
            None
        };
        let conversation_id = if let Some(report) = &status_report {
            report.command_owner()
        } else {
            self.agent_shell_store()
                .get(pane_id)
                .map(|session| session.session_id.clone())
                .ok_or_else(|| MezError::invalid_state("agent shell session not found for pane"))?
        };
        let navigation = if command == "cd" {
            Some(self.capture_native_directory_work(pane_id, input)?)
        } else {
            None
        };
        let loop_source = if command == "loop" {
            // Share the existing finite history-reader pool. Its permit stays
            // with worker clones even after this logical command is cancelled.
            let permit = self.reserve_agent_source_preparation()?;
            Some(self.capture_loop_source_work(pane_id, input, Some(permit))?)
        } else {
            None
        };
        let claim_generation = self.begin_agent_command_claim(pane_id, &conversation_id)?;
        if let Some(source) = loop_source {
            self.agent
                .retain_loop_source_work(pane_id, claim_generation, source);
        }
        if let Some(navigation) = navigation {
            self.agent
                .retain_native_directory_work(pane_id, claim_generation, navigation);
        }
        if let Some(report) = status_report {
            self.retain_pending_status_report(pane_id, claim_generation, report);
        }
        self.presentation
            .push_pending_deferred_agent_command(RuntimeAgentCommandDispatch {
                primary_client_id: primary_client_id.clone(),
                pane_id: pane_id.to_string(),
                conversation_id,
                command: command.to_string(),
                input: input.to_string(),
                claim_generation,
            });
        Ok(runtime_agent_shell_deferred_command_response_json(
            pane_id, input, command,
        ))
    }

    /// Captures the owned inputs one deferred slash command may read.
    ///
    /// The claim re-checks the same guards the inline path applied inside the
    /// actor request (attached primary, visible agent prompt, current claim
    /// generation) and then copies exactly what the off-actor execution needs,
    /// so the worker never reaches into live service state. A claim that no
    /// longer matches answers `None` and the worker drops the dispatch.
    pub(crate) fn claim_agent_command_work(
        &mut self,
        _primary_client_id: &mez_core::ids::ClientId,
        pane_id: &str,
        command: &str,
        input: &str,
        claim_generation: u64,
        conversation_id: &str,
    ) -> Result<Option<RuntimeAgentCommandAsyncWork>> {
        let current_conversation = self
            .agent_shell_store()
            .get(pane_id)
            .filter(|session| session.visibility == AgentShellVisibility::Visible)
            .map(|session| session.session_id.as_str());
        if !matches!(command, "status" | "agent-status" | "reset-status")
            && current_conversation != Some(conversation_id)
        {
            self.take_pending_record_browser_overlay_claim_stack(pane_id, claim_generation);
            self.agent
                .cancel_matching_agent_command(pane_id, conversation_id, claim_generation);
            return Ok(None);
        }
        if !self.should_defer_agent_shell_command(command, input) {
            return self.fail_agent_command_before_claim(
                pane_id,
                conversation_id,
                command,
                input,
                claim_generation,
                "deferred command is no longer available",
            );
        }
        let Some(family) = off_actor_command_family(command, input) else {
            return self.fail_agent_command_before_claim(
                pane_id,
                conversation_id,
                command,
                input,
                claim_generation,
                "deferred command has no worker executor",
            );
        };
        // Each family names exactly what the worker may read; a command with no
        // family has no off-actor executor yet and keeps executing inline.
        let prepared = match family {
            RuntimeAgentCommandFamily::LoopSource => {
                let source = self
                    .agent
                    .loop_source_work(pane_id, claim_generation)
                    .ok_or_else(|| MezError::conflict("loop acceptance source is unavailable"))
                    .and_then(|source| self.validate_loop_source_work(&source).map(|_| source));
                match source {
                    Ok(source) => RuntimeAgentCommandPrepared::LoopSource(source),
                    Err(error) => {
                        return self.fail_agent_command_before_claim(
                            pane_id,
                            conversation_id,
                            command,
                            input,
                            claim_generation,
                            error.message(),
                        );
                    }
                }
            }
            RuntimeAgentCommandFamily::NativeDirectory => {
                match self.native_directory_work_for_claim(pane_id, claim_generation) {
                    Ok(work) => RuntimeAgentCommandPrepared::NativeDirectory(Box::new(work)),
                    Err(error) => {
                        return self.fail_agent_command_before_claim(
                            pane_id,
                            conversation_id,
                            command,
                            input,
                            claim_generation,
                            error.message(),
                        );
                    }
                }
            }
            RuntimeAgentCommandFamily::ResetStatus => {
                let Some(owner) = self.take_pending_status_report(pane_id, claim_generation) else {
                    return self.fail_agent_command_before_claim(
                        pane_id,
                        conversation_id,
                        command,
                        input,
                        claim_generation,
                        "reset acceptance snapshot unavailable",
                    );
                };
                if owner.client != *_primary_client_id || !self.status_report_is_current(&owner) {
                    self.agent.cancel_matching_agent_command(
                        pane_id,
                        conversation_id,
                        claim_generation,
                    );
                    return Ok(None);
                }
                let reset = match self.prepare_external_usage_reset(pane_id) {
                    Ok(reset) => reset,
                    Err(error) => {
                        return self.fail_agent_command_before_claim(
                            pane_id,
                            conversation_id,
                            command,
                            input,
                            claim_generation,
                            error.message(),
                        );
                    }
                };
                RuntimeAgentCommandPrepared::ResetStatus {
                    owner: Box::new(owner),
                    reset: Box::new(reset),
                }
            }
            RuntimeAgentCommandFamily::Status => {
                let Some(report) = self.take_pending_status_report(pane_id, claim_generation)
                else {
                    return self.fail_agent_command_before_claim(
                        pane_id,
                        conversation_id,
                        command,
                        input,
                        claim_generation,
                        "status acceptance snapshot unavailable",
                    );
                };
                if report.client != *_primary_client_id || !self.status_report_is_current(&report) {
                    self.agent.cancel_matching_agent_command(
                        pane_id,
                        conversation_id,
                        claim_generation,
                    );
                    return Ok(None);
                }
                RuntimeAgentCommandPrepared::Status(Box::new(report))
            }
            RuntimeAgentCommandFamily::Catalog => RuntimeAgentCommandPrepared::Catalog {
                config_root: self
                    .integration
                    .config_root()
                    .map(std::path::Path::to_path_buf),
                project_root: self.trusted_skill_project_root_for_pane(pane_id),
            },
            RuntimeAgentCommandFamily::AuthStatus => RuntimeAgentCommandPrepared::AuthStatus {
                providers: self
                    .provider_registry()
                    .providers()
                    .keys()
                    .cloned()
                    .collect(),
                auth_store: self.auth_store().cloned(),
            },
            RuntimeAgentCommandFamily::IssueStore => {
                let Some(config_root) = self
                    .integration
                    .config_root()
                    .map(std::path::Path::to_path_buf)
                else {
                    return self.fail_agent_command_before_claim(
                        pane_id,
                        conversation_id,
                        command,
                        input,
                        claim_generation,
                        "configured issue store is no longer available",
                    );
                };
                let working_directory = self
                    .agent_effective_working_directory(pane_id)
                    .unwrap_or_else(|| config_root.clone());
                RuntimeAgentCommandPrepared::IssueStore {
                    database_path: super::issues::runtime_issue_database_path(self, &config_root),
                    project: crate::storage::issues::project_key_for_working_directory(
                        working_directory,
                    ),
                }
            }
            RuntimeAgentCommandFamily::IssueBrowser => {
                let Some(config_root) = self
                    .integration
                    .config_root()
                    .map(std::path::Path::to_path_buf)
                else {
                    return self.fail_agent_command_before_claim(
                        pane_id,
                        conversation_id,
                        command,
                        input,
                        claim_generation,
                        "configured issue browser is no longer available",
                    );
                };
                let working_directory = self
                    .agent_effective_working_directory(pane_id)
                    .unwrap_or_else(|| config_root.clone());
                RuntimeAgentCommandPrepared::IssueBrowser {
                    database_path: super::issues::runtime_issue_database_path(self, &config_root),
                    project: crate::storage::issues::project_key_for_working_directory(
                        working_directory,
                    ),
                }
            }
            RuntimeAgentCommandFamily::MemoryBrowser => {
                let Some(config_root) = self
                    .integration
                    .config_root()
                    .map(std::path::Path::to_path_buf)
                else {
                    return self.fail_agent_command_before_claim(
                        pane_id,
                        conversation_id,
                        command,
                        input,
                        claim_generation,
                        "configured memory browser is no longer available",
                    );
                };
                RuntimeAgentCommandPrepared::MemoryBrowser {
                    config_root,
                    pane_scope: self.runtime_remember_scope_for_pane(pane_id),
                }
            }
            RuntimeAgentCommandFamily::ContextBrowser => {
                let Some(store) = self.persistence.cloned_transcript_store() else {
                    return self.fail_agent_command_before_claim(
                        pane_id,
                        conversation_id,
                        command,
                        input,
                        claim_generation,
                        "transcript store is no longer available",
                    );
                };
                let Some(conversation_id) = self
                    .agent_shell_store()
                    .get(pane_id)
                    .map(|session| session.session_id.clone())
                else {
                    return self.fail_agent_command_before_claim(
                        pane_id,
                        conversation_id,
                        command,
                        input,
                        claim_generation,
                        "owning conversation is no longer available",
                    );
                };
                RuntimeAgentCommandPrepared::ContextBrowser {
                    store,
                    conversation_id,
                    pane_id: pane_id.to_string(),
                }
            }
            RuntimeAgentCommandFamily::ContextDocument => {
                let Some(config_root) = self
                    .integration
                    .config_root()
                    .map(std::path::Path::to_path_buf)
                else {
                    return self.fail_agent_command_before_claim(
                        pane_id,
                        conversation_id,
                        command,
                        input,
                        claim_generation,
                        "configured context document store is no longer available",
                    );
                };
                let project = self.context_document_project_for_pane(pane_id, &config_root);
                RuntimeAgentCommandPrepared::ContextDocument {
                    config_root,
                    project,
                }
            }
            RuntimeAgentCommandFamily::BuiltinSkillSync => {
                let Some(config_root) = self
                    .integration
                    .config_root()
                    .map(std::path::Path::to_path_buf)
                else {
                    return self.fail_agent_command_before_claim(
                        pane_id,
                        conversation_id,
                        command,
                        input,
                        claim_generation,
                        "configured skill store is no longer available",
                    );
                };
                RuntimeAgentCommandPrepared::BuiltinSkillSync { config_root }
            }
            RuntimeAgentCommandFamily::SavedSessionsBrowser => {
                let Some(store) = self.persistence.cloned_transcript_store() else {
                    return self.fail_agent_command_before_claim(
                        pane_id,
                        conversation_id,
                        command,
                        input,
                        claim_generation,
                        "saved-session store is no longer available",
                    );
                };
                let directory = self
                    .agent_effective_working_directory(pane_id)
                    .and_then(|path| {
                        crate::storage::transcript::saved_session_project_root(Some(
                            &path.to_string_lossy(),
                        ))
                    });
                RuntimeAgentCommandPrepared::SavedSessionsBrowser {
                    store,
                    directory,
                    limit: self.saved_session_page_limit(),
                    prompt_width: self.saved_session_prompt_width(),
                    title_policy: self.agent_session_title_policy(),
                }
            }
            RuntimeAgentCommandFamily::DirectResume => {
                let Some(store) = self.persistence.cloned_transcript_store() else {
                    return self.fail_agent_command_before_claim(
                        pane_id,
                        conversation_id,
                        command,
                        input,
                        claim_generation,
                        "saved-session store is no longer available",
                    );
                };
                let Some(agent_session) = self.agent_shell_store().get(pane_id).cloned() else {
                    return self.fail_agent_command_before_claim(
                        pane_id,
                        conversation_id,
                        command,
                        input,
                        claim_generation,
                        "agent shell session is no longer available",
                    );
                };
                let size = self
                    .agent_pane_screen(pane_id)
                    .or_else(|| self.process_pane_screen(pane_id))
                    .map(|screen| screen.size())
                    .or_else(|| self.find_pane_descriptor(pane_id).map(|pane| pane.size))
                    .ok_or_else(|| MezError::invalid_state("agent resume pane is unavailable"))?;
                let selector = super::parse_slash_command(input)?
                    .ok_or_else(|| {
                        MezError::invalid_args("resume command must be a slash command")
                    })?
                    .args
                    .split_whitespace()
                    .next()
                    .ok_or_else(|| MezError::invalid_args("resume command requires a session"))?
                    .to_string();
                let presentation_source_revision =
                    (!matches!(selector.as_str(), "--latest" | "latest")).then(|| {
                        self.presentation
                            .agent_presentation_source_revision(&selector)
                    });
                RuntimeAgentCommandPrepared::DirectResume {
                    store,
                    selector,
                    projection: Box::new(crate::runtime::RuntimeDirectResumeProjectionWork {
                        budget: self.capture_runtime_budget_resume(pane_id)?,
                        pane_id: pane_id.to_string(),
                        size,
                        session: self.session().clone(),
                        socket_path: self.session.socket_path().to_path_buf(),
                        created_at_unix_seconds: self.session.created_at_unix_seconds,
                        presentation_settings: self.presentation.settings.clone(),
                        history_limit: self.terminal_history_limit(),
                        history_rotate_lines: self.terminal_history_rotate_lines(),
                        agent_session,
                        mezzanine_session_id: self.session.id.as_str().to_string(),
                        working_directory: self.agent_effective_working_directory(pane_id),
                        presentation_source_revision,
                    }),
                }
            }
            RuntimeAgentCommandFamily::SavedFork => {
                match self.prepare_saved_fork_work(_primary_client_id, pane_id, input) {
                    Ok(fork) => RuntimeAgentCommandPrepared::SavedFork(Box::new(fork)),
                    Err(error) => {
                        return self.fail_agent_command_before_claim(
                            pane_id,
                            conversation_id,
                            command,
                            input,
                            claim_generation,
                            error.message(),
                        );
                    }
                }
            }
            RuntimeAgentCommandFamily::ModifiedFiles => {
                RuntimeAgentCommandPrepared::ModifiedFiles {
                    files: self.retained_agent_modified_files(pane_id).cloned(),
                }
            }
            RuntimeAgentCommandFamily::ApprovalsBrowser => {
                RuntimeAgentCommandPrepared::ApprovalsBrowser {
                    approvals: self
                        .blocked_approvals()
                        .pending()
                        .into_iter()
                        .cloned()
                        .collect(),
                }
            }
            RuntimeAgentCommandFamily::PersonalitiesBrowser => {
                let pane_selection = self
                    .integration
                    .agent_personality_selections()
                    .get(pane_id)
                    .map(String::as_str)
                    .filter(|profile_id| {
                        self.integration
                            .agent_personality_profiles()
                            .contains_key(*profile_id)
                    })
                    .map(str::to_string);
                let selected = self
                    .agent_selected_personality_profile_id(pane_id)
                    .map(str::to_string);
                let profiles = self
                    .integration
                    .agent_personality_profiles()
                    .iter()
                    .map(|(id, profile)| (id.clone(), profile.clone()))
                    .collect();
                RuntimeAgentCommandPrepared::PersonalitiesBrowser {
                    profiles,
                    selected,
                    pane_selection,
                }
            }
        };
        if !self
            .agent
            .claim_agent_command(pane_id, conversation_id, claim_generation)
        {
            return Ok(None);
        }
        #[cfg(test)]
        let (deferred_agent_command_started, deferred_agent_command_release) =
            self.integration.deferred_agent_command_probe();
        Ok(Some(RuntimeAgentCommandAsyncWork {
            pane_id: pane_id.to_string(),
            conversation_id: conversation_id.to_string(),
            command: command.to_string(),
            input: input.to_string(),
            claim_generation,
            display_theme: self.ui_theme().clone(),
            display_width: usize::from(self.session.authoritative_size.columns).max(1),
            display_wrap_column_cap: self.terminal_agent_wrap_column_cap(),
            #[cfg(test)]
            deferred_agent_command_started,
            #[cfg(test)]
            deferred_agent_command_release,
            #[cfg(test)]
            deferred_agent_command_completion: self
                .integration
                .deferred_agent_command_completion_probe(),
            prepared,
        }))
    }

    /// Settles an accepted command that became unusable before worker claim.
    fn fail_agent_command_before_claim(
        &mut self,
        pane_id: &str,
        conversation_id: &str,
        command: &str,
        input: &str,
        command_id: u64,
        message: &str,
    ) -> Result<Option<RuntimeAgentCommandAsyncWork>> {
        self.take_pending_record_browser_overlay_claim_stack(pane_id, command_id);
        if !self
            .agent
            .claim_agent_command(pane_id, conversation_id, command_id)
        {
            return Ok(None);
        }
        let body = agent_shell_invalid_command_response_json(
            pane_id,
            input,
            &MezError::invalid_state(format!("{command}: {message}")),
        );
        let result = self.apply_deferred_agent_shell_response_body(pane_id, &body);
        self.agent.settle_agent_command(
            pane_id,
            conversation_id,
            command_id,
            RuntimeAgentCommandLifecyclePhase::Failed,
        );
        result?;
        Ok(None)
    }

    /// Executes one claimed deferred slash command off actor ownership.
    ///
    /// The function is deliberately static: the worker must not be able to reach
    /// live service state, so everything it may read arrives in `work`. It
    /// returns the same response body the inline lane produced for the same
    /// catalog, which is what makes the completion presentation byte-identical.
    pub(crate) fn execute_deferred_agent_command(
        work: &RuntimeAgentCommandAsyncWork,
    ) -> RuntimeAgentCommandAsyncOutcome {
        let body = match &work.prepared {
            RuntimeAgentCommandPrepared::LoopSource(source) => {
                return match source.execute() {
                    Ok(read) => RuntimeAgentCommandAsyncOutcome::LoopSource(Box::new(read)),
                    Err(error) => RuntimeAgentCommandAsyncOutcome::Failed {
                        message: error.message().into(),
                        kind: error.kind(),
                    },
                };
            }
            RuntimeAgentCommandPrepared::NativeDirectory(navigation) => {
                return match navigation.prepare() {
                    Ok(read) => RuntimeAgentCommandAsyncOutcome::NativeDirectory(Box::new(read)),
                    Err(error) => RuntimeAgentCommandAsyncOutcome::Failed {
                        message: error.message().to_string(),
                        kind: error.kind(),
                    },
                };
            }
            RuntimeAgentCommandPrepared::ResetStatus { reset, .. } => match reset.execute() {
                Ok(()) => "pane_token_usage_reset=true durable=true".to_string(),
                Err(error) => {
                    return RuntimeAgentCommandAsyncOutcome::Failed {
                        message: error.message().to_string(),
                        kind: error.kind(),
                    };
                }
            },
            RuntimeAgentCommandPrepared::Status(report) => match report.render() {
                Ok(body) => body,
                Err(error) => {
                    return RuntimeAgentCommandAsyncOutcome::Failed {
                        message: error.message().to_string(),
                        kind: error.kind(),
                    };
                }
            },
            RuntimeAgentCommandPrepared::Catalog {
                config_root,
                project_root,
            } => match work.command.as_str() {
                "list-skills" => runtime_agent_skill_catalog_body(
                    &crate::integrations::skills::discover_skill_catalog(
                        config_root.as_deref(),
                        project_root.as_deref(),
                    ),
                ),
                "list-macros" => runtime_agent_macro_catalog_body(
                    &crate::integrations::macros::discover_macro_catalog(
                        config_root.as_deref(),
                        project_root.as_deref(),
                    ),
                ),
                other => {
                    return RuntimeAgentCommandAsyncOutcome::Failed {
                        message: format!(
                            "deferred catalog command `{other}` has no off-actor executor"
                        ),
                        kind: crate::error::MezErrorKind::InvalidState,
                    };
                }
            },
            RuntimeAgentCommandPrepared::AuthStatus {
                providers,
                auth_store,
            } => {
                match super::status::runtime_agent_auth_status_body(providers, auth_store.as_ref())
                {
                    Ok(body) => body,
                    Err(error) => {
                        return RuntimeAgentCommandAsyncOutcome::Failed {
                            message: error.message().to_string(),
                            kind: error.kind(),
                        };
                    }
                }
            }
            RuntimeAgentCommandPrepared::IssueStore {
                database_path,
                project,
            } => {
                match super::issues::runtime_agent_issue_read_body(
                    database_path.clone(),
                    project,
                    &work.input,
                ) {
                    Ok(body) => body,
                    Err(error) => {
                        return RuntimeAgentCommandAsyncOutcome::Failed {
                            message: error.message().to_string(),
                            kind: error.kind(),
                        };
                    }
                }
            }
            RuntimeAgentCommandPrepared::IssueBrowser {
                database_path,
                project,
            } => {
                return match super::show_records::read_issue_browser(
                    database_path.clone(),
                    project.clone(),
                    &work.input,
                ) {
                    Ok(read) => {
                        let outcome = AgentShellCommandOutcome::Display {
                            command: "show-issues".to_string(),
                            body: read.markdown,
                        };
                        RuntimeAgentCommandAsyncOutcome::RecordBrowser {
                            body: runtime_agent_shell_command_response_json(
                                &work.pane_id,
                                &work.input,
                                Some(&outcome),
                            ),
                            command: "show-issues".to_string(),
                            browser: Box::new(read.browser),
                            source: read.source,
                        }
                    }
                    Err(error) => RuntimeAgentCommandAsyncOutcome::Failed {
                        message: error.message().to_string(),
                        kind: error.kind(),
                    },
                };
            }
            RuntimeAgentCommandPrepared::ContextBrowser {
                store,
                conversation_id,
                pane_id,
            } => {
                return match super::show_records::read_context_browser_for_command(
                    store,
                    conversation_id,
                    pane_id,
                    &work.input,
                ) {
                    Ok(read) => {
                        let outcome = AgentShellCommandOutcome::Display {
                            command: "show-context".to_string(),
                            body: read.markdown,
                        };
                        RuntimeAgentCommandAsyncOutcome::RecordBrowser {
                            body: runtime_agent_shell_command_response_json(
                                &work.pane_id,
                                &work.input,
                                Some(&outcome),
                            ),
                            command: "show-context".to_string(),
                            browser: Box::new(read.browser),
                            source: read.source,
                        }
                    }
                    Err(error) => RuntimeAgentCommandAsyncOutcome::Failed {
                        message: error.message().to_string(),
                        kind: error.kind(),
                    },
                };
            }
            RuntimeAgentCommandPrepared::MemoryBrowser {
                config_root,
                pane_scope,
            } => {
                return match super::show_records::read_memory_browser(
                    config_root.clone(),
                    pane_scope.clone(),
                    &work.input,
                ) {
                    Ok(read) => {
                        let outcome = AgentShellCommandOutcome::Display {
                            command: "show-memories".to_string(),
                            body: read.markdown,
                        };
                        RuntimeAgentCommandAsyncOutcome::RecordBrowser {
                            body: runtime_agent_shell_command_response_json(
                                &work.pane_id,
                                &work.input,
                                Some(&outcome),
                            ),
                            command: "show-memories".to_string(),
                            browser: Box::new(read.browser),
                            source: read.source,
                        }
                    }
                    Err(error) => RuntimeAgentCommandAsyncOutcome::Failed {
                        message: error.message().to_string(),
                        kind: error.kind(),
                    },
                };
            }
            RuntimeAgentCommandPrepared::ContextDocument {
                config_root,
                project,
            } => {
                match super::context_documents::runtime_agent_context_document_read_body(
                    config_root,
                    project,
                    &work.input,
                ) {
                    Ok(body) => body,
                    Err(error) => {
                        return RuntimeAgentCommandAsyncOutcome::Failed {
                            message: error.message().to_string(),
                            kind: error.kind(),
                        };
                    }
                }
            }
            RuntimeAgentCommandPrepared::BuiltinSkillSync { config_root } => {
                return match super::lists::runtime_agent_builtin_skill_sync_body(config_root) {
                    Ok(body) => {
                        let outcome = AgentShellCommandOutcome::Mutated {
                            command: "sync-builtin-skills".to_string(),
                            body,
                            visibility: AgentShellVisibility::Visible,
                        };
                        RuntimeAgentCommandAsyncOutcome::Response {
                            body: runtime_agent_shell_command_response_json(
                                &work.pane_id,
                                &work.input,
                                Some(&outcome),
                            ),
                        }
                    }
                    Err(error) => RuntimeAgentCommandAsyncOutcome::Failed {
                        message: error.message().to_string(),
                        kind: error.kind(),
                    },
                };
            }
            RuntimeAgentCommandPrepared::SavedSessionsBrowser {
                store,
                directory,
                limit,
                prompt_width,
                title_policy,
            } => {
                return match super::resume::runtime_agent_saved_sessions_browser(
                    store,
                    directory.as_deref(),
                    crate::storage::transcript::SavedSessionLifecycleFilter::Active,
                    false,
                    None,
                    None,
                    *limit,
                    *prompt_width,
                    *title_policy,
                ) {
                    Ok(browser) => {
                        let page = browser.render_page();
                        let outcome = AgentShellCommandOutcome::Display {
                            command: "resume".to_string(),
                            body: page.raw_markdown,
                        };
                        RuntimeAgentCommandAsyncOutcome::RecordBrowser {
                            body: runtime_agent_shell_command_response_json(
                                &work.pane_id,
                                &work.input,
                                Some(&outcome),
                            ),
                            command: "resume".to_string(),
                            browser: Box::new(browser),
                            source: Some(
                                super::resume::runtime_agent_saved_sessions_overlay_source(
                                    directory.clone(),
                                    *limit,
                                ),
                            ),
                        }
                    }
                    Err(error) => RuntimeAgentCommandAsyncOutcome::Failed {
                        message: error.message().to_string(),
                        kind: error.kind(),
                    },
                };
            }
            RuntimeAgentCommandPrepared::DirectResume {
                store,
                selector,
                projection,
            } => {
                return match super::resume::read_direct_resume(store, selector, Some(projection)) {
                    Ok(read) => RuntimeAgentCommandAsyncOutcome::DirectResume {
                        store: store.clone(),
                        read: Box::new(read),
                    },
                    Err(error) => RuntimeAgentCommandAsyncOutcome::Failed {
                        message: error.message().to_string(),
                        kind: error.kind(),
                    },
                };
            }
            RuntimeAgentCommandPrepared::SavedFork(fork) => {
                return match super::resume::read_saved_fork(fork) {
                    Ok(read) => {
                        RuntimeAgentCommandAsyncOutcome::SavedFork(std::sync::Arc::new(read))
                    }
                    Err(error) => RuntimeAgentCommandAsyncOutcome::Failed {
                        message: error.message().to_string(),
                        kind: error.kind(),
                    },
                };
            }
            RuntimeAgentCommandPrepared::ModifiedFiles { files } => {
                super::lists::runtime_agent_modified_files_body(files.as_ref())
            }
            RuntimeAgentCommandPrepared::ApprovalsBrowser { approvals } => {
                return match super::show_records::runtime_agent_approval_args(&work.input).and_then(
                    |active| {
                        super::show_records::runtime_agent_approval_browser(
                            approvals.clone(),
                            active.as_deref(),
                        )
                    },
                ) {
                    Ok(browser) => {
                        let page = browser.render_page();
                        let outcome = AgentShellCommandOutcome::Display {
                            command: "show-approvals".to_string(),
                            body: page.raw_markdown,
                        };
                        RuntimeAgentCommandAsyncOutcome::RecordBrowser {
                            body: runtime_agent_shell_command_response_json(
                                &work.pane_id,
                                &work.input,
                                Some(&outcome),
                            ),
                            command: "show-approvals".to_string(),
                            browser: Box::new(browser),
                            source: Some(
                                crate::runtime::service_state::RuntimeRecordBrowserOverlaySource::Approvals,
                            ),
                        }
                    }
                    Err(error) => RuntimeAgentCommandAsyncOutcome::Failed {
                        message: error.message().to_string(),
                        kind: error.kind(),
                    },
                };
            }
            RuntimeAgentCommandPrepared::PersonalitiesBrowser {
                profiles,
                selected,
                pane_selection,
            } => {
                return match super::preferences::runtime_agent_personality_browser(
                    profiles,
                    selected.as_deref(),
                    pane_selection.as_deref(),
                ) {
                    Ok(browser) => {
                        let page = browser.render_page();
                        let outcome = AgentShellCommandOutcome::Display {
                            command: "list-personalities".to_string(),
                            body: page.raw_markdown,
                        };
                        RuntimeAgentCommandAsyncOutcome::RecordBrowser {
                            body: runtime_agent_shell_command_response_json(
                                &work.pane_id,
                                &work.input,
                                Some(&outcome),
                            ),
                            command: "list-personalities".to_string(),
                            browser: Box::new(browser),
                            source: Some(
                                crate::runtime::service_state::RuntimeRecordBrowserOverlaySource::Personalities {
                                    pane_id: work.pane_id.clone(),
                                },
                            ),
                        }
                    }
                    Err(error) => RuntimeAgentCommandAsyncOutcome::Failed {
                        message: error.message().to_string(),
                        kind: error.kind(),
                    },
                };
            }
        };
        let outcome = AgentShellCommandOutcome::Display {
            command: work.command.clone(),
            body,
        };
        RuntimeAgentCommandAsyncOutcome::Response {
            body: runtime_agent_shell_command_response_json(
                &work.pane_id,
                &work.input,
                Some(&outcome),
            ),
        }
    }

    /// Builds the immutable display projection for one deferred command outcome.
    ///
    /// The command worker owns response parsing, Markdown layout, and line
    /// construction against the theme and width captured when it claimed the
    /// command. The actor only validates the pane-owned claim and installs this
    /// already-resolved result.
    pub(crate) fn project_deferred_agent_command_outcome(
        work: &RuntimeAgentCommandAsyncWork,
        outcome: RuntimeAgentCommandAsyncOutcome,
    ) -> Result<RuntimeAgentCommandAsyncOutcome> {
        let (body, failed, record_browser) = match outcome {
            source @ RuntimeAgentCommandAsyncOutcome::LoopSource(_) => return Ok(source),
            navigation @ RuntimeAgentCommandAsyncOutcome::NativeDirectory(_) => {
                return Ok(navigation);
            }
            RuntimeAgentCommandAsyncOutcome::Response { body } => (body, false, None),
            RuntimeAgentCommandAsyncOutcome::Failed { message, kind } => (
                RuntimeSessionService::deferred_agent_command_failure_body(work, &message, kind),
                true,
                None,
            ),
            RuntimeAgentCommandAsyncOutcome::RecordBrowser {
                body,
                command,
                browser,
                source,
            } => (body, false, Some((command, browser, source))),
            direct_resume @ RuntimeAgentCommandAsyncOutcome::DirectResume { .. } => {
                return Ok(direct_resume);
            }
            fork @ RuntimeAgentCommandAsyncOutcome::SavedFork(_) => return Ok(fork),
            projected @ RuntimeAgentCommandAsyncOutcome::Projected { .. } => return Ok(projected),
        };
        let hide_prompt = runtime_agent_shell_visibility(&body).as_deref() == Some("hidden");
        let display_output = runtime_agent_shell_display_output(
            &body,
            &work.display_theme,
            work.display_width,
            work.display_wrap_column_cap,
        )?;
        Ok(RuntimeAgentCommandAsyncOutcome::Projected {
            display_output,
            hide_prompt,
            failed,
            record_browser,
        })
    }

    /// Applies one settled deferred slash command outcome on the actor.
    ///
    /// Stale outcomes are dropped: the pane's current claim generation must still
    /// match the dispatched one, so an earlier attempt cannot overwrite a display
    /// the user asked for again. A failure is reported through the same
    /// invalid-command response path the inline lane used.
    /// Pre-adoption resume freshness refusal becomes a typed `Failed` outcome:
    /// `Ok(true)` means its diagnostic and terminal phase were recorded, not
    /// that resume succeeded. Transaction, persistence and rollback errors
    /// remain `Err`; the worker must not hide actor/channel loss either.
    ///
    /// A pane that was hidden or closed while the worker ran also drops its
    /// display: the prompt that asked for it no longer exists, and the claim
    /// refuses work for a pane whose agent prompt is not visible, matching the
    /// submit-time guard the inline lane applied.
    pub(crate) fn complete_agent_command_work(
        &mut self,
        work: &RuntimeAgentCommandAsyncWork,
        outcome: RuntimeAgentCommandAsyncOutcome,
    ) -> Result<bool> {
        if let RuntimeAgentCommandAsyncOutcome::SavedFork(read) = outcome {
            return self.adopt_saved_fork_command(work, &read);
        }
        if matches!(work.prepared, RuntimeAgentCommandPrepared::SavedFork(_))
            && !self.persistence.transcript_uses_adapter()
            && matches!(
                outcome,
                RuntimeAgentCommandAsyncOutcome::Response { .. }
                    | RuntimeAgentCommandAsyncOutcome::Projected { failed: false, .. }
            )
        {
            // Direct-service callers have no adapter. The worker has released
            // the target lease, and binding persistence cannot depend on whether
            // the source display claim was cancelled after successful adoption.
            self.checkpoint_agent_session_metadata()?;
        }
        let report = match &work.prepared {
            RuntimeAgentCommandPrepared::Status(report) => Some(report),
            RuntimeAgentCommandPrepared::ResetStatus { owner, .. } => Some(owner),
            _ => None,
        };
        if let Some(report) = report {
            if !self.status_report_is_current(report) {
                self.agent.cancel_matching_agent_command(
                    &work.pane_id,
                    &work.conversation_id,
                    work.claim_generation,
                );
                return Ok(false);
            }
            self.presentation.activate_client_state(&report.client);
            if report.terminal {
                return self.complete_terminal_status_report(work, report, outcome);
            }
        }
        let current_conversation = self
            .agent_shell_store()
            .get(&work.pane_id)
            .map(|session| session.session_id.as_str());
        if !matches!(
            work.prepared,
            RuntimeAgentCommandPrepared::Status(_)
                | RuntimeAgentCommandPrepared::ResetStatus { .. }
        ) && current_conversation != Some(work.conversation_id.as_str())
        {
            self.take_pending_record_browser_overlay_claim_stack(
                &work.pane_id,
                work.claim_generation,
            );
            self.agent.cancel_matching_agent_command(
                &work.pane_id,
                &work.conversation_id,
                work.claim_generation,
            );
            return Ok(false);
        }
        let claimed = self.agent.agent_command_is_claimed(
            &work.pane_id,
            &work.conversation_id,
            work.claim_generation,
        );
        if !claimed {
            self.take_pending_record_browser_overlay_claim_stack(
                &work.pane_id,
                work.claim_generation,
            );
            return Ok(false);
        }
        let outcome = if let RuntimeAgentCommandPrepared::ResetStatus { reset, .. } = &work.prepared
            && !matches!(
                outcome,
                RuntimeAgentCommandAsyncOutcome::Failed { .. }
                    | RuntimeAgentCommandAsyncOutcome::Projected { failed: true, .. }
            ) {
            match self.complete_external_usage_reset(reset) {
                Ok(()) => outcome,
                Err(error) => RuntimeAgentCommandAsyncOutcome::Failed {
                    message: error.message().to_owned(),
                    kind: error.kind(),
                },
            }
        } else {
            outcome
        };
        let outcome = if let RuntimeAgentCommandAsyncOutcome::LoopSource(read) = outcome {
            self.loop_source_command_response(work, &read)
        } else {
            outcome
        };
        let outcome = if let RuntimeAgentCommandAsyncOutcome::NativeDirectory(read) = outcome {
            self.native_directory_command_response(work, &read)
        } else {
            outcome
        };
        // Only pre-adoption freshness refusal becomes a local terminal outcome.
        // No resume effects have run, and the original claim was checked above.
        // Transaction, rollback, persistence and actor/channel errors still
        // propagate; never replay a potentially partially applied command.
        let outcome = match outcome {
            RuntimeAgentCommandAsyncOutcome::DirectResume { store, read } => {
                match self.validate_direct_resume_projection(&work.pane_id, &store, &read) {
                    Ok(()) => RuntimeAgentCommandAsyncOutcome::DirectResume { store, read },
                    Err(error) => RuntimeAgentCommandAsyncOutcome::Failed {
                        message: error.message().to_owned(),
                        kind: error.kind(),
                    },
                }
            }
            outcome => outcome,
        };
        let is_failure = matches!(outcome, RuntimeAgentCommandAsyncOutcome::Failed { .. });
        let parent_browser_stack = self
            .take_pending_record_browser_overlay_claim_stack(&work.pane_id, work.claim_generation);
        let body = match outcome {
            RuntimeAgentCommandAsyncOutcome::LoopSource(_) => {
                unreachable!("loop source adoption converted above")
            }
            RuntimeAgentCommandAsyncOutcome::NativeDirectory(_) => {
                unreachable!("native directory adoption converted above")
            }
            RuntimeAgentCommandAsyncOutcome::Response { body } => body,
            RuntimeAgentCommandAsyncOutcome::SavedFork(_) => {
                unreachable!("fork adoption handled above")
            }
            RuntimeAgentCommandAsyncOutcome::Failed { message, kind } => {
                RuntimeSessionService::deferred_agent_command_failure_body(work, &message, kind)
            }
            RuntimeAgentCommandAsyncOutcome::DirectResume { store, read } => {
                let resume = self.execute_agent_shell_resume_command_with_read(
                    &work.pane_id,
                    store,
                    *read,
                    true,
                );
                let outcome = match resume {
                    Ok(outcome) => outcome,
                    Err(error) => {
                        self.agent.settle_agent_command(
                            &work.pane_id,
                            &work.conversation_id,
                            work.claim_generation,
                            RuntimeAgentCommandLifecyclePhase::Failed,
                        );
                        return Err(error);
                    }
                };
                runtime_agent_shell_command_response_json(
                    &work.pane_id,
                    &work.input,
                    Some(&outcome),
                )
            }
            RuntimeAgentCommandAsyncOutcome::RecordBrowser {
                body,
                command,
                browser,
                source,
            } => {
                // The inline lane installed the browser overlay before it returned
                // the page body, so the deferred lane installs it with the same
                // call and then applies the body through the same display path.
                self.register_pending_record_browser_overlay_with_stack(
                    &work.pane_id,
                    &command,
                    *browser,
                    source,
                    parent_browser_stack,
                );
                body
            }
            RuntimeAgentCommandAsyncOutcome::Projected {
                display_output,
                hide_prompt,
                failed,
                record_browser,
            } => {
                if let Some((command, browser, source)) = record_browser {
                    self.register_pending_record_browser_overlay_with_stack(
                        &work.pane_id,
                        &command,
                        *browser,
                        source,
                        parent_browser_stack,
                    );
                }
                if let Err(error) = self.apply_deferred_agent_shell_display_output(
                    &work.pane_id,
                    display_output,
                    hide_prompt,
                ) {
                    self.agent.settle_agent_command(
                        &work.pane_id,
                        &work.conversation_id,
                        work.claim_generation,
                        RuntimeAgentCommandLifecyclePhase::Failed,
                    );
                    return Err(error);
                }
                if !self.agent.settle_agent_command(
                    &work.pane_id,
                    &work.conversation_id,
                    work.claim_generation,
                    if failed {
                        RuntimeAgentCommandLifecyclePhase::Failed
                    } else {
                        RuntimeAgentCommandLifecyclePhase::Completed
                    },
                ) {
                    return Ok(false);
                }
                return Ok(true);
            }
        };
        if let Err(error) = self.apply_deferred_agent_shell_response_body(&work.pane_id, &body) {
            self.agent.settle_agent_command(
                &work.pane_id,
                &work.conversation_id,
                work.claim_generation,
                RuntimeAgentCommandLifecyclePhase::Failed,
            );
            return Err(error);
        }
        let phase = if is_failure {
            RuntimeAgentCommandLifecyclePhase::Failed
        } else {
            RuntimeAgentCommandLifecyclePhase::Completed
        };
        if !self.agent.settle_agent_command(
            &work.pane_id,
            &work.conversation_id,
            work.claim_generation,
            phase,
        ) {
            return Ok(false);
        }
        Ok(true)
    }

    /// Builds the invalid-command response body for one deferred failure.
    ///
    /// The inline lane reports the error kind it received, so the deferred lane
    /// carries that kind through the outcome and renders the same code instead of
    /// normalizing every failure to `invalid_state`.
    pub(crate) fn deferred_agent_command_failure_body(
        work: &RuntimeAgentCommandAsyncWork,
        message: &str,
        kind: crate::error::MezErrorKind,
    ) -> String {
        agent_shell_invalid_command_response_json(
            &work.pane_id,
            &work.input,
            &MezError::new(kind, message),
        )
    }

    /// Runs every queued deferred slash command through the worker lane.
    ///
    /// The production worker claims, executes, and settles through actor
    /// requests; focused tests drive the same three steps in-process so they can
    /// assert the applied body without standing up the async runtime client.
    #[cfg(test)]
    pub(crate) fn run_pending_deferred_agent_command_for_tests(
        &mut self,
    ) -> Result<Option<String>> {
        let mut last_body = None;
        for dispatch in self.take_pending_deferred_agent_commands() {
            let Some(work) = self.claim_agent_command_work(
                &dispatch.primary_client_id,
                &dispatch.pane_id,
                &dispatch.command,
                &dispatch.input,
                dispatch.claim_generation,
                &dispatch.conversation_id,
            )?
            else {
                continue;
            };
            let outcome = RuntimeSessionService::execute_deferred_agent_command(&work);
            let outcome = if let RuntimeAgentCommandAsyncOutcome::LoopSource(read) = outcome {
                self.loop_source_command_response(&work, &read)
            } else {
                outcome
            };
            let outcome = if let RuntimeAgentCommandAsyncOutcome::SavedFork(read) = outcome {
                let adoption = self.adopt_saved_fork_command(&work, &read);
                Self::finish_saved_fork_worker(&read, adoption)
            } else {
                outcome
            };
            let outcome = if let RuntimeAgentCommandAsyncOutcome::NativeDirectory(read) = outcome {
                self.native_directory_command_response(&work, &read)
            } else {
                outcome
            };
            let body = match outcome {
                RuntimeAgentCommandAsyncOutcome::LoopSource(_) => {
                    unreachable!("loop source adoption converted above")
                }
                RuntimeAgentCommandAsyncOutcome::NativeDirectory(_) => {
                    unreachable!("native directory adoption converted above")
                }
                RuntimeAgentCommandAsyncOutcome::SavedFork(_) => {
                    unreachable!("fork adoption settled above")
                }
                RuntimeAgentCommandAsyncOutcome::DirectResume { store, read } => {
                    let outcome = self.execute_agent_shell_resume_command_with_read(
                        &work.pane_id,
                        store,
                        *read,
                        true,
                    )?;
                    if !self.agent.settle_agent_command(
                        &work.pane_id,
                        &work.conversation_id,
                        work.claim_generation,
                        RuntimeAgentCommandLifecyclePhase::Completed,
                    ) {
                        continue;
                    }
                    last_body = Some(runtime_agent_shell_command_response_json(
                        &work.pane_id,
                        &work.input,
                        Some(&outcome),
                    ));
                    continue;
                }
                RuntimeAgentCommandAsyncOutcome::Response { ref body } => body.clone(),
                RuntimeAgentCommandAsyncOutcome::RecordBrowser { ref body, .. } => body.clone(),
                RuntimeAgentCommandAsyncOutcome::Failed { ref message, kind } => {
                    RuntimeSessionService::deferred_agent_command_failure_body(&work, message, kind)
                }
                RuntimeAgentCommandAsyncOutcome::Projected { .. } => {
                    panic!("the direct executor must return an unprojected command outcome")
                }
            };
            if !self.complete_agent_command_work(&work, outcome)? {
                continue;
            }
            last_body = Some(body);
        }
        Ok(last_body)
    }

    /// Returns the retained lifecycle phase for one pane in focused tests.
    #[cfg(test)]
    pub(crate) fn agent_command_lifecycle_phase_for_tests(
        &self,
        pane_id: &str,
    ) -> Option<RuntimeAgentCommandLifecyclePhase> {
        self.agent.agent_command_lifecycle_phase_for_tests(pane_id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime::commands::disposition::{
        RuntimeAgentSlashCommandDisposition, runtime_agent_slash_command_disposition,
    };

    /// Verifies every command the executor runs off the actor is also classified
    /// deferred, so the two lists cannot drift apart.
    #[test]
    fn runtime_agent_off_actor_commands_are_classified_deferred() {
        for command in crate::runtime::commands::disposition::COMMAND_EXECUTION_METADATA
            .iter()
            .filter(|entry| entry.off_actor)
            .map(|entry| entry.name)
        {
            assert!(
                off_actor_command_family(command, "/resume").is_some(),
                "`{command}` is dispatched off actor, so it must have prepared inputs"
            );
            assert_eq!(
                runtime_agent_slash_command_disposition(command),
                RuntimeAgentSlashCommandDisposition::Deferred,
                "`{command}` runs off the actor, so the disposition classifier must defer it"
            );
        }
    }

    /// Verifies a deferred failure keeps the error kind it carried.
    ///
    /// The inline lane reports the kind it received from the failing read; the
    /// deferred lane must render the same code instead of normalizing every
    /// failure to `invalid_state`, or the two lanes would disagree about how a
    /// credential or config error is reported.
    #[test]
    fn runtime_agent_deferred_failure_keeps_the_carried_error_kind() {
        let work = RuntimeAgentCommandAsyncWork {
            pane_id: "%1".to_string(),
            conversation_id: "conversation-1".to_string(),
            command: "auth-status".to_string(),
            input: "/auth-status".to_string(),
            claim_generation: 1,
            display_theme: mez_mux::theme::UiTheme::default(),
            display_width: 80,
            display_wrap_column_cap: 80,
            deferred_agent_command_started: None,
            deferred_agent_command_release: None,
            deferred_agent_command_completion: None,
            prepared: RuntimeAgentCommandPrepared::AuthStatus {
                providers: Vec::new(),
                auth_store: None,
            },
        };
        let body = RuntimeSessionService::deferred_agent_command_failure_body(
            &work,
            "credential store is unreadable",
            crate::error::MezErrorKind::Io,
        );
        assert!(
            body.contains("internal_error"),
            "an io failure must keep the code the inline lane reported: {body}"
        );
        assert!(body.contains("credential store is unreadable"), "{body}");
        assert!(
            !body.contains("invalid_state"),
            "the deferred lane must not normalize the error code: {body}"
        );
    }

    /// Verifies the catalog executor renders the same body the inline lane
    /// returned, which is what keeps the deferred presentation byte-identical.
    #[test]
    fn runtime_agent_deferred_catalog_matches_the_inline_body() {
        let catalog = crate::integrations::skills::discover_skill_catalog(None, None);
        let work = RuntimeAgentCommandAsyncWork {
            pane_id: "%1".to_string(),
            conversation_id: "conversation-1".to_string(),
            command: "list-skills".to_string(),
            input: "/list-skills".to_string(),
            claim_generation: 1,
            display_theme: mez_mux::theme::UiTheme::default(),
            display_width: 80,
            display_wrap_column_cap: 80,
            deferred_agent_command_started: None,
            deferred_agent_command_release: None,
            deferred_agent_command_completion: None,
            prepared: RuntimeAgentCommandPrepared::Catalog {
                config_root: None,
                project_root: None,
            },
        };
        let expected = runtime_agent_shell_command_response_json(
            &work.pane_id,
            &work.input,
            Some(&AgentShellCommandOutcome::Display {
                command: "list-skills".to_string(),
                body: runtime_agent_skill_catalog_body(&catalog),
            }),
        );
        let RuntimeAgentCommandAsyncOutcome::Response { body } =
            RuntimeSessionService::execute_deferred_agent_command(&work)
        else {
            panic!("the catalog executor must produce a response body");
        };
        assert_eq!(
            body, expected,
            "the deferred catalog body must match the inline body byte for byte"
        );
    }

    /// Verifies worker projection retains the separately captured agent wrap cap
    /// when the terminal is wider than product-owned command rows may occupy.
    #[test]
    fn runtime_agent_deferred_projection_uses_captured_wrap_cap() {
        let work = RuntimeAgentCommandAsyncWork {
            pane_id: "%1".to_string(),
            conversation_id: "conversation-1".to_string(),
            command: "show-issues".to_string(),
            input: "/show-issues".to_string(),
            claim_generation: 1,
            display_theme: mez_mux::theme::UiTheme::default(),
            display_width: 120,
            display_wrap_column_cap: 24,
            deferred_agent_command_started: None,
            deferred_agent_command_release: None,
            deferred_agent_command_completion: None,
            prepared: RuntimeAgentCommandPrepared::Catalog {
                config_root: None,
                project_root: None,
            },
        };
        let body = r#"{"kind":"display","command":"show-issues","content_type":"text/markdown; charset=utf-8","presentation":"pager","body":"| Field | Value |\n| --- | --- |\n| description | alpha beta gamma delta epsilon zeta |"}"#;
        let expected = runtime_agent_shell_display_output(
            body,
            &work.display_theme,
            work.display_width,
            work.display_wrap_column_cap,
        )
        .unwrap();
        let RuntimeAgentCommandAsyncOutcome::Projected {
            display_output: projected,
            ..
        } = RuntimeSessionService::project_deferred_agent_command_outcome(
            &work,
            RuntimeAgentCommandAsyncOutcome::Response {
                body: body.to_string(),
            },
        )
        .unwrap()
        else {
            panic!("worker projection must produce a prepared display output");
        };
        let (
            crate::runtime::RuntimeAgentShellDisplayOutput::Overlay(projected),
            crate::runtime::RuntimeAgentShellDisplayOutput::Overlay(expected),
        ) = (projected, expected)
        else {
            panic!("explicit pager response must remain an overlay");
        };
        assert_eq!(projected, expected);
    }
}
