//! Agent-shell saved-session resume and fork transaction helpers.
//!
//! This module keeps `/resume` transcript replay logic out of the broader
//! command dispatcher. It owns saved-session browsing, directory restoration,
//! transcript display fallback formatting, and durable session naming. Fork
//! storage runs on the existing command worker, which retains exact target
//! generation and mutation ownership through actor-only pane adoption. Unknown
//! replies or teardown retain history; only proven safe non-adoption compensates.

use super::{
    AgentShellCommandOutcome, MezError, PathBuf, Result, RuntimeSessionService, SplitDirection,
    TranscriptEntry, TranscriptRole, current_unix_seconds, json_escape, parse_slash_command,
    runtime_fit_status_line, runtime_markdown_table, session_state_name, shell_command_from_argv,
    unix_seconds_to_rfc3339,
};
mod fork;
pub(super) use fork::read_saved_fork;
pub(crate) use fork::{SavedForkRead, SavedForkWork};

use base64::Engine;
use mez_agent::transcript::ConversationSummary;
use mez_mux::readline::ReadlineEdit;
use mez_mux::record_browser::{RecordBrowser, RecordBrowserRecord};

use crate::runtime::RuntimeDirectResumeRead;
use crate::runtime::service_state::RuntimeRecordBrowserOverlaySource;
use crate::session_title::{SessionTitle, SessionTitlePolicy, resolve_saved_session_title};
use crate::storage::transcript::{
    AgentTranscriptStore, SavedAgentSession, SavedSessionLifecycleFilter, SavedSessionPageAnchor,
    SavedSessionQuery,
};

/// Maximum saved transcript entries to render when `/resume` has no presentation log.
const AGENT_RESUME_TRANSCRIPT_REPLAY_ENTRIES: usize = 64;
/// Maximum transcript bytes to read for `/resume` fallback replay.
const AGENT_RESUME_TRANSCRIPT_REPLAY_BYTES: u64 = 2 * 1024 * 1024;

/// Reads one direct-resume target without accessing runtime-owned state.
pub(crate) fn read_direct_resume(
    store: &AgentTranscriptStore,
    selector: &str,
    projection_work: Option<&crate::runtime::RuntimeDirectResumeProjectionWork>,
) -> Result<crate::runtime::RuntimeDirectResumeRead> {
    read_direct_resume_with_budget(store, selector, projection_work, |id| {
        projection_work
            .map(|work| work.budget.prepare(store, id))
            .transpose()
            .map(Option::flatten)
    })
}

/// Prepares the budget owner before locking and retains the checked transcript
/// snapshot through either form of actor adoption.
fn read_direct_resume_with_budget(
    store: &AgentTranscriptStore,
    selector: &str,
    projection_work: Option<&crate::runtime::RuntimeDirectResumeProjectionWork>,
    prepare_budget: impl FnOnce(
        &str,
    ) -> Result<
        Option<crate::runtime::agent::token_budget::RuntimeBudgetRestore>,
    >,
) -> Result<crate::runtime::RuntimeDirectResumeRead> {
    let conversation_id = match selector {
        "--latest" | "latest" => store
            .latest_root_session()?
            .map(|session| session.summary.conversation_id)
            .ok_or_else(|| {
                MezError::new(
                    crate::error::MezErrorKind::NotFound,
                    "no saved agent sessions are available",
                )
            })?,
        conversation_id => conversation_id.to_string(),
    };
    // Accounting preflight takes the same conversation lock internally, so it
    // must precede the replay snapshot lock rather than recursively acquire it.
    let budget = prepare_budget(&conversation_id)?;
    // Discovery and transcript metadata must be read after acquiring the same
    // lease as fork adoption. A reader queued behind compensation must not keep
    // a pre-lock saved-session snapshot and later bind deleted/replaced history.
    let snapshot = store.lock_direct_resume_replay_snapshot(&conversation_id)?;
    let snapshot_lock = snapshot.lease;
    let presentation_entries = snapshot.presentation_entries;
    let transcript_position = snapshot.position;
    let saved = store.saved_session(&conversation_id)?.ok_or_else(|| {
        MezError::new(
            crate::error::MezErrorKind::NotFound,
            "conversation transcript not found",
        )
    })?;
    if saved.archived_at_unix_seconds.is_some() {
        return Err(MezError::invalid_state(
            "archived conversation must be restored before it can be resumed",
        ));
    }
    if saved.summary.entries > 0 && transcript_position.logical_high_water == 0 {
        return Err(MezError::invalid_state(
            "resumed conversation is missing required transcript history",
        ));
    }
    let subagent_lineage = store.conversation_subagent_lineage(&conversation_id)?;
    if saved.conversation_kind == mez_agent::AgentConversationKind::Subagent
        && subagent_lineage.is_none()
    {
        return Err(MezError::invalid_state(
            "subagent conversation cannot resume without durable lineage",
        ));
    }
    let entries = if saved.summary.entries == 0 {
        Vec::new()
    } else {
        store.inspect_recent(
            &conversation_id,
            AGENT_RESUME_TRANSCRIPT_REPLAY_ENTRIES,
            AGENT_RESUME_TRANSCRIPT_REPLAY_BYTES,
        )?
    };
    let previous_checkpoint_records = projection_work
        .map(|work| store.load_agent_session_metadata(&work.mezzanine_session_id))
        .transpose()?
        .unwrap_or_default();
    let allowed_actions = store.conversation_allowed_actions(&conversation_id)?;
    let mut resume_metadata = previous_checkpoint_records
        .iter()
        .find(|metadata| metadata.conversation_id == conversation_id)
        .cloned();
    if let Some(metadata) = resume_metadata.as_mut()
        && let Some(allowed_actions) = allowed_actions.clone()
    {
        metadata.allowed_actions = Some(allowed_actions);
    }
    let prepared_project_scope = projection_work
        .map(|work| runtime_direct_resume_project_scope(resume_metadata.as_ref(), work))
        .transpose()?
        .flatten();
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
    let presentation_lock = Some(std::sync::Arc::new(snapshot_lock));
    let resume_directory_available = runtime_resume_directory_from_summary(&saved.summary)
        .or_else(|| runtime_resume_directory_from_entries(&entries))
        .is_some_and(|directory| PathBuf::from(directory).is_dir());
    let projection = projection_work
        .map(|work| {
            build_direct_resume_projection(
                work,
                &saved,
                &entries,
                &presentation_entries,
                prompt_history.clone(),
                transcript_position,
            )
        })
        .transpose()?;
    let has_durable_presentation = !presentation_entries.is_empty();
    let presentation_entries = projection.is_none().then_some(presentation_entries);
    Ok(crate::runtime::RuntimeDirectResumeRead {
        budget,
        transcript_position,
        prepared_objective: store.effective_persisted_objective(&conversation_id)?,
        restored_model_identity: store.conversation_model_identity(&conversation_id)?,
        primary_display_name: store.conversation_primary_display_name(&conversation_id)?,
        has_durable_presentation,
        presentation_entries,
        presentation_lock,
        conversation_id,
        saved,
        subagent_lineage,
        entries,
        previous_checkpoint_records,
        resume_metadata,
        allowed_actions,
        prepared_project_scope,
        resume_directory_available,
        projection,
    })
}

/// Resolves the trusted resume scope without accessing live actor state.
fn runtime_direct_resume_project_scope(
    metadata: Option<&mez_agent::transcript::AgentSessionMetadata>,
    work: &crate::runtime::RuntimeDirectResumeProjectionWork,
) -> Result<Option<mez_agent::messaging::ProjectMembership>> {
    if let Some(project_root) = metadata.and_then(|metadata| metadata.project_root.as_deref()) {
        let canonical_root = std::fs::canonicalize(project_root).map_err(|error| {
            MezError::invalid_state(format!(
                "persisted project root cannot be canonicalized: {error}"
            ))
        })?;
        return Ok(Some(
            mez_agent::messaging::ProjectMembership::from_canonical_root(canonical_root),
        ));
    }
    let Some(working_directory) = work.working_directory.as_ref() else {
        return Ok(None);
    };
    let root = crate::security::project::discover_project_root(working_directory);
    Ok(std::fs::canonicalize(root)
        .ok()
        .map(mez_agent::messaging::ProjectMembership::from_canonical_root))
}

/// Renders the complete resumed terminal state without accessing live runtime
/// ownership. The actor later validates the captured renderer inputs before it
/// installs this single candidate as part of its authority transaction.
fn build_direct_resume_projection(
    work: &crate::runtime::RuntimeDirectResumeProjectionWork,
    saved: &SavedAgentSession,
    entries: &[TranscriptEntry],
    presentation_entries: &[crate::storage::transcript::AgentPresentationEntry],
    prompt_history: Vec<mez_mux::readline::ReadlineHistoryEntry>,
    transcript_position: mez_agent::AgentTranscriptPosition,
) -> Result<crate::runtime::RuntimeDirectResumeProjection> {
    let mut projection = RuntimeSessionService::for_agent_presentation_projection(
        work.session.clone(),
        work.socket_path.clone(),
        work.created_at_unix_seconds,
        work.presentation_settings.clone(),
        work.history_limit,
        work.history_rotate_lines,
    )?;
    let mut target_session = work.agent_session.clone();
    target_session.session_id = saved.summary.conversation_id.clone();
    target_session.conversation_kind = saved.conversation_kind;
    target_session.transcript_entries = transcript_position.active_raw_entries;
    target_session.transcript_high_water = transcript_position.logical_high_water;
    target_session.running_turn_id = None;
    target_session.allowed_actions = None;
    projection
        .agent_shell_store_mut()
        .restore_session(&work.pane_id, target_session)?;
    projection.set_agent_pane_screen(
        work.pane_id.clone(),
        saved.summary.conversation_id.clone(),
        mez_terminal::TerminalScreen::new_with_history_config(
            work.size,
            work.history_limit,
            work.history_rotate_lines,
        )?,
    );
    if !projection
        .replay_agent_presentation_entries_to_terminal_buffer(&work.pane_id, presentation_entries)?
    {
        projection.replay_agent_transcript_fallback_to_terminal_buffer(
            &work.pane_id,
            RuntimeSessionService::runtime_resume_transcript_presentation(
                &saved.summary.conversation_id,
                saved.summary.entries,
                entries,
            ),
            false,
        )?;
    }
    let screen = projection
        .agent_pane_screen(&work.pane_id)
        .cloned()
        .ok_or_else(|| MezError::invalid_state("direct resume projection screen disappeared"))?;
    Ok(crate::runtime::RuntimeDirectResumeProjection {
        screen,
        steering_receipt_ids: projection
            .replayed_steering_receipt_ids(&work.pane_id, &saved.summary.conversation_id),
        prompt_history,
        size: work.size,
        presentation_settings: work.presentation_settings.clone(),
        history_limit: work.history_limit,
        history_rotate_lines: work.history_rotate_lines,
        presentation_source_revision: work.presentation_source_revision,
    })
}

/// Returns the saved working directory from transcript context entries.
///
/// # Parameters
/// - `entries`: The durable transcript entries for one conversation.
fn runtime_resume_directory_from_entries(entries: &[TranscriptEntry]) -> Option<String> {
    let mut project_root = None;
    for entry in entries {
        for line in entry.content.lines() {
            if let Some(value) = line
                .strip_prefix("cwd=")
                .or_else(|| line.strip_prefix("working_directory="))
                && !value.trim().is_empty()
            {
                return Some(value.trim().to_string());
            }
            if project_root.is_none()
                && let Some(value) = line.strip_prefix("project_root=")
                && !value.trim().is_empty()
            {
                project_root = Some(value.trim().to_string());
            }
        }
    }
    project_root
}

/// Returns the saved working directory from bounded conversation metadata.
fn runtime_resume_directory_from_summary(summary: &ConversationSummary) -> Option<String> {
    summary
        .directory
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(ToOwned::to_owned)
}

/// Formats saved system transcript metadata for human resume replay.
///
/// # Parameters
/// - `content`: The saved system transcript entry body.
fn runtime_resume_system_display_content(content: &str) -> String {
    if matches!(
        mez_agent::TranscriptContextEvent::from_transcript_content(content),
        Some(
            mez_agent::TranscriptContextEvent::ExecutionBlock { .. }
                | mez_agent::TranscriptContextEvent::McpCatalogSnapshot { .. }
                | mez_agent::TranscriptContextEvent::McpCompactionEpoch
        )
    ) {
        return String::new();
    }
    let entry = TranscriptEntry {
        conversation_id: "resume-display".to_string(),
        sequence: 1,
        created_at_unix_seconds: 1,
        role: TranscriptRole::System,
        turn_id: "resume-display".to_string(),
        agent_id: "agent-resume-display".to_string(),
        pane_id: "%resume-display".to_string(),
        content: content.to_string(),
    };
    runtime_resume_directory_from_entries(&[entry])
        .map(|directory| format!("Session directory: {directory}"))
        .unwrap_or_else(|| content.to_string())
}

/// Escapes user-assigned names without extending the UUID command link.
fn escape_session_name_for_markdown(name: &str) -> String {
    name.chars()
        .flat_map(|character| {
            if matches!(character, '\\' | '`' | '*' | '_' | '[' | ']' | '<' | '>') {
                vec!['\\', character]
            } else {
                vec![character]
            }
        })
        .collect()
}

/// Returns the policy-derived display title for one saved-session row.
///
/// A manual name never hides the policy-selected source, so this metadata stays
/// populated for named rows too. An unnamed row reuses the already resolved row
/// title, which keeps the row label and the `Name` column consistent.
fn derived_session_title(
    session: &SavedAgentSession,
    resolved: Option<&SessionTitle>,
    policy: SessionTitlePolicy,
) -> Option<String> {
    match session.name.as_deref().map(str::trim) {
        Some(name) if !name.is_empty() => crate::session_title::resolve_session_title(
            None,
            policy,
            session.generated_title.as_deref(),
            session.objective_title.as_deref(),
            session.summary.initial_prompt.as_deref(),
            session.summary.latest_user_prompt.as_deref(),
        )
        .map(|title| title.text),
        _ => resolved.map(|title| title.text.clone()),
    }
}

impl RuntimeSessionService {
    /// Inspects, sets, or clears the current conversation's durable objective.
    ///
    /// This command is intentionally runtime-backed: it requires a durable
    /// conversation and synchronizes the authenticated pane identity in MMP as
    /// soon as a user selection changes.
    pub(super) fn execute_agent_shell_objective_command(
        &mut self,
        pane_id: &str,
        input: &str,
    ) -> Result<AgentShellCommandOutcome> {
        let invocation = parse_slash_command(input)?
            .ok_or_else(|| MezError::invalid_args("objective command must be a slash command"))?;
        let arguments = invocation.args.trim();
        let session = self
            .agent_shell_store()
            .get(pane_id)
            .ok_or_else(|| MezError::invalid_state("agent shell session not found for pane"))?;
        if session.ephemeral {
            return Err(MezError::invalid_state(
                "ephemeral agent sessions cannot set objectives",
            ));
        }
        let conversation_id = session.session_id.clone();
        let visibility = session.visibility;
        let store = self
            .persistence
            .cloned_transcript_store()
            .ok_or_else(|| MezError::invalid_state("transcript persistence is unavailable"))?;
        if arguments.is_empty() {
            let user_objective = store.user_objective(&conversation_id)?;
            let published =
                mez_core::ids::AgentId::opaque(format!("agent-{pane_id}")).and_then(|agent_id| {
                    self.message_service()
                        .registered_identity(&agent_id)
                        .and_then(|identity| identity.objective.clone())
                });
            return Ok(AgentShellCommandOutcome::Display {
                command: "objective".to_string(),
                body: format!(
                    "conversation_id={} source={} objective={}",
                    conversation_id,
                    if user_objective.is_some() {
                        "user"
                    } else if published.is_some() {
                        "automatic"
                    } else {
                        "none"
                    },
                    user_objective
                        .or(published)
                        .unwrap_or_else(|| "not set".to_string())
                ),
            });
        }
        if arguments == "--clear" {
            self.integration.prompt_policy_epoch.advance();
            let changed = store.save_user_objective(&conversation_id, None)?;
            self.sync_runtime_agent_objectives_for_conversation(&conversation_id, None)?;
            return Ok(AgentShellCommandOutcome::Mutated {
                command: "objective".to_string(),
                body: format!(
                    "conversation_id={} source=automatic cleared={changed}",
                    conversation_id
                ),
                visibility,
            });
        }
        if arguments.starts_with("--") {
            return Err(MezError::invalid_args("usage: /objective [<text>|--clear]"));
        }
        let objective = mez_agent::messaging::normalize_objective(arguments)?;
        self.integration.prompt_policy_epoch.advance();
        let changed = store.save_user_objective(&conversation_id, Some(&objective))?;
        self.sync_runtime_agent_objectives_for_conversation(&conversation_id, Some(&objective))?;
        Ok(AgentShellCommandOutcome::Mutated {
            command: "objective".to_string(),
            body: format!(
                "conversation_id={} source=user changed={} objective={}",
                conversation_id, changed, objective
            ),
            visibility,
        })
    }

    /// Assigns or replaces the user-assigned display name for the current
    /// conversation.
    ///
    /// `/name-session --ephemeral <name>` assigns a real name that is excluded
    /// from the named-first picker ranking, while a plain
    /// `/name-session <name>` assigns or promotes a durable preferred name.
    pub(super) fn execute_agent_shell_name_session_command(
        &mut self,
        pane_id: &str,
        input: &str,
    ) -> Result<AgentShellCommandOutcome> {
        let invocation = parse_slash_command(input)?.ok_or_else(|| {
            MezError::invalid_args("name-session command must be a slash command")
        })?;
        let arguments = invocation.args.trim();
        if arguments.is_empty() {
            return Err(MezError::invalid_args(
                "usage: /name-session [--ephemeral] <name>|--clear",
            ));
        }
        let ephemeral_prefix = arguments
            .strip_prefix("--ephemeral")
            .filter(|remainder| remainder.is_empty() || remainder.starts_with(char::is_whitespace));
        let (ephemeral, name) = match ephemeral_prefix {
            Some(remainder) => (true, remainder.trim()),
            None => (false, arguments),
        };
        let clear_requested = name == "--clear";
        let flag_requested = name
            .split_whitespace()
            .any(|argument| argument.starts_with("--"));
        if name.is_empty() || (flag_requested && (!clear_requested || ephemeral)) {
            return Err(MezError::invalid_args(
                "usage: /name-session [--ephemeral] <name>|--clear",
            ));
        }
        let session = self
            .agent_shell_store()
            .get(pane_id)
            .ok_or_else(|| MezError::invalid_state("agent shell session not found for pane"))?;
        if session.ephemeral {
            return Err(MezError::invalid_state(
                "ephemeral agent sessions cannot be named",
            ));
        }
        let conversation_id = session.session_id.clone();
        let visibility = session.visibility;
        let directory = self
            .pane_current_working_directory(pane_id)
            .map(|path| path.to_string_lossy().into_owned());
        let store = self
            .persistence
            .cloned_transcript_store()
            .ok_or_else(|| MezError::invalid_state("transcript persistence is unavailable"))?;
        if name == "--clear" {
            let cleared = store.clear_session_name(&conversation_id)?;
            self.set_composer_manual_title(&conversation_id, None);
            if cleared {
                self.invalidate_agent_prompt_selector_extra_candidates();
            }
            return Ok(AgentShellCommandOutcome::Mutated {
                command: "name-session".to_string(),
                body: format!(
                    "conversation_id={} named=false cleared={cleared} ephemeral=false",
                    conversation_id
                ),
                visibility,
            });
        }
        let named = store.name_session(
            &conversation_id,
            name,
            current_unix_seconds(),
            directory,
            ephemeral,
        )?;
        self.set_composer_manual_title(&conversation_id, Some(&named.name));
        self.invalidate_agent_prompt_selector_extra_candidates();
        Ok(AgentShellCommandOutcome::Mutated {
            command: "name-session".to_string(),
            body: format!(
                "conversation_id={} name={} named=true ephemeral={}",
                conversation_id,
                json_escape(&named.name),
                ephemeral
            ),
            visibility,
        })
    }

    /// Runs the execute agent shell resume command operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    pub(crate) fn execute_agent_shell_resume_command(
        &mut self,
        pane_id: &str,
        input: &str,
    ) -> Result<AgentShellCommandOutcome> {
        let invocation = parse_slash_command(input)?
            .ok_or_else(|| MezError::invalid_args("resume command must be a slash command"))?;
        let conversation_arg = invocation.args.split_whitespace().next();
        if conversation_arg.is_none() {
            return self.execute_agent_shell_resume_picker_command(pane_id);
        }
        let Some(store) = self.persistence.cloned_transcript_store() else {
            return Ok(AgentShellCommandOutcome::Display {
                command: "resume".to_string(),
                body: "conversations=0 source=unavailable".to_string(),
            });
        };
        let selector = conversation_arg.expect("direct resume has a selector");
        if matches!(selector, "--latest" | "latest") && store.latest_root_session()?.is_none() {
            return Ok(AgentShellCommandOutcome::Display {
                command: "resume".to_string(),
                body: "conversations=0 source=runtime-resume latest=false reason=no-saved-sessions"
                    .to_string(),
            });
        }
        let budget = self.capture_runtime_budget_resume(pane_id)?;
        let prepared_read = read_direct_resume_with_budget(&store, selector, None, |id| {
            budget.prepare(&store, id)
        })?;
        self.execute_agent_shell_resume_command_with_read(pane_id, store, prepared_read, false)
    }

    /// Checks only reversible projection inputs before any resume mutation.
    /// A refusal here is command-local; transaction/rollback errors are not.
    pub(crate) fn validate_direct_resume_projection(
        &mut self,
        pane_id: &str,
        store: &AgentTranscriptStore,
        read: &RuntimeDirectResumeRead,
    ) -> Result<()> {
        // The worker lease protects the captured store, not its selection as
        // the active store. Latest selection has no per-conversation revision.
        if read.projection.is_some() && self.persistence.transcript_store() != Some(store) {
            return Err(MezError::invalid_state(
                "direct resume transcript store changed; retry the resume command",
            ));
        }
        // A new pane binding does not make the target's durable prefix complete.
        if self
            .persistence
            .presentation_write_pending(&read.conversation_id)
            || self.conversation_has_failed_presentation_write(&read.conversation_id)
            || self
                .persistence
                .has_failed_static_presentation_at(&store.presentation_path(&read.conversation_id)?)
        {
            return Err(MezError::invalid_state(
                "cannot resume conversation with incomplete presentation history",
            ));
        }
        if let Some(projection) = read.projection.as_ref() {
            if self
                .agent_pane_screen(pane_id)
                .or_else(|| self.process_pane_screen(pane_id))
                .map(|screen| screen.size())
                .or_else(|| self.find_pane_descriptor(pane_id).map(|pane| pane.size))
                != Some(projection.size)
                || self.presentation.settings != projection.presentation_settings
                || self.terminal_history_limit() != projection.history_limit
                || self.terminal_history_rotate_lines() != projection.history_rotate_lines
            {
                return Err(MezError::invalid_state(
                    "direct resume projection is stale; retry the resume command",
                ));
            }
            if let Some(revision) = projection.presentation_source_revision
                && self
                    .presentation
                    .agent_presentation_source_revision(&read.conversation_id)
                    != revision
            {
                return Err(MezError::invalid_state(
                    "direct resume presentation changed; retry the resume command",
                ));
            }
        }
        Ok(())
    }

    /// Applies one worker-prepared direct resume while retaining every live
    /// binding, authority, and rollback mutation on the serialized actor.
    ///
    /// The immutable read bundle is produced from the durable store before this
    /// method begins. The actor still owns all authority changes, so a failure
    /// restores the exact prior pane state using the same transaction as an
    /// inline resume. Deferred command settlement passes `true` to retain its
    /// own lifecycle until its ordinary completion path settles it.
    pub(crate) fn execute_agent_shell_resume_command_with_read(
        &mut self,
        pane_id: &str,
        store: AgentTranscriptStore,
        prepared_read: RuntimeDirectResumeRead,
        preserve_deferred_command: bool,
    ) -> Result<AgentShellCommandOutcome> {
        self.validate_direct_resume_projection(pane_id, &store, &prepared_read)?;
        let RuntimeDirectResumeRead {
            budget,
            transcript_position,
            conversation_id,
            primary_display_name,
            saved,
            subagent_lineage,
            entries,
            has_durable_presentation,
            presentation_entries,
            presentation_lock,
            prepared_objective,
            restored_model_identity,
            previous_checkpoint_records,
            resume_metadata,
            allowed_actions,
            prepared_project_scope,
            resume_directory_available,
            mut projection,
        } = prepared_read;
        let composer_title_metadata = saved.clone();
        let summary = saved.summary;
        let conversation_kind = saved.conversation_kind;
        let resume_directory = runtime_resume_directory_from_summary(&summary)
            .or_else(|| runtime_resume_directory_from_entries(&entries));
        let has_projection = projection.is_some();
        let prepared_resume_state = if has_projection {
            self.prepare_agent_resume_state_from_metadata_with_project_scope(
                resume_metadata,
                prepared_project_scope.clone(),
            )?
        } else {
            self.prepare_agent_resume_state_for_conversation(&conversation_id)?
        };
        let previous_checkpoint_records = if has_projection {
            previous_checkpoint_records
        } else {
            store.load_agent_session_metadata(self.session.id.as_str())?
        };
        let previous_session = self
            .agent_shell_store()
            .get(pane_id)
            .cloned()
            .ok_or_else(|| MezError::invalid_state("agent shell session not found for pane"))?;
        let previous_budget = budget
            .as_ref()
            .map(|_| self.snapshot_runtime_budget_resume(&conversation_id));
        // Capacity reclamation during provisional target adoption must not
        // discard the accounting entry needed by a later shell rollback.
        let previous_budget_source =
            self.snapshot_runtime_budget_resume(&previous_session.session_id);
        let previous_primary_names = self.snapshot_primary_agent_names();
        let previous_composer_titles = self.snapshot_composer_titles();
        let previous_agent_screen = self.agent_pane_screen_state(pane_id).cloned();
        let previous_presentation = self.snapshot_agent_resume_presentation(pane_id);
        let previous_transcript_refs = self.persistence.pane_transcript_refs(pane_id);
        let previous_working_directory = self.pane_current_working_directory(pane_id);
        let agent_id = format!("agent-{pane_id}");
        let previous_subagent_authority = self.snapshot_subagent_authority_state(&agent_id);
        let conversation_replaced = previous_session.session_id != conversation_id;
        let previous_subagent_descendant_fences = conversation_replaced.then(|| {
            self.fence_subagent_descendants_for_parent_conversation(
                &agent_id,
                &previous_session.session_id,
            )
        });
        let previous_objective =
            mez_core::ids::AgentId::opaque(agent_id.clone()).and_then(|agent_id| {
                self.message_service()
                    .registered_identity(&agent_id)
                    .and_then(|identity| identity.objective.clone())
            });
        let previous_model_profile = self
            .integration
            .model_profile_overrides()
            .pane_profiles
            .get(pane_id)
            .cloned();
        let previous_model_profile_overrides = self.integration.model_profile_overrides().clone();
        let previous_planning_enabled = self.agent_planning_enabled(pane_id);
        let previous_response_style = self.agent_response_style(pane_id).map(ToOwned::to_owned);
        let previous_routing_enabled = self.agent_routing_override(pane_id);
        let previous_root_routing_policy = self.agent_root_routing_policy_override(pane_id);
        let previous_permission_override = self.integration.pane_permission_override(pane_id);
        let previous_pane_usage = self.agent_token_usage_for_pane(pane_id);
        let previous_conversation_usage =
            self.agent_token_usage_for_conversation(&previous_session.session_id);
        let target_conversation_usage = self.agent_token_usage_for_conversation(&conversation_id);
        let previous_pane_partitions = self.project_usage_for_pane(pane_id);
        let previous_conversation_partitions =
            self.project_usage_for_conversation(&previous_session.session_id);
        let target_conversation_partitions = self.project_usage_for_conversation(&conversation_id);
        let previous_context_usage = self.agent_context_usage_display(&previous_session.session_id);
        let previous_context_snapshot =
            self.agent_context_usage_snapshot(&previous_session.session_id);
        let previous_unsettled_peer_presentations =
            self.snapshot_unsettled_received_peer_message_presentations();
        let previous_steering_recovery = self.snapshot_restored_steering_recovery();
        let target_context_usage = self.agent_context_usage_display(&conversation_id);
        let target_context_snapshot = self.agent_context_usage_snapshot(&conversation_id);
        let previous_latest_usage = self
            .agent_latest_request_usage(&previous_session.session_id)
            .cloned();
        let target_latest_usage = self.agent_latest_request_usage(&conversation_id).cloned();
        let target_project_scope = if has_projection {
            prepared_project_scope
        } else {
            prepared_resume_state
                .as_ref()
                .and_then(|prepared| prepared.project_scope.clone())
                .or_else(|| {
                    let working_directory = self.agent_effective_working_directory(pane_id)?;
                    let root = crate::security::project::discover_project_root(&working_directory);
                    let root = std::fs::canonicalize(root).ok()?;
                    Some(mez_agent::messaging::ProjectMembership::from_canonical_root(root))
                })
        };

        let mut fallback_publication = None;
        let mut directory_warning = None;
        let resume_result = (|| -> Result<(String, u64, mez_agent::AgentShellVisibility)> {
            let (session_id, transcript_entries, visibility) = {
                let session = if conversation_kind == mez_agent::AgentConversationKind::Subagent {
                    self.agent_shell_store_mut()
                        .bind_subagent_conversation_with_lineage(
                            pane_id,
                            &conversation_id,
                            summary.entries as u64,
                            None,
                        )?
                } else {
                    self.agent_shell_store_mut().bind_conversation(
                        pane_id,
                        &conversation_id,
                        summary.entries as u64,
                    )?
                };
                (
                    session.session_id.clone(),
                    session.transcript_entries,
                    session.visibility,
                )
            };
            self.agent_shell_store_mut()
                .restore_transcript_position(pane_id, transcript_position)?;
            if let Some(project_scope) = target_project_scope.clone() {
                self.agent_shell_store_mut()
                    .install_project_scope(pane_id, project_scope)?;
            }
            self.rebind_runtime_message_project_scope(
                pane_id,
                target_project_scope
                    .as_ref()
                    .map(|membership| membership.scope_id()),
            )?;
            if conversation_replaced {
                self.revoke_persistent_close_for_parent(&agent_id);
                self.discard_agent_compaction_steering(pane_id);
                self.clear_received_peer_message_presentations_for_conversation(
                    pane_id,
                    &previous_session.session_id,
                );
            }
            self.presentation
                .suspend_agent_presentation_state(pane_id, &previous_presentation)?;
            if let Some(projection) = projection.take() {
                self.set_agent_pane_screen(
                    pane_id.to_string(),
                    session_id.clone(),
                    projection.screen,
                );
                self.install_replayed_steering_receipt_ids(
                    pane_id,
                    &session_id,
                    projection.steering_receipt_ids,
                )?;
                self.set_agent_prompt_history_for_pane(pane_id, projection.prompt_history);
            }
            // The coherent read remains fenced through binding installation,
            // including the fallback path. Later writers take their own lease.
            drop(presentation_lock);
            if !has_projection {
                self.reload_agent_prompt_history_for_pane(pane_id)?;
            }
            if !has_projection
                && let Some(size) = self
                    .agent_pane_screen(pane_id)
                    .or_else(|| self.process_pane_screen(pane_id))
                    .map(|screen| screen.size())
            {
                self.set_agent_pane_screen(
                    pane_id.to_string(),
                    session_id.clone(),
                    mez_terminal::TerminalScreen::new_with_history_config(
                        size,
                        self.terminal_history_limit(),
                        self.terminal_history_rotate_lines(),
                    )?,
                );
            }
            if !has_projection
                && !self.replay_agent_presentation_entries_to_terminal_buffer(
                    pane_id,
                    presentation_entries.as_deref().unwrap_or_default(),
                )?
            {
                fallback_publication = self.prepare_agent_transcript_fallback_presentation(
                    pane_id,
                    Self::runtime_resume_transcript_presentation(
                        &summary.conversation_id,
                        summary.entries,
                        &entries,
                    ),
                    true,
                )?;
            }
            directory_warning = self.restore_agent_resume_directory(
                pane_id,
                resume_directory.as_deref(),
                has_projection.then_some(resume_directory_available),
            )?;
            self.record_pane_transcript_ref(pane_id, format!("transcript:{pane_id}:{session_id}"))?;
            self.sync_prepared_runtime_agent_objective_for_conversation(
                pane_id,
                &session_id,
                prepared_objective.as_deref(),
            )?;
            self.commit_prepared_agent_resume_state(pane_id, &session_id, prepared_resume_state)?;
            self.install_primary_agent_name(pane_id, primary_display_name.clone())?;
            if let Some(allowed_actions) = allowed_actions {
                self.agent_shell_store_mut()
                    .restore_allowed_actions(pane_id, allowed_actions)?;
            } else if !has_projection {
                self.restore_agent_conversation_allowed_actions(pane_id, &session_id)?;
            }
            if let Some(lineage) = subagent_lineage.clone() {
                if conversation_replaced
                    || !self.subagent_lineage_has_live_parent_authority(&agent_id)
                {
                    self.set_restored_subagent_lineage(
                        agent_id.clone(),
                        crate::runtime::RuntimeSubagentLineage {
                            parent_agent_id: lineage.parent_agent_id,
                            root_agent_id: lineage.root_agent_id,
                            depth: lineage.depth,
                            display_name: lineage.display_name,
                            terminal: lineage.terminal,
                        },
                    );
                }
            } else {
                self.clear_retired_persistent_subagent(&agent_id);
                self.remove_subagent_authority_state(&agent_id);
            }
            self.capture_agent_session_allowed_actions_for_pane(pane_id)?;
            if conversation_replaced {
                let overrides = self.integration.model_profile_overrides_mut();
                overrides.agent_profiles.remove(&agent_id);
                overrides.subagent_profiles.remove(&agent_id);
                for descendant_agent_id in previous_subagent_descendant_fences
                    .as_ref()
                    .into_iter()
                    .flat_map(|fences| fences.keys())
                {
                    overrides.agent_profiles.remove(descendant_agent_id);
                    overrides.subagent_profiles.remove(descendant_agent_id);
                }
            }
            if let Some((profile_name, selection)) = restored_model_identity.as_ref() {
                self.restore_agent_model_profile_identity(
                    pane_id,
                    profile_name,
                    selection.as_ref(),
                );
            }
            if let Some(budget) = budget {
                self.adopt_restored_budget_membership(pane_id, budget)?;
            }
            #[cfg(test)]
            if self.take_agent_resume_after_authority_restore_failure_for_tests() {
                return Err(MezError::invalid_state(
                    "injected resume post-authority restoration failure",
                ));
            }
            // A refused rotation leaves transport unchanged. In adapter mode
            // it also leaves the prior checkpoint queue and generation intact.
            self.checkpoint_agent_session_metadata_with_commit(|service| {
                if conversation_replaced {
                    service.retire_refused_resident_peer_inbox(
                        pane_id,
                        &previous_session.session_id,
                        &previous_session.native_message_incarnation,
                        true,
                    )?;
                }
                Ok(())
            })?;
            if conversation_replaced && !preserve_deferred_command {
                self.agent.cancel_agent_command(pane_id);
                // The replacement has committed in memory. A late terminal
                // cleanup failure cannot undo it, so fences remain the
                // fail-closed authority boundary and interruption is best
                // effort rather than a post-commit error path.
                let _ = self.interrupt_fenced_subagent_descendant_turns();
            }
            Ok((session_id, transcript_entries, visibility))
        })();
        let (session_id, transcript_entries, visibility) = match resume_result {
            Ok(result) => result,
            Err(error) => {
                if let Some(previous_budget) = previous_budget {
                    self.rollback_runtime_budget_resume(previous_budget);
                }
                self.rollback_runtime_budget_resume(previous_budget_source);
                self.restore_composer_titles(previous_composer_titles.clone());
                self.restore_primary_agent_names(previous_primary_names);
                self.agent_shell_store_mut()
                    .restore_session(pane_id, previous_session.clone())?;
                self.rebind_runtime_message_project_scope(
                    pane_id,
                    previous_session
                        .project_scope
                        .as_ref()
                        .map(|membership| membership.scope_id()),
                )?;
                self.restore_agent_pane_screen_after_rollback(pane_id, previous_agent_screen);
                self.restore_agent_resume_presentation_after_screen_rollback(
                    pane_id,
                    previous_presentation,
                );
                self.persistence
                    .replace_pane_transcript_refs(pane_id, previous_transcript_refs);
                if let Some(path) = previous_working_directory {
                    self.set_pane_current_working_directory(pane_id, path);
                } else {
                    self.remove_pane_current_working_directory(pane_id);
                }
                self.restore_subagent_authority_state(&agent_id, previous_subagent_authority);
                if let Some(previous_subagent_descendant_fences) =
                    previous_subagent_descendant_fences
                {
                    self.restore_subagent_descendant_fences(previous_subagent_descendant_fences);
                }
                if let Some(profile) = previous_model_profile {
                    self.integration
                        .model_profile_overrides_mut()
                        .pane_profiles
                        .insert(pane_id.to_string(), profile);
                } else {
                    self.integration
                        .model_profile_overrides_mut()
                        .pane_profiles
                        .remove(pane_id);
                }
                *self.integration.model_profile_overrides_mut() = previous_model_profile_overrides;
                self.set_agent_planning_enabled(pane_id, previous_planning_enabled);
                self.set_agent_response_style(pane_id, previous_response_style);
                self.set_agent_routing_override(pane_id, previous_routing_enabled);
                self.set_agent_root_routing_policy_override(pane_id, previous_root_routing_policy);
                self.integration.remove_pane_permission_override(pane_id);
                if let Some(override_state) = previous_permission_override {
                    self.set_pane_permission_preset_override(pane_id, override_state.preset);
                    self.set_pane_approval_policy_override(pane_id, override_state.approval_policy);
                    self.integration
                        .set_pane_sandbox_override(pane_id, override_state.sandbox);
                }
                self.replace_restored_agent_token_usage(
                    &conversation_id,
                    pane_id,
                    target_conversation_usage,
                );
                self.replace_restored_agent_token_usage(
                    &previous_session.session_id,
                    pane_id,
                    previous_conversation_usage,
                );
                self.restore_agent_token_usage_for_pane(pane_id, previous_pane_usage);
                self.restore_project_usage(
                    &conversation_id,
                    pane_id,
                    target_conversation_partitions,
                    false,
                );
                self.restore_project_usage(
                    &previous_session.session_id,
                    pane_id,
                    previous_conversation_partitions,
                    false,
                );
                self.restore_project_usage_for_pane(pane_id, previous_pane_partitions);
                self.restore_agent_context_usage(
                    &conversation_id,
                    target_context_usage,
                    target_context_snapshot,
                );
                self.restore_agent_context_usage(
                    &previous_session.session_id,
                    previous_context_usage,
                    previous_context_snapshot,
                );
                self.restore_agent_latest_request_usage(&conversation_id, target_latest_usage);
                self.restore_agent_latest_request_usage(
                    &previous_session.session_id,
                    previous_latest_usage,
                );
                self.restore_unsettled_received_peer_message_presentations(
                    &previous_unsettled_peer_presentations,
                )?;
                self.replace_restored_steering_recovery(previous_steering_recovery);
                let _ = self.sync_prepared_runtime_agent_objective_for_conversation(
                    pane_id,
                    &previous_session.session_id,
                    previous_objective.as_deref(),
                );
                self.restore_composer_titles(previous_composer_titles);
                if !self.persistence.transcript_uses_adapter() {
                    store.save_agent_session_metadata(
                        self.session.id.as_str(),
                        &previous_checkpoint_records,
                    )?;
                }
                return Err(error);
            }
        };
        let fallback_committed = fallback_publication.is_some_and(|publish| publish(self));
        if conversation_replaced {
            self.retire_runtime_budget_departure(
                pane_id,
                &previous_session.session_id,
                &previous_session.native_message_incarnation,
            );
        }
        self.commit_agent_resume_progress_replacement(pane_id, &previous_presentation);
        self.install_composer_saved_title(&composer_title_metadata);
        if let Some(warning) = directory_warning {
            // The binding is already committed. A diagnostic rendering failure
            // must not turn it into a failed resume that the caller might retry.
            if has_durable_presentation || fallback_committed {
                let _ = self.append_agent_status_text_to_terminal_buffer(pane_id, &warning);
            } else {
                // A standalone warning must not replace the transcript fallback
                // on the next reconstruction. Enqueue is not acknowledgement.
                let _ = self.with_agent_presentation_persistence_suppressed(pane_id, |service| {
                    service.append_agent_status_text_to_terminal_buffer(pane_id, &warning)
                });
            }
        }
        self.request_steering_presentation(pane_id);
        Ok(AgentShellCommandOutcome::Mutated {
            command: "resume".to_string(),
            body: format!(
                "conversation_id={} entries={} pane={} resumed=true",
                session_id, transcript_entries, pane_id
            ),
            visibility,
        })
    }

    /// Restores the saved directory and returns a warning to render only after
    /// the resume commits. Warnings never enter presentation persistence on rollback.
    ///
    /// # Parameters
    /// - `pane_id`: The pane being rebound to the saved conversation.
    /// - `resume_directory`: The directory persisted with the saved session.
    fn restore_agent_resume_directory(
        &mut self,
        pane_id: &str,
        resume_directory: Option<&str>,
        prepared_available: Option<bool>,
    ) -> Result<Option<String>> {
        let Some(resume_directory) = resume_directory.filter(|value| !value.trim().is_empty())
        else {
            return Ok(None);
        };
        let path = PathBuf::from(resume_directory);
        if !prepared_available.unwrap_or_else(|| path.is_dir()) {
            return Ok(Some(format!(
                "agent: resume directory unavailable; staying in current directory: {}",
                runtime_fit_status_line(resume_directory, 160)
            )));
        }
        self.set_pane_current_working_directory(pane_id, path.clone());
        if self.primary_pid_for_live_pane_process(pane_id).is_some() {
            let mut command =
                shell_command_from_argv(&["cd".to_string(), path.to_string_lossy().into_owned()])?;
            command.push('\n');
            if let Err(error) = self.write_runtime_pane_input(pane_id, command.as_bytes()) {
                return Ok(Some(format!(
                    "agent: resume directory recorded but shell cd failed: {}",
                    runtime_fit_status_line(error.message(), 160)
                )));
            }
        }
        Ok(None)
    }

    /// Opens the retained table browser used to select or delete saved sessions.
    fn execute_agent_shell_resume_picker_command(
        &mut self,
        pane_id: &str,
    ) -> Result<AgentShellCommandOutcome> {
        let Some(_) = self.persistence.transcript_store() else {
            return Ok(AgentShellCommandOutcome::Display {
                command: "resume".to_string(),
                body: self.runtime_current_session_display(),
            });
        };
        let directory = self
            .agent_effective_working_directory(pane_id)
            .and_then(|path| {
                crate::storage::transcript::saved_session_project_root(Some(
                    &path.to_string_lossy(),
                ))
            });
        let browser = self.saved_sessions_record_browser_for_directory(directory.as_deref())?;
        let page = browser.render_page();
        self.register_pending_record_browser_overlay(
            pane_id,
            "resume",
            browser,
            Some(runtime_agent_saved_sessions_overlay_source(
                directory.clone(),
                self.saved_session_page_limit(),
            )),
        );
        Ok(AgentShellCommandOutcome::Display {
            command: "resume".to_string(),
            body: page.raw_markdown,
        })
    }

    /// Builds the shared table browser for durable saved agent conversations.
    #[cfg(test)]
    pub(crate) fn saved_sessions_record_browser(&self) -> Result<RecordBrowser> {
        self.saved_sessions_record_browser_for_directory(None)
    }

    /// Builds the saved-session browser filtered to one directory when supplied.
    pub(crate) fn saved_sessions_record_browser_for_directory(
        &self,
        directory: Option<&str>,
    ) -> Result<RecordBrowser> {
        self.saved_sessions_record_browser_for_options(directory, false)
    }

    /// Builds the saved-session browser with independent directory and kind filters.
    pub(crate) fn saved_sessions_record_browser_for_options(
        &self,
        directory: Option<&str>,
        include_subagents: bool,
    ) -> Result<RecordBrowser> {
        self.saved_sessions_record_browser_for_query(
            directory,
            SavedSessionLifecycleFilter::Active,
            include_subagents,
            None,
            None,
            self.saved_session_page_limit(),
        )
    }

    /// Builds one bounded saved-session browser page from catalog filters.
    pub(crate) fn saved_sessions_record_browser_for_query(
        &self,
        directory: Option<&str>,
        lifecycle: SavedSessionLifecycleFilter,
        include_subagents: bool,
        search: Option<&str>,
        anchor: Option<SavedSessionPageAnchor>,
        limit: usize,
    ) -> Result<RecordBrowser> {
        let store = self
            .persistence
            .transcript_store()
            .ok_or_else(|| MezError::invalid_state("resume requires transcript storage"))?;
        runtime_agent_saved_sessions_browser(
            store,
            directory,
            lifecycle,
            include_subagents,
            search,
            anchor,
            limit,
            self.saved_session_prompt_width(),
            self.agent_session_title_policy(),
        )
    }

    /// Returns the prompt column budget each saved-session row may use.
    pub(crate) fn saved_session_prompt_width(&self) -> usize {
        usize::from(self.session.authoritative_size.columns)
            .saturating_sub(40)
            .clamp(20, 80)
    }

    /// Returns the viewport-derived bounded page size used by `/resume`.
    pub(crate) fn saved_session_page_limit(&self) -> usize {
        mez_mux::render::modal_overlay_page_rows(self.session.authoritative_size)
            .saturating_mul(2)
            .clamp(20, 80)
    }

    /// Formats the active in-memory session when transcript storage is unavailable.
    fn runtime_current_session_display(&self) -> String {
        let attached_clients = self
            .session
            .clients()
            .iter()
            .filter(|client| client.state == mez_mux::session::ClientState::Attached)
            .count();
        let last_attached_at = self
            .session
            .last_attached_at_unix_seconds
            .map(|seconds| seconds.to_string())
            .unwrap_or_else(|| "none".to_string());
        let mut lines = vec![
            "## Agent Sessions".to_string(),
            String::new(),
            "No saved agent transcript store is configured.".to_string(),
            String::new(),
            "### Live Mezzanine Session".to_string(),
            String::new(),
        ];
        let attached_primaries = self.session.attached_primaries().count();
        let rows = vec![vec![
            self.session.id.to_string(),
            self.session.name.clone(),
            session_state_name(self.session.state).to_string(),
            unix_seconds_to_rfc3339(self.session.created_at_unix_seconds),
            last_attached_at,
            self.session.windows().len().to_string(),
            self.session.clients().len().to_string(),
            attached_clients.to_string(),
            attached_primaries.to_string(),
            mez_mux::session::MAX_ATTACHED_PRIMARY_CLIENTS.to_string(),
            (attached_primaries < mez_mux::session::MAX_ATTACHED_PRIMARY_CLIENTS).to_string(),
            self.session
                .layout_owner_client_id()
                .map(ToString::to_string)
                .unwrap_or_else(|| "none".to_string()),
        ]];
        lines.extend(runtime_markdown_table(
            &[
                "Session",
                "Name",
                "State",
                "Created",
                "Last attached",
                "Windows",
                "Clients",
                "Attached clients",
                "Attached primaries",
                "Primary capacity",
                "Accepts primary",
                "Layout owner",
            ],
            &rows,
        ));
        lines.join("\n")
    }

    /// Adapts one saved conversation to the shared record-browser contract.
    ///
    /// The conversation id stays the row identity and prefix. A resolved manual
    /// name wins verbatim in both the row label and the `Name` column, so named
    /// rows render exactly as before. An unnamed row renders the policy-derived
    /// title in the `Name` column, and the derived title is always exposed
    /// through the `title` metadata so a manual name never hides it.
    fn saved_session_browser_record(
        session: SavedAgentSession,
        prompt_width: usize,
        policy: SessionTitlePolicy,
    ) -> Result<RecordBrowserRecord> {
        let archived = session.archived_at_unix_seconds.is_some();
        let resolved_title = resolve_saved_session_title(&session, policy);
        let derived_title = derived_session_title(&session, resolved_title.as_ref(), policy);
        let escaped_row_title = resolved_title
            .as_ref()
            .map(|title| escape_session_name_for_markdown(&title.text));
        let name_cell = session
            .name
            .clone()
            .filter(|name| !name.trim().is_empty())
            .or_else(|| derived_title.clone())
            .unwrap_or_default();
        let summary = session.summary;
        let transcript_markdown = if summary.entries == 0 {
            "No saved transcript entries were found for this session.".to_string()
        } else {
            "Open this row to load its recent transcript entries.".to_string()
        };
        let title = escaped_row_title
            .as_deref()
            .map(|name| format!("{} - {name}", summary.conversation_id))
            .unwrap_or_else(|| summary.conversation_id.clone());
        Ok(RecordBrowserRecord {
            id: summary.conversation_id.clone(),
            open_command: (!archived).then(|| format!("/resume {}", summary.conversation_id)),
            title,
            metadata: vec![
                ("name".to_string(), name_cell),
                (
                    "title".to_string(),
                    derived_title.unwrap_or_else(|| "-".to_string()),
                ),
                (
                    "last_active".to_string(),
                    unix_seconds_to_rfc3339(summary.last_created_at_unix_seconds),
                ),
                (
                    "archived_at".to_string(),
                    session
                        .archived_at_unix_seconds
                        .map(unix_seconds_to_rfc3339)
                        .unwrap_or_else(|| "-".to_string()),
                ),
                (
                    "directory".to_string(),
                    summary.directory.unwrap_or_else(|| "-".to_string()),
                ),
                ("entries".to_string(), summary.entries.to_string()),
                (
                    "latest_prompt".to_string(),
                    runtime_fit_status_line(
                        summary.latest_user_prompt.as_deref().unwrap_or("-"),
                        prompt_width,
                    ),
                ),
            ],
            markdown: transcript_markdown,
        })
    }

    /// Loads bounded transcript detail only for the saved-session row being opened.
    pub(crate) fn saved_session_detail_markdown(
        &self,
        conversation_id: &str,
        lifecycle: SavedSessionLifecycleFilter,
    ) -> Result<String> {
        let store = self
            .persistence
            .transcript_store()
            .ok_or_else(|| MezError::invalid_state("resume requires transcript storage"))?;
        if lifecycle == SavedSessionLifecycleFilter::Archived {
            let archive = store
                .inspect_archived_session(conversation_id)?
                .ok_or_else(|| {
                    MezError::new(
                        crate::error::MezErrorKind::NotFound,
                        "archived session metadata was not found",
                    )
                })?;
            return Ok(format!(
                "## Archived session\n\n- **Conversation:** `{}`\n- **Archived at:** {}\n- **Last active:** {}\n- **Entries:** {}\n- **Compressed bytes:** {}\n- **SHA-256:** `{}`\n- **Directory:** {}",
                archive.conversation_id,
                unix_seconds_to_rfc3339(archive.archived_at_unix_seconds),
                unix_seconds_to_rfc3339(archive.summary.last_created_at_unix_seconds),
                archive.summary.entries,
                archive.compressed_bytes,
                archive.sha256,
                archive.summary.directory.as_deref().unwrap_or("-"),
            ));
        }
        Ok(Self::saved_session_transcript_markdown(
            &store.inspect_recent(
                conversation_id,
                AGENT_RESUME_TRANSCRIPT_REPLAY_ENTRIES,
                AGENT_RESUME_TRANSCRIPT_REPLAY_BYTES,
            )?,
        ))
    }

    /// Formats every durable transcript entry for saved-session inspection.
    fn saved_session_transcript_markdown(entries: &[TranscriptEntry]) -> String {
        let mut sections = Vec::with_capacity(entries.len());
        for entry in entries {
            let role = match entry.role {
                TranscriptRole::User => "User",
                TranscriptRole::Assistant => "Assistant",
                TranscriptRole::Tool => "Tool",
                TranscriptRole::System => "System",
            };
            let content = Self::runtime_resume_entry_display_content(entry);
            let body = if content.is_empty() {
                "    (empty)".to_string()
            } else {
                content
                    .lines()
                    .map(|line| format!("    {line}"))
                    .collect::<Vec<_>>()
                    .join("\n")
            };
            sections.push(format!("## {role} entry {}\n\n{body}", entry.sequence));
        }
        sections.join("\n\n")
    }

    /// Preserves each proven transcript row boundary with original coarse record
    /// evidence. Resume chrome is untagged; no time or source boundary is guessed.
    pub(crate) fn runtime_resume_transcript_presentation(
        conversation_id: &str,
        transcript_entries: usize,
        entries: &[TranscriptEntry],
    ) -> Vec<(String, Option<mez_core::presentation::PresentationEntry>)> {
        let mut lines = vec![("Resumed Agent Session".to_string(), None)];
        if entries.is_empty() {
            lines.push(("No saved transcript entries were found.".to_string(), None));
            return lines;
        }
        lines.push((
            format!(
                "Conversation ID: {} | Entries: {} | Resumed: yes",
                json_escape(conversation_id),
                transcript_entries
            ),
            None,
        ));
        lines.push((String::new(), None));
        for entry in entries {
            let content = Self::runtime_resume_entry_display_content(entry);
            if content.trim().is_empty() {
                continue;
            }
            let prefix = match entry.role {
                TranscriptRole::User => "user> ",
                TranscriptRole::Assistant => "mez> ",
                TranscriptRole::Tool => "agent: ",
                TranscriptRole::System => "system> ",
            };
            lines.push((
                format!("{}{}", prefix, Self::runtime_resume_entry_preview(&content)),
                Some(mez_core::presentation::PresentationEntry {
                    id: format!("transcript:{}:{}", entry.conversation_id, entry.sequence),
                    occurrence: mez_core::presentation::PresentationOccurrence::legacy_record(
                        entry.created_at_unix_seconds,
                    ),
                    first_row: true,
                }),
            ));
        }
        lines
    }

    /// Builds user-visible content for one resumed transcript entry.
    fn runtime_resume_entry_display_content(entry: &TranscriptEntry) -> String {
        match entry.role {
            TranscriptRole::Tool => Self::runtime_resume_tool_display_content(&entry.content),
            TranscriptRole::System => runtime_resume_system_display_content(&entry.content),
            TranscriptRole::User | TranscriptRole::Assistant => {
                Self::runtime_resume_best_effort_text(&entry.content)
            }
        }
    }

    /// Extracts the human-facing text from stored tool transcript content.
    fn runtime_resume_tool_display_content(content: &str) -> String {
        let text = Self::runtime_resume_best_effort_text(content);
        if let Some(extracted) = Self::runtime_resume_structured_text(&text) {
            return extracted;
        }
        if let Some(extracted) = Self::runtime_resume_content_field_text(&text) {
            return extracted;
        }
        text
    }

    /// Decodes accidental base64 transcript content when it is clearly text.
    fn runtime_resume_best_effort_text(content: &str) -> String {
        let trimmed = content.trim();
        Self::runtime_resume_base64_text(trimmed).unwrap_or_else(|| content.to_string())
    }

    /// Decodes one strict base64 text payload for transcript replay.
    fn runtime_resume_base64_text(content: &str) -> Option<String> {
        if content.len() < 8 || !content.len().is_multiple_of(4) {
            return None;
        }
        if !content
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'+' | b'/' | b'='))
        {
            return None;
        }
        let decoded = base64::engine::general_purpose::STANDARD
            .decode(content.as_bytes())
            .ok()?;
        let text = String::from_utf8(decoded).ok()?;
        if text.is_empty()
            || !text
                .chars()
                .all(|ch| matches!(ch, '\n' | '\r' | '\t') || !ch.is_control())
        {
            return None;
        }
        Some(text)
    }

    /// Extracts `structured_content.text` from replayed tool content.
    fn runtime_resume_structured_text(content: &str) -> Option<String> {
        for marker in ["structured_content: ", "structured_content="] {
            let Some((_before, after)) = content.split_once(marker) else {
                continue;
            };
            let value = serde_json::from_str::<serde_json::Value>(after.trim()).ok()?;
            if let Some(text) = value.get("text").and_then(serde_json::Value::as_str) {
                return Some(text.to_string());
            }
            if let Some(text) = value
                .get("structured_content")
                .and_then(|structured| structured.get("text"))
                .and_then(serde_json::Value::as_str)
            {
                return Some(text.to_string());
            }
        }
        None
    }

    /// Extracts a plain `content:` field from replayed tool content.
    fn runtime_resume_content_field_text(content: &str) -> Option<String> {
        let (_before, after) = content.split_once("content: ")?;
        let value = after
            .split(" structured_content:")
            .next()
            .unwrap_or(after)
            .trim();
        (!value.is_empty()).then(|| value.to_string())
    }

    /// Builds one bounded single-line transcript preview.
    fn runtime_resume_entry_preview(content: &str) -> String {
        let normalized = content.split_whitespace().collect::<Vec<_>>().join(" ");
        if normalized.chars().count() <= 160 {
            return normalized;
        }
        let mut preview = normalized.chars().take(159).collect::<String>();
        preview.push('…');
        preview
    }

    /// Returns a version-four UUID string for a newly forked conversation.
    pub(crate) fn runtime_new_agent_conversation_id() -> String {
        let mut bytes: [u8; 16] = rand::random();
        bytes[6] = (bytes[6] & 0x0f) | 0x40;
        bytes[8] = (bytes[8] & 0x3f) | 0x80;
        format!(
            "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
            bytes[0],
            bytes[1],
            bytes[2],
            bytes[3],
            bytes[4],
            bytes[5],
            bytes[6],
            bytes[7],
            bytes[8],
            bytes[9],
            bytes[10],
            bytes[11],
            bytes[12],
            bytes[13],
            bytes[14],
            bytes[15]
        )
    }
}

/// Returns whether one `/resume` invocation opens the saved-session picker.
///
/// The bare form reads the saved-session catalog, which is the blocking read this
/// family moves off the actor. Every argument form selects, names, archives, or
/// restores one conversation and therefore stays inline with the actor-owned
/// conversation state.
pub(crate) fn runtime_agent_resume_args_are_picker(input: &str) -> bool {
    matches!(
        parse_slash_command(input),
        Ok(Some(invocation)) if invocation.args.trim().is_empty()
    )
}

/// Returns the overlay source retained for one bare `/resume` picker.
///
/// The inline picker and the deferred executor share this source, so the filters
/// a refreshed overlay rebuilds from are identical whichever lane opened it.
pub(crate) fn runtime_agent_saved_sessions_overlay_source(
    directory: Option<String>,
    limit: usize,
) -> RuntimeRecordBrowserOverlaySource {
    RuntimeRecordBrowserOverlaySource::SavedSessions {
        default_directory: directory.clone(),
        directory,
        lifecycle: SavedSessionLifecycleFilter::Active,
        include_subagents: false,
        search: None,
        anchor: None,
        limit,
    }
}

/// Applies the saved-session scope capability one rebuilt browser must retain.
///
/// A picker opened with a directory scope keeps its toggle after `a` switches to
/// the unbounded scope, because the retained default directory can still be
/// toggled back to; a picker with no directory scope at all gets no toggle. The
/// inline refresh and the deferred refresh lane both rebuild from the same
/// source, so both apply this after building.
pub(crate) fn apply_saved_session_scope_capability(
    browser: &mut RecordBrowser,
    directory: Option<&str>,
    default_directory: Option<&str>,
) {
    if directory.is_some() || default_directory.is_some() {
        browser.enable_scope_toggle();
    }
}

/// Builds one bounded saved-session browser page from owned catalog filters.
///
/// The inline `/resume` picker and the deferred executor share this sequence, so
/// the page a worker renders off the actor is byte-identical to the page the
/// inline path returned. The caller owns the store handle and the pane-derived
/// presentation inputs, because the saved-session catalog read is the blocking
/// work this family moves off the serialized actor.
#[allow(clippy::too_many_arguments)]
pub(crate) fn runtime_agent_saved_sessions_browser(
    store: &crate::storage::transcript::AgentTranscriptStore,
    directory: Option<&str>,
    lifecycle: SavedSessionLifecycleFilter,
    include_subagents: bool,
    search: Option<&str>,
    anchor: Option<SavedSessionPageAnchor>,
    limit: usize,
    prompt_width: usize,
    policy: SessionTitlePolicy,
) -> Result<RecordBrowser> {
    let sessions = store
        .query_saved_sessions(&SavedSessionQuery {
            lifecycle,
            directory: None,
            project_root: directory.map(ToOwned::to_owned),
            include_subagents,
            require_latest_user_prompt: true,
            search: search.map(ToOwned::to_owned),
            anchor,
            limit,
        })?
        .sessions;
    let records = sessions
        .into_iter()
        .map(|session| {
            RuntimeSessionService::saved_session_browser_record(session, prompt_width, policy)
        })
        .collect::<Result<Vec<_>>>()?;
    let archived = lifecycle == SavedSessionLifecycleFilter::Archived;
    let mut browser = RecordBrowser::new(
        if archived {
            "Archived Agent Sessions"
        } else {
            "Agent Sessions"
        },
        records,
        Vec::new(),
    )?;
    browser.enable_deletion();
    browser.set_table_id_column("Conversation");
    browser.set_table_columns_with_labels(vec![
        ("Name".to_string(), "name".to_string()),
        ("Latest prompt".to_string(), "latest_prompt".to_string()),
        ("Last active".to_string(), "last_active".to_string()),
        ("Directory".to_string(), "directory".to_string()),
        ("Entries".to_string(), "entries".to_string()),
    ]);
    if archived {
        browser.set_table_columns_with_labels(vec![
            ("Name".to_string(), "name".to_string()),
            ("Latest prompt".to_string(), "latest_prompt".to_string()),
            ("Last active".to_string(), "last_active".to_string()),
            ("Archived at".to_string(), "archived_at".to_string()),
            ("Directory".to_string(), "directory".to_string()),
            ("Entries".to_string(), "entries".to_string()),
        ]);
    }
    let lifecycle_action = if archived {
        "`A` restore"
    } else {
        "`A` archive"
    };
    browser.set_help(
        Some(format!(
            "**Keys:** `↑`/`↓` focus conversation UUID · `Enter` resume · `i` details · `a` all/current project · `u` show/hide subagents · `r` active/archived · {lifecycle_action} · `c` clear name · `d` delete · `/` search"
        )),
        Some(format!(
            "**Keys:** `Esc` back · `a` all/current project · `u` show/hide subagents · `r` active/archived · {lifecycle_action} · `d` delete · `/` search"
        )),
    );
    if directory.is_some() {
        browser.enable_scope_toggle();
        browser.set_scope_indicator(directory.map(ToOwned::to_owned));
    } else {
        browser.set_scope_indicator(Some("all projects".to_string()));
    }
    browser.set_empty_message(Some(
        if archived {
            "No archived agent sessions are available."
        } else {
            "No saved agent sessions are available."
        }
        .to_string(),
    ));
    Ok(browser)
}
