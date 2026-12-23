//! Runtime Commands implementation.
//!
//! This module owns the runtime commands boundary for Mezzanine. It keeps related
//! state transitions and helper routines localized so neighboring modules
//! interact through typed APIs instead of duplicating subsystem details.

use super::agent::CompletionScope;
use super::agent_state::{
    RuntimeAgentLoopMode, RuntimeAgentLoopState, RuntimeAgentLoopTurn, RuntimeAgentLoopTurnKind,
    RuntimeAgentRememberDispatch, RuntimeAgentRememberTask,
};
use super::{
    AGENT_PROMPT_PROFILE_NAME, AGENT_PROMPT_PROFILE_VERSION, AgentContext, AgentId,
    AgentShellCommandOutcome, AgentShellRuntimeContext, AgentShellVisibility, AgentTurnRecord,
    AgentTurnState, BTreeMap, BTreeSet, BlockedApprovalState, ConfigFormat, ConfigMutation,
    ConfigMutationOperation, ConfigMutationValue, ConfigPaths, ConfigScope, ContextBlock,
    ContextSourceKind, DEFAULT_AUTO_SIZING_ROUTER_PROFILE, EventKind, HookEvent, MemoryRecord,
    MemoryScope, MemorySource, MezError, ModelProfile, ModelProfileOverrides, PathBuf,
    RUNTIME_LATENCY_PREFERENCES, Result, RuntimeAgentCompactionDispatch,
    RuntimeAgentCompactionTask, RuntimeAgentPromptTurnStart, RuntimeAgentProviderDispatchProvider,
    RuntimeAgentTurnStop, RuntimeAutoSizingConfig, RuntimeModelPreset,
    RuntimeModelProfileOverrideScope, RuntimeSessionService, RuntimeSideEffect, ScheduledWork,
    ScheduledWorkKind, SplitDirection, TranscriptEntry, TranscriptRole, TrustDecision,
    agent_shell_visibility_json_name, compose_effective_config, current_unix_seconds,
    discover_project_root, execute_agent_shell_command_with_context,
    execute_runtime_command_sequence, execute_runtime_command_sequence_async, json_escape,
    parse_slash_command, runtime_add_command_rule, runtime_agent_shell_command_response_json,
    runtime_agent_shell_deferred_command_response_json,
    runtime_agent_shell_prompt_turn_response_json, runtime_agent_shell_stop_response_json,
    runtime_agent_turn_state_name, runtime_apply_persisted_config_mutation_batch,
    runtime_approval_command, runtime_approval_policy_name, runtime_bypass_approvals_command,
    runtime_command_outcomes_json, runtime_cooperation_mode_name, runtime_effective_config_value,
    runtime_execution_ready_for_provider_continuation, runtime_fit_status_line,
    runtime_list_command_rules_display, runtime_mezzanine_error_code, runtime_model_command_args,
    runtime_model_override_scope_for_args, runtime_model_override_scope_name,
    runtime_model_profile_display, runtime_permission_preset_name, runtime_permissions_command,
    runtime_primary_config_path, runtime_remove_command_rule, runtime_string_array_json,
    runtime_user_prompt_hook_payload, runtime_validate_latency_preference,
    runtime_write_agent_context_for_pane, runtime_write_agent_copy_output_for_pane,
    runtime_write_agent_patches_for_pane, runtime_write_agent_trace_log_for_pane,
    select_model_profile, session_state_name, shell_command_from_argv, unix_seconds_to_rfc3339,
};
use crate::integrations::agent::provider::{
    AsyncModelProvider, deepseek_chat_completions_provider_from_auth_store_with_provider_options,
    openai_compatible_provider_from_auth_store_with_provider_options_and_brand,
    openai_responses_provider_from_auth_store_with_provider_options,
};
use crate::integrations::http::ReqwestProviderHttpTransport;
use crate::runtime::config::{
    runtime_default_config_model_records, runtime_default_models_for_provider,
    runtime_recommended_model_for_provider,
};
use mez_agent::ModelResponse;
use mez_agent::{
    AgentActionPayload, AgentTurnSteering, AllowedActionSet, DEFAULT_PROVIDER_TIMEOUT_MS,
    ModelCatalog, ModelCatalogCandidate, ModelCatalogEntry, ModelCatalogInput,
    ModelCatalogSelectionErrorKind, ModelCatalogSource, ModelInteractionKind, ModelMessage,
    ModelMessageRole, ModelRequest, ModelTokenUsage, ModelTokenUsageKey, ProviderApiCompatibility,
    ProviderCapabilities, ProviderModelCatalog, ProviderModelInfo, ProviderQuotaUsage,
    normalize_model_catalog_values, resolve_provider_api,
};

/// Admission of an original prompt, independent of compactor settlement.
pub(super) enum DeferredPromptAdmission {
    Queued,
    HookPending,
    Stale,
    HeldForTrust(PathBuf, MezError),
    HeldBeforeHooks(MezError),
    Blocked(MezError),
    HookPipelineFailed(MezError),
}

mod activity;
mod approval;
mod artifacts;
mod cd;
pub(crate) use cd::{NativeDirectoryRead, NativeDirectoryWork};
mod compaction;
pub(crate) use compaction::{
    ActiveCompactionAdmission, RuntimeCompactionReplaySource, RuntimeManualCompactionPreparation,
    RuntimeManualCompactionRequestWork, RuntimeReplayEpochAttempt, RuntimeReplayEpochCompletion,
    RuntimeReplayEpochPublication,
};
mod context_documents;
mod deferred;
mod disposition;
mod issues;
pub(crate) mod list_agents;
pub(crate) mod lists;
mod loop_source;
pub(crate) use loop_source::{LoopSourceRead, LoopSourceWork, RuntimeLoopHistory};
mod model;
mod model_catalog;
mod overlay_refresh;
pub(crate) use overlay_refresh::SAVED_SESSION_OVERLAY_REFRESH_KEY;
mod preferences;
mod remember;
mod resume;
#[cfg(test)]
pub(crate) use resume::read_direct_resume;
pub(crate) use resume::{SavedForkRead, SavedForkWork};
mod compaction_mode;
mod sandbox;
mod shell;
mod shell_mode;
mod show_records;
mod slash;
mod status;
pub(crate) use status::{RuntimeStatusLiveOwner, RuntimeStatusReportWork};

#[cfg(test)]
pub(crate) use show_records::read_context_browser_for_command;

pub(crate) use issues::{runtime_issue_database_path, runtime_issues_enabled};

use approval::{
    AgentProjectTrustRequest, AgentProjectTrustTarget, agent_approval_summary_preview,
    agent_approve_control_error_message, agent_approve_pending_display, agent_path_preview,
    agent_project_trust_log_line, agent_project_trust_pending_display,
    agent_resolve_project_trust_target, parse_agent_approve_selection,
};
pub(super) use model_catalog::RuntimeModelCatalog;
use model_catalog::runtime_markdown_table;
#[cfg(test)]
use model_catalog::runtime_model_catalog_unavailable_reason;
pub(crate) use model_catalog::{
    RuntimeAgentPromptProviderInfoRefresh, RuntimeProviderInfoRefreshOutcome,
    RuntimeProviderInfoRefreshWork, fetch_raw_provider_model_catalog,
};
use remember::runtime_remember_scope_display;
use slash::{
    runtime_agent_init_scaffold, runtime_single_approval_invocation, runtime_single_mode_arg,
    runtime_single_permissions_invocation, validate_agent_personality,
};

// Live terminal and agent shell command execution.

/// Builds the provider-visible prompt for one `/loop` work iteration.
fn runtime_agent_loop_work_prompt(state: &RuntimeAgentLoopState) -> String {
    let mut prompt = format!(
        "{}\n\n[loop controller]\nInspect the problem again carefully and fulfill the original user prompt normally. Start from this prompt alone without assuming knowledge of any previous attempt.",
        state.original_prompt
    );
    if let Some(goal) = state.goal.as_deref() {
        prompt.push_str(&format!(
            "\nAt the end of this iteration, evaluate all observable progress and side effects against this goal: {goal}\nEnd your final say with exactly one of these lines:\n[loop goal: met]\n[loop goal: unmet]\nUse `met` only when the stated goal is fully satisfied; otherwise use `unmet` so the controller continues."
        ));
    }
    prompt
}

/// Parsed `/loop` arguments.
#[derive(Debug)]
struct ParsedAgentLoopArgs<'a> {
    /// Conversation preparation mode for each loop iteration.
    mode: RuntimeAgentLoopMode,
    /// Optional per-command iteration limit override.
    max_iterations: Option<usize>,
    /// Optional semantic completion goal evaluated after each iteration.
    goal: Option<String>,
    /// Original user prompt to re-run.
    original_prompt: &'a str,
}

/// Parses one shell-like `/loop --goal` value while retaining a borrowed tail
/// for the original prompt.
fn parse_agent_loop_goal_value(input: &str) -> Result<(String, &str)> {
    let input = input.trim_start();
    if input.is_empty() {
        return Err(MezError::invalid_args(
            "/loop --goal requires a non-empty string",
        ));
    }
    let mut value = String::new();
    let mut quote = None;
    let mut escaped = false;
    let mut value_end = input.len();
    for (index, character) in input.char_indices() {
        if escaped {
            value.push(character);
            escaped = false;
            continue;
        }
        match quote {
            Some('\'') => {
                if character == '\'' {
                    quote = None;
                } else {
                    value.push(character);
                }
            }
            Some('"') => match character {
                '"' => quote = None,
                '\\' => escaped = true,
                _ => value.push(character),
            },
            Some(_) => unreachable!("loop goal parser only stores supported quote characters"),
            None => match character {
                '\'' | '"' => quote = Some(character),
                '\\' => escaped = true,
                value_character if value_character.is_whitespace() => {
                    value_end = index;
                    break;
                }
                _ => value.push(character),
            },
        }
    }
    if quote.is_some() || escaped {
        return Err(MezError::invalid_args(
            "/loop --goal contains invalid quoting",
        ));
    }
    if value.trim().is_empty() {
        return Err(MezError::invalid_args(
            "/loop --goal requires a non-empty string",
        ));
    }
    Ok((value, &input[value_end..]))
}

/// Parses `/loop` arguments into conversation mode, optional limit override,
/// and original prompt text.
fn parse_agent_loop_args(args: &str) -> Result<ParsedAgentLoopArgs<'_>> {
    let mut remaining = args.trim();
    let mut mode = RuntimeAgentLoopMode::ReuseCurrentConversation;
    let mut max_iterations = None;
    let mut goal = None;

    loop {
        if remaining.is_empty() {
            return Ok(ParsedAgentLoopArgs {
                mode,
                max_iterations,
                goal,
                original_prompt: remaining,
            });
        }

        if let Some(rest) = remaining.strip_prefix("--fork")
            && rest.chars().next().is_none_or(char::is_whitespace)
        {
            if mode != RuntimeAgentLoopMode::ReuseCurrentConversation {
                return Err(MezError::invalid_args(
                    "/loop accepts at most one of --fork or --new",
                ));
            }
            mode = RuntimeAgentLoopMode::ForkEachIteration;
            remaining = rest.trim_start();
            continue;
        }

        if let Some(rest) = remaining.strip_prefix("--new")
            && rest.chars().next().is_none_or(char::is_whitespace)
        {
            if mode != RuntimeAgentLoopMode::ReuseCurrentConversation {
                return Err(MezError::invalid_args(
                    "/loop accepts at most one of --fork or --new",
                ));
            }
            mode = RuntimeAgentLoopMode::NewEachIteration;
            remaining = rest.trim_start();
            continue;
        }

        if let Some(rest) = remaining.strip_prefix("--limit") {
            let Some(next) = rest.chars().next() else {
                return Err(MezError::invalid_args(
                    "/loop --limit requires a positive integer",
                ));
            };
            let value_tail = if next == '=' {
                &rest[1..]
            } else if next.is_whitespace() {
                rest.trim_start()
            } else {
                return Ok(ParsedAgentLoopArgs {
                    mode,
                    max_iterations,
                    goal,
                    original_prompt: remaining,
                });
            };
            if max_iterations.is_some() {
                return Err(MezError::invalid_args(
                    "/loop --limit may only be provided once",
                ));
            }
            let value_end = value_tail
                .find(char::is_whitespace)
                .unwrap_or(value_tail.len());
            let (value, tail) = value_tail.split_at(value_end);
            if value.is_empty() {
                return Err(MezError::invalid_args(
                    "/loop --limit requires a positive integer",
                ));
            }
            let parsed = value
                .parse::<usize>()
                .map_err(|_| MezError::invalid_args("/loop --limit requires a positive integer"))?;
            if parsed == 0 {
                return Err(MezError::invalid_args(
                    "/loop --limit requires a positive integer",
                ));
            }
            max_iterations = Some(parsed);
            remaining = tail.trim_start();
            continue;
        }

        if let Some(rest) = remaining.strip_prefix("--goal") {
            let Some(next) = rest.chars().next() else {
                return Err(MezError::invalid_args(
                    "/loop --goal requires a non-empty string",
                ));
            };
            let value_tail = if next == '=' {
                &rest[1..]
            } else if next.is_whitespace() {
                rest.trim_start()
            } else {
                return Ok(ParsedAgentLoopArgs {
                    mode,
                    max_iterations,
                    goal,
                    original_prompt: remaining,
                });
            };
            if goal.is_some() {
                return Err(MezError::invalid_args(
                    "/loop --goal may only be provided once",
                ));
            }
            let (parsed_goal, tail) = parse_agent_loop_goal_value(value_tail)?;
            goal = Some(parsed_goal);
            remaining = tail.trim_start();
            continue;
        }

        return Ok(ParsedAgentLoopArgs {
            mode,
            max_iterations,
            goal,
            original_prompt: remaining,
        });
    }
}

/// Returns the trace and status label for a `/loop` conversation mode.
fn runtime_agent_loop_mode_name(mode: RuntimeAgentLoopMode) -> &'static str {
    match mode {
        RuntimeAgentLoopMode::ReuseCurrentConversation => "reuse_current_conversation",
        RuntimeAgentLoopMode::ForkEachIteration => "fork_each_iteration",
        RuntimeAgentLoopMode::NewEachIteration => "new_each_iteration",
    }
}

impl RuntimeSessionService {
    /// Runs the execute terminal command operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    pub fn execute_terminal_command(
        &mut self,
        primary_client_id: &mez_core::ids::ClientId,
        input: &str,
    ) -> Result<String> {
        self.require_live()?;
        if !self.session.is_attached_primary(primary_client_id) {
            return Err(MezError::forbidden(
                "operation requires an attached primary client",
            ));
        }
        let outcomes = execute_runtime_command_sequence(self, primary_client_id, input)?;
        Ok(runtime_command_outcomes_json(&outcomes))
    }

    /// Runs the execute terminal command async operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    pub async fn execute_terminal_command_async(
        &mut self,
        primary_client_id: &mez_core::ids::ClientId,
        input: &str,
    ) -> Result<String> {
        self.require_live()?;
        if !self.session.is_attached_primary(primary_client_id) {
            return Err(MezError::forbidden(
                "operation requires an attached primary client",
            ));
        }
        // The host actor intercepts snapshot sequences before awaiting this
        // method. Standalone async callers also get off-thread queries, without
        // requiring a provider worker or granting an interactive overlay.
        if let Some(prepared) = self.prepare_terminal_status_work(primary_client_id, input) {
            let work = prepared?;
            let render_work = work.clone();
            let result = tokio::time::timeout(
                std::time::Duration::from_secs(30),
                tokio::task::spawn_blocking(move || render_work.render()),
            )
            .await
            .map_err(|_| MezError::invalid_state("terminal status deadline exceeded"))
            .and_then(|joined| {
                joined.map_err(|_| MezError::invalid_state("terminal status worker failed"))
            })
            .and_then(|result| result);
            return self.complete_terminal_status_work(&work, result);
        }
        let outcomes =
            execute_runtime_command_sequence_async(self, primary_client_id, input).await?;
        Ok(runtime_command_outcomes_json(&outcomes))
    }

    /// Toggles the active pane's agent shell and emits the corresponding runtime event.
    /// Executes `/permissions ...` through the runtime permission command path.
    pub(super) fn execute_agent_shell_permissions_command(
        &mut self,
        pane_id: &str,
        input: &str,
    ) -> Result<AgentShellCommandOutcome> {
        let visibility = self
            .agent_shell_store()
            .get(pane_id)
            .map(|session| session.visibility)
            .ok_or_else(|| {
                MezError::new(
                    crate::error::MezErrorKind::NotFound,
                    "agent shell session not found for pane",
                )
            })?;
        let slash = parse_slash_command(input)?
            .ok_or_else(|| MezError::invalid_args("permissions command must be a slash command"))?;
        let invocation = runtime_single_permissions_invocation(&slash.args)?;
        let body = match invocation.name.as_str() {
            "permissions" => runtime_permissions_command(self, pane_id, &invocation)?,
            "list-command-rules" => runtime_list_command_rules_display(self.permission_policy()),
            "allow-command" | "deny-command" | "prompt-command" => {
                runtime_add_command_rule(self, &invocation)?
            }
            "remove-command-rule" => runtime_remove_command_rule(self, &invocation)?,
            "bypass-approvals" => runtime_bypass_approvals_command(self, &invocation)?,
            _ => {
                return Err(MezError::invalid_args(format!(
                    "permissions slash command cannot execute {}",
                    invocation.name
                )));
            }
        };
        if body.contains("changed=true") {
            Ok(AgentShellCommandOutcome::Mutated {
                command: "permissions".to_string(),
                body,
                visibility,
            })
        } else {
            Ok(AgentShellCommandOutcome::Display {
                command: "permissions".to_string(),
                body,
            })
        }
    }

    /// Executes `/approval ...` through the runtime approval-mode command path.
    pub(super) fn execute_agent_shell_approval_command(
        &mut self,
        pane_id: &str,
        input: &str,
    ) -> Result<AgentShellCommandOutcome> {
        let visibility = self
            .agent_shell_store()
            .get(pane_id)
            .map(|session| session.visibility)
            .ok_or_else(|| {
                MezError::new(
                    crate::error::MezErrorKind::NotFound,
                    "agent shell session not found for pane",
                )
            })?;
        let slash = parse_slash_command(input)?
            .ok_or_else(|| MezError::invalid_args("approval command must be a slash command"))?;
        let invocation = runtime_single_approval_invocation(&slash.args)?;
        let body = runtime_approval_command(self, pane_id, &invocation)?;
        if body.contains("changed=true") {
            Ok(AgentShellCommandOutcome::Mutated {
                command: "approval".to_string(),
                body,
                visibility,
            })
        } else {
            Ok(AgentShellCommandOutcome::Display {
                command: "approval".to_string(),
                body,
            })
        }
    }

    /// Executes `/approve` by deciding a pending pane-local agent approval.
    ///
    /// The command intentionally reuses the `approval/decide` control method so
    /// audit records, persistent shell rules, hooks, and blocked-action resume
    /// behavior stay identical to approval decisions made by external clients.
    pub(super) fn execute_agent_shell_approve_command(
        &mut self,
        primary_client_id: &mez_core::ids::ClientId,
        pane_id: &str,
        input: &str,
    ) -> Result<AgentShellCommandOutcome> {
        let visibility = self
            .agent_shell_store()
            .get(pane_id)
            .map(|session| session.visibility)
            .ok_or_else(|| {
                MezError::new(
                    crate::error::MezErrorKind::NotFound,
                    "agent shell session not found for pane",
                )
            })?;
        let slash = parse_slash_command(input)?
            .ok_or_else(|| MezError::invalid_args("approve command must be a slash command"))?;
        let args = slash.args.trim();
        let (selection, action_kind, action_summary) = {
            let pending = self
                .blocked_approvals()
                .pending()
                .into_iter()
                .filter(|approval| approval.pane_id == pane_id)
                .collect::<Vec<_>>();
            if matches!(args, "list" | "pending") {
                return Ok(AgentShellCommandOutcome::Display {
                    command: "approve".to_string(),
                    body: agent_approve_pending_display(pane_id, &pending),
                });
            }
            let selection = parse_agent_approve_selection(args, pane_id, &pending)?;
            let approval = self
                .blocked_approvals()
                .get(&selection.approval_id)
                .filter(|approval| {
                    approval.pane_id == pane_id && approval.state == BlockedApprovalState::Pending
                })
                .ok_or_else(|| {
                    MezError::invalid_args(format!(
                        "pending approval {} was not found for pane {pane_id}",
                        selection.approval_id
                    ))
                })?;
            (
                selection,
                approval.action_kind.clone(),
                approval.action_summary.clone(),
            )
        };
        let idempotency_key = format!(
            "agent-approve-{}-{}",
            selection.approval_id,
            current_unix_seconds()
        );
        let request = format!(
            r#"{{"jsonrpc":"2.0","id":"agent-approve","method":"approval/decide","params":{{"approval_id":"{}","decision":"approve","scope":{{"persistence":"{}"}},"idempotency_key":"{}"}}}}"#,
            json_escape(&selection.approval_id),
            selection.scope.as_str(),
            json_escape(&idempotency_key)
        );
        let response = self.dispatch_runtime_control_body(&request, primary_client_id);
        if let Some(message) = agent_approve_control_error_message(&response) {
            return Err(MezError::invalid_args(message));
        }
        Ok(AgentShellCommandOutcome::Mutated {
            command: "approve".to_string(),
            body: format!(
                "approval {} approved scope={} action={} summary={}",
                selection.approval_id,
                selection.scope.as_str(),
                action_kind,
                agent_approval_summary_preview(&action_summary)
            ),
            visibility,
        })
    }

    /// Executes `/sandbox trust` for a pending request or explicit project root.
    ///
    /// Trust decisions reuse the runtime `project/trust/decide` path so the
    /// trust database, config-layer reload, lifecycle events, and audit records
    /// stay identical to decisions made through the control API.
    pub(super) fn execute_agent_shell_trust_command(
        &mut self,
        primary_client_id: &mez_core::ids::ClientId,
        pane_id: &str,
        input: &str,
    ) -> Result<AgentShellCommandOutcome> {
        let visibility = self
            .agent_shell_store()
            .get(pane_id)
            .map(|session| session.visibility)
            .ok_or_else(|| {
                MezError::new(
                    crate::error::MezErrorKind::NotFound,
                    "agent shell session not found for pane",
                )
            })?;
        let slash = parse_slash_command(input)?
            .ok_or_else(|| MezError::invalid_args("trust command must be a slash command"))?;
        let args = match slash.name.as_str() {
            "sandbox" => slash
                .args
                .strip_prefix("trust")
                .filter(|tail| tail.is_empty() || tail.starts_with(char::is_whitespace))
                .map(str::trim_start)
                .ok_or_else(|| {
                    MezError::invalid_args("trust executor received another sandbox command")
                })?,
            "trust" => slash.args.trim(),
            _ => {
                return Err(MezError::invalid_args(
                    "trust executor received another slash command",
                ));
            }
        };
        let pending = self.pending_project_trust_requests_for_agent_work();
        if matches!(args, "list" | "pending") {
            return Ok(AgentShellCommandOutcome::Display {
                command: "trust".to_string(),
                body: agent_project_trust_pending_display(&pending),
            });
        }
        let agent_working_directory = self.agent_effective_working_directory(pane_id);
        let selection =
            agent_resolve_project_trust_target(args, &pending, agent_working_directory.as_deref())?;
        let (root, overlays) = match selection {
            AgentProjectTrustTarget::Pending(request) => {
                (request.project_root, request.overlay_files.len())
            }
            AgentProjectTrustTarget::Explicit(root) => (root, 0),
        };
        let root_text = root.to_string_lossy().to_string();
        let idempotency_key = format!(
            "agent-trust-{}-{}",
            current_unix_seconds(),
            agent_approval_summary_preview(&root_text)
        );
        let request = format!(
            r#"{{"jsonrpc":"2.0","id":"agent-trust","method":"project/trust/decide","params":{{"project_root":"{}","decision":"trust","idempotency_key":"{}"}}}}"#,
            json_escape(&root_text),
            json_escape(&idempotency_key)
        );
        let response = self.dispatch_runtime_control_body(&request, primary_client_id);
        if let Some(message) = agent_approve_control_error_message(&response) {
            return Err(MezError::invalid_args(message));
        }
        let persistence_path = self
            .integration
            .project_trust_database_path()
            .map(|path| path.to_string_lossy().to_string())
            .unwrap_or_else(|| "unconfigured".to_string());
        Ok(AgentShellCommandOutcome::Mutated {
            command: "trust".to_string(),
            body: format!(
                "project trust granted root={} persisted={} persistence_path={} overlays={}",
                agent_path_preview(&root),
                self.integration.project_trust_database_path().is_some(),
                agent_approval_summary_preview(&persistence_path),
                overlays
            ),
            visibility,
        })
    }

    /// Runs the stop agent turn for pane operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    pub(super) fn stop_agent_turn_for_pane(
        &mut self,
        pane_id: &str,
    ) -> Result<RuntimeAgentTurnStop> {
        let turn_id = self
            .agent_shell_store()
            .get(pane_id)
            .and_then(|session| session.running_turn_id.clone())
            .or_else(|| {
                self.agent_scheduler()
                    .queued_turns()
                    .find(|work| work.pane_id.as_deref() == Some(pane_id))
                    .map(|work| work.turn_id.clone())
            })
            .ok_or_else(|| MezError::invalid_state("agent shell session has no running turn"))?;
        let turn = self
            .agent_turn_ledger()
            .turn(&turn_id)
            .cloned()
            .ok_or_else(|| MezError::new(crate::error::MezErrorKind::NotFound, "turn not found"))?;
        if turn.pane_id != pane_id
            || self
                .agent_shell_store()
                .get(pane_id)
                .is_none_or(|session| session.session_id != turn.conversation_id)
        {
            return Err(MezError::invalid_state(
                "stopped turn no longer owns the pane binding",
            ));
        }
        self.request_agent_worker_cancellation_for_turn(&turn_id);
        // Safe cancellation remains available during refusal. Its original
        // result must still be retained; cancellation cannot authorize cleanup.
        self.ensure_provider_failure_pane_open(pane_id)?;
        self.revoke_completion_paint(&turn_id);
        if let Some(error) = self.stopped_native_archive_refusal(&turn) {
            return Err(error);
        }
        let scope = self.begin_completion_scope(&turn_id, CompletionScope::Stop);
        let result = self.stop_agent_turn_after_completion_guard(pane_id, &turn, turn_id.clone());
        self.end_completion_scope(scope, "stop_finalization", true, result)
    }

    /// Runs after exact target validation and unconditional worker cancellation.
    /// Original-group handoff precedes task-result and shell-binding mutations.
    fn stop_agent_turn_after_completion_guard(
        &mut self,
        pane_id: &str,
        turn: &AgentTurnRecord,
        turn_id: String,
    ) -> Result<RuntimeAgentTurnStop> {
        self.prepare_completion_forced_retirement(turn)?;
        let prepared_loop_parent_objective = if let Some(loop_turn) = self.agent_loop_turn(&turn_id)
            && let Some(state) = self.agent_loop_state_by_id(&loop_turn.loop_id)
        {
            Some(self.preflight_agent_loop_parent_objective(state)?)
        } else {
            None
        };
        let scheduler_cancelled = self.cancel_agent_work(&turn_id);
        let interrupted_shell_transactions =
            self.cancel_live_shell_transactions_for_turn(&turn_id)?;
        let turn_was_already_terminal = matches!(
            turn.state,
            AgentTurnState::Completed | AgentTurnState::Failed | AgentTurnState::Interrupted
        );
        let awaiting_redirection =
            !turn_was_already_terminal && self.retain_subagent_interruption_for_redirection(turn);
        let routed_cleanup_error = self.cancel_routed_workflow_for_parent(&turn_id).err();
        let session = if turn_was_already_terminal {
            let running_in_shell = self
                .agent_shell_store()
                .get(pane_id)
                .and_then(|session| session.running_turn_id.as_deref())
                == Some(turn_id.as_str());
            let session = if running_in_shell {
                let finished = self
                    .agent_shell_store_mut()
                    .finish_turn(pane_id, &turn_id)?
                    .clone();
                if finished.visibility == AgentShellVisibility::Hidden {
                    self.advance_pane_shell_prompt_after_agent_exit(pane_id)?;
                }
                finished
            } else {
                self.agent_shell_store_mut()
                    .ensure_session(pane_id)?
                    .clone()
            };
            self.agent_turn_contexts_mut().remove(&turn_id);
            self.agent_turn_executions_mut().remove(&turn_id);
            self.clear_agent_failure_feedback_attempts_for_turn(&turn_id);
            self.clear_agent_action_bookkeeping_for_turn(&turn_id);
            self.clear_joined_subagent_dependencies_for_turn(&turn_id);
            self.remove_agent_turn_model_profile(&turn_id);
            self.remove_pending_agent_provider_task(&turn_id);
            self.remove_claimed_agent_provider_task(&turn_id);
            self.clear_blocked_agent_approvals_for_turn(&turn_id);
            self.start_ready_agent_turns()?;
            self.checkpoint_agent_session_metadata()?;
            session
        } else {
            if !awaiting_redirection {
                self.emit_cancelled_subagent_task_result(turn)?;
            }
            if self
                .agent_shell_store()
                .get(pane_id)
                .and_then(|session| session.running_turn_id.as_deref())
                == Some(turn_id.as_str())
            {
                self.finish_agent_turn(pane_id, &turn_id, AgentTurnState::Interrupted)?
            } else {
                self.finish_agent_turn_without_shell_session(turn, AgentTurnState::Interrupted)?
                    .ok_or_else(|| {
                        MezError::invalid_state(
                            "stopped agent turn no longer has a live pane shell session",
                        )
                    })?
            }
        };
        if !awaiting_redirection
            && let Some(loop_turn) = self.agent_loop_turn(&turn_id).cloned()
            && let Some(state) = self.agent_loop_state_by_id(&loop_turn.loop_id).cloned()
        {
            self.restore_agent_loop_parent_conversation(
                &loop_turn.pane_id,
                &state,
                prepared_loop_parent_objective.flatten().as_deref(),
            )?;
            self.remove_agent_loop_state_by_id(&loop_turn.loop_id);
        }
        self.append_lifecycle_event(
            EventKind::AgentStatus,
            format!(
                r#"{{"pane_id":"{}","agent_prompt_turn":"{}","state":"{}","awaiting_redirection":{},"interrupted_shell_transactions":{}}}"#,
                json_escape(pane_id),
                json_escape(&turn_id),
                if awaiting_redirection {
                    "interrupted"
                } else {
                    "cancelled"
                },
                awaiting_redirection,
                interrupted_shell_transactions
            ),
        )?;
        let stopped = RuntimeAgentTurnStop {
            turn_id,
            scheduler_cancelled,
            interrupted_shell_transactions,
            awaiting_redirection,
            visibility: session.visibility,
        };
        if let Some(error) = routed_cleanup_error {
            return Err(error);
        }
        Ok(stopped)
    }

    /// Runs the cancel live shell transactions for turn operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    pub(super) fn cancel_live_shell_transactions_for_turn(
        &mut self,
        turn_id: &str,
    ) -> Result<usize> {
        self.request_agent_worker_cancellation_for_turn(turn_id);
        let cancelled = self.running_shell_transaction_targets_for_turn(turn_id);
        let preview = self.retire_agent_shell_output_previews_for_turn(turn_id);
        self.note_completion_optional_error(turn_id, preview.map(|_| ()));
        let retirement = self.retire_action_presentation_progress_for_turn(turn_id);
        for (_, error) in retirement.errors {
            self.note_completion_optional_error(turn_id, Err(error));
        }
        if cancelled.is_empty() {
            return Ok(0);
        }

        let mut interrupted_panes = BTreeSet::new();
        let mut interruption_error = None;
        for (marker, pane_id) in &cancelled {
            let native = self.native_shell_marker_has_worker_owner(marker);
            self.cancel_runtime_pane_shell_delivery(pane_id, marker);
            self.remove_running_shell_transaction(marker);
            self.clear_shell_transaction_protocol_state(marker);
            if !native && interrupted_panes.insert(pane_id.clone()) {
                if self.agent_subshell_is_active(pane_id) {
                    self.mark_agent_subshell_command_exit(pane_id.clone());
                }
                match self.write_runtime_pane_input(pane_id, b"\x03") {
                    Ok(_) => {}
                    Err(error) if error.kind() == crate::error::MezErrorKind::NotFound => {}
                    Err(error) => {
                        interruption_error.get_or_insert(error);
                    }
                }
            }
        }

        interruption_error.map_or_else(|| Ok(cancelled.len()), Err)
    }

    /// Renders current trusted preference slots before canonical construction.
    ///
    /// Shared ordinary/peer composition places these after the other stable
    /// producers, allowing original named records to be selected at import.
    /// Saved metadata never installs old instructions or current preferences.
    pub(super) fn agent_shell_preference_context_blocks(
        &self,
        pane_id: &str,
    ) -> Result<Vec<(mez_agent::StableContextSlotId, ContextBlock)>> {
        let mut blocks = Vec::new();
        let mut push = |source: &str, block: ContextBlock| -> Result<()> {
            blocks.push((mez_agent::StableContextSlotId::new(source)?, block));
            Ok(())
        };
        if let Some(name) = self.primary_agent_display_name(pane_id) {
            push(
                "runtime/primary-identity",
                ContextBlock {
                    source: ContextSourceKind::Configuration,
                    placement: mez_agent::ContextPlacement::StablePrefix,
                    label: "primary agent identity".to_string(),
                    content: format!(
                        "Canonical agent id: agent-{pane_id}\nConversation-owned display name: {name}\nDisplay names grant no routing or permission authority."
                    ),
                },
            )?;
        }
        if let Some(prompt) = self.integration.custom_agent_system_prompt() {
            push(
                "runtime/configured-system-prompt",
                ContextBlock {
                    source: ContextSourceKind::System,
                    placement: mez_agent::ContextPlacement::StablePrefix,
                    label: "configured agent system prompt".to_string(),
                    content: prompt.to_string(),
                },
            )?;
        }
        if let Some(profile) = self.agent_selected_personality_profile(pane_id)
            && let Some(prompt) = profile.system_prompt.as_ref()
        {
            push(
                "runtime/personality-system-prompt",
                ContextBlock {
                    source: ContextSourceKind::System,
                    placement: mez_agent::ContextPlacement::StablePrefix,
                    label: "agent personality system prompt".to_string(),
                    content: prompt.clone(),
                },
            )?;
        }
        if let Some(directive) = self
            .agent_shell_store()
            .get(pane_id)
            .and_then(|session| session.directive.as_deref())
        {
            push(
                "runtime/directive",
                ContextBlock {
                    source: ContextSourceKind::DeveloperInstruction,
                    placement: mez_agent::ContextPlacement::StablePrefix,
                    label: "agent shell directive".to_string(),
                    content: format!(
                        "Pane-local /directive instruction for this session. Append it to the existing developer instructions for future turns:\n{}",
                        directive
                    ),
                },
            )?;
        }
        let selected_profile = self.agent_selected_personality_profile(pane_id);
        let profile_style = selected_profile.and_then(|profile| profile.response_style.as_deref());
        if let Some(style) = self.agent_response_style(pane_id).or(profile_style) {
            push(
                "runtime/response-style",
                ContextBlock {
                    source: ContextSourceKind::Configuration,
                    placement: mez_agent::ContextPlacement::StablePrefix,
                    label: "agent shell personality".to_string(),
                    content: format!("Response style preference for this pane: {style}."),
                },
            )?;
        }
        Ok(blocks)
    }

    /// Runs the start agent prompt turn operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    pub(super) fn start_agent_prompt_turn(
        &mut self,
        pane_id: &str,
        prompt: &str,
    ) -> Result<RuntimeAgentPromptTurnStart> {
        self.start_agent_prompt_turn_inner(pane_id, prompt, None, None, None)
    }

    /// Returns whether a pane still has a running or queued turn owned by its loop controller.
    fn pane_has_active_agent_loop_turn(&self, pane_id: &str) -> bool {
        let running_loop_turn_active = self
            .agent_shell_store()
            .get(pane_id)
            .and_then(|session| session.running_turn_id.as_deref())
            .and_then(|turn_id| self.agent_loop_turn(turn_id))
            .is_some_and(|loop_turn| loop_turn.pane_id == pane_id);
        let queued_loop_turn_active = self.agent_scheduler().queued_turns().any(|work| {
            work.pane_id.as_deref() == Some(pane_id)
                && self
                    .agent_loop_turn(&work.turn_id)
                    .is_some_and(|loop_turn| loop_turn.pane_id == pane_id)
        });
        running_loop_turn_active || queued_loop_turn_active
    }

    /// Starts a `/loop` command by creating the first loop-owned work turn.
    pub(super) fn execute_agent_shell_loop_command(
        &mut self,
        pane_id: &str,
        input: &str,
    ) -> Result<AgentShellCommandOutcome> {
        self.execute_agent_shell_loop_command_with_origin(pane_id, input, false)
    }

    /// Macro delivery owns the loop request, but not an executable submit hook.
    pub(in crate::runtime) fn execute_macro_step_loop_command(
        &mut self,
        pane_id: &str,
        input: &str,
    ) -> Result<AgentShellCommandOutcome> {
        self.execute_agent_shell_loop_command_with_origin(pane_id, input, true)
    }

    fn execute_agent_shell_loop_command_with_origin(
        &mut self,
        pane_id: &str,
        input: &str,
        automatic: bool,
    ) -> Result<AgentShellCommandOutcome> {
        let work = self.capture_loop_source_work(pane_id, input, None)?;
        let read = work.execute()?;
        self.adopt_loop_source(&work, &read, automatic)
    }

    /// Starts only from an explicitly supplied source result. This boundary
    /// never rereads source history after the worker has frozen it.
    fn start_agent_loop_with_source(
        &mut self,
        pane_id: &str,
        input: &str,
        parent_frozen_replay: Option<crate::runtime::control::RuntimeFrozenReplayHistory>,
        parent_history: Option<crate::runtime::control::RuntimeAgentTranscriptContext>,
        parent_objective: Option<&str>,
        automatic: bool,
    ) -> Result<AgentShellCommandOutcome> {
        let invocation = parse_slash_command(input)?.ok_or_else(|| {
            MezError::invalid_args("loop command must be submitted as an agent slash command")
        })?;
        let parsed = parse_agent_loop_args(invocation.args.trim())?;
        if parsed.original_prompt.is_empty() {
            return Err(MezError::invalid_args("/loop requires a non-empty prompt"));
        }
        if self.agent_loop_is_active(pane_id) {
            if self.pane_has_active_agent_loop_turn(pane_id) {
                return Err(MezError::conflict(
                    "an agent loop is already active for this pane",
                ));
            }
            return Err(MezError::conflict(
                "previous loop restoration has not settled",
            ));
        }
        let parent_allowed_actions =
            self.capture_agent_session_allowed_actions_for_pane(pane_id)?;
        let parent_session = self.agent_shell_store().get(pane_id).ok_or_else(|| {
            MezError::new(
                crate::error::MezErrorKind::NotFound,
                "agent shell session not found for pane",
            )
        })?;
        let parent_conversation_id = parent_session.session_id.clone();
        let parent_native_directory = parent_session.native_directory_snapshot().cloned();
        let parent_transcript_entries = parent_session.transcript_entries;
        let parent_transcript_high_water = parent_session.transcript_high_water;
        let parent_display_name = parent_session.display_name.clone();
        let parent_prompt_cache_lineage_id = parent_session.prompt_cache_lineage_id.clone();
        let parent_no_store_source = parent_session.ephemeral.then(|| {
            crate::runtime::agent_state::RuntimeLoopNoStoreSource {
                conversation_id: parent_session
                    .ephemeral_transcript_source_conversation_id
                    .clone(),
                entries: parent_session.ephemeral_transcript_source_entries,
            }
        });
        if parent_frozen_replay
            .as_ref()
            .is_some_and(|source| source.conversation().as_str() != parent_conversation_id)
        {
            return Err(MezError::conflict(
                "prepared loop source has a foreign conversation",
            ));
        }
        let parent_transcript_high_water = parent_frozen_replay
            .as_ref()
            .filter(|_| parent_no_store_source.is_none())
            .map_or(parent_transcript_high_water, |source| {
                source.archive_frontier()
            });
        let max_iterations = parsed.max_iterations.unwrap_or(self.agent_loop_limit());
        let loop_id = format!("loop-{}", Self::runtime_new_agent_conversation_id());
        if parsed.mode != RuntimeAgentLoopMode::ReuseCurrentConversation {
            self.retain_agent_loop_parent_projection(&loop_id, pane_id);
        }
        let parent_legacy_history = (parsed.mode == RuntimeAgentLoopMode::ForkEachIteration
            && parent_frozen_replay.is_none())
        .then(|| parent_history.clone().map(RuntimeLoopHistory::new))
        .flatten();
        self.insert_agent_loop_state(RuntimeAgentLoopState {
            loop_id,
            operation_started_at_unix_seconds: current_unix_seconds(),
            invoking_pane_id: pane_id.to_string(),
            execution_pane_id: pane_id.to_string(),
            original_prompt: parsed.original_prompt.to_string(),
            goal: parsed.goal,
            mode: parsed.mode,
            parent_conversation_id: parent_conversation_id.clone(),
            parent_native_directory,
            work_conversation_id: None,
            parent_transcript_entries,
            parent_transcript_high_water,
            parent_frozen_replay,
            parent_legacy_history,
            parent_no_store_source,
            parent_allowed_actions,
            parent_display_name,
            parent_prompt_cache_lineage_id: Some(parent_prompt_cache_lineage_id),
            iteration: 1,
            emitted_apply_patch: false,
            max_iterations,
            routed_parent_turn_id: None,
            routed_worker_profile: None,
            completion: None,
        });
        let prompt_entry = self.presentation_entry(
            pane_id,
            mez_core::presentation::PresentationOccurrenceBasis::LocalAcceptance,
        );
        let started = match self.start_agent_loop_work_turn_with_history(
            pane_id,
            parent_history,
            automatic,
        ) {
            Ok(started) => started,
            Err(error) => {
                if let Some(state) = self.agent_loop_state(pane_id).cloned() {
                    self.restore_agent_loop_parent_conversation(pane_id, &state, parent_objective)?;
                    self.remove_agent_loop_state_by_id(&state.loop_id);
                }
                return Err(error);
            }
        };
        self.with_presentation_entry(pane_id, prompt_entry, |service| {
            service.append_agent_user_prompt_to_terminal_buffer(pane_id, input)
        })?;
        let visibility = self.agent_shell_visibility_for_pane(pane_id)?;
        Ok(AgentShellCommandOutcome::Mutated {
            command: "loop".to_string(),
            body: format!(
                "pane={} agent_prompt_turn={} loop_iteration=1 loop_limit={} mode={} parent_conversation={} state={}",
                pane_id,
                started.turn_id,
                max_iterations,
                runtime_agent_loop_mode_name(parsed.mode),
                parent_conversation_id,
                runtime_agent_turn_state_name(started.state)
            ),
            visibility,
        })
    }

    /// Starts one loop-owned work turn using the current pane loop state.
    pub(crate) fn start_agent_loop_work_turn(
        &mut self,
        pane_id: &str,
    ) -> Result<RuntimeAgentPromptTurnStart> {
        self.start_agent_loop_work_turn_with_history(pane_id, None, true)
    }

    /// The first iteration consumes the worker's admitted history. Isolated
    /// iterations always use the original immutable source or explicit empty
    /// history; reuse continuations retain the ordinary current-history path.
    pub(in crate::runtime) fn start_agent_loop_work_turn_with_history(
        &mut self,
        pane_id: &str,
        initial_history: Option<crate::runtime::control::RuntimeAgentTranscriptContext>,
        automatic: bool,
    ) -> Result<RuntimeAgentPromptTurnStart> {
        let state = self
            .agent_loop_state(pane_id)
            .cloned()
            .ok_or_else(|| MezError::invalid_state("agent loop state is unavailable"))?;
        #[cfg(test)]
        if state.routed_parent_turn_id.is_some()
            && self.take_routed_loop_continuation_queue_failure_for_tests()
        {
            return Err(MezError::invalid_state(
                "injected routed loop continuation queue failure",
            ));
        }
        let (session_id, transcript_entries) =
            self.prepare_agent_loop_work_conversation(pane_id, &state)?;
        let prompt = runtime_agent_loop_work_prompt(&state);
        let history = match state.mode {
            RuntimeAgentLoopMode::ReuseCurrentConversation => initial_history,
            RuntimeAgentLoopMode::ForkEachIteration => Some(
                if let Some(frozen) = self.frozen_replay_binding(pane_id, &session_id) {
                    frozen.history()
                } else {
                    state
                        .parent_legacy_history
                        .as_ref()
                        .ok_or_else(|| {
                            MezError::invalid_state("loop legacy source was not captured")
                        })?
                        .history()
                },
            ),
            RuntimeAgentLoopMode::NewEachIteration => Some(
                crate::runtime::control::execute_runtime_agent_prompt_history_work(
                    crate::runtime::control::RuntimeAgentPromptHistoryWork {
                        frozen_replay: None,
                        memory_blocks: Vec::new(),
                        transcript_work: None,
                    },
                )?,
            ),
        };
        // Neither a settled predecessor nor a prepared history result grants
        // authority to execute the next iteration's independent submit hooks.
        self.check_agent_prompt_submission(
            pane_id,
            &prompt,
            automatic && self.runtime_budget_assembly_enabled(),
        )?;
        let history = if let Some(mut history) = history {
            if state.mode != RuntimeAgentLoopMode::ReuseCurrentConversation {
                history.source = Some(
                    crate::runtime::control::RuntimeAgentHistorySource::with_target_policy(
                        history.source.unwrap_or_else(
                            crate::runtime::control::RuntimeAgentHistorySource::absent,
                        ),
                        true,
                    ),
                );
            }
            history
        } else {
            self.runtime_agent_history_epoch_context(pane_id)?
        };
        let started = self.start_agent_prompt_turn_with_history(
            pane_id,
            &prompt,
            None,
            None,
            None,
            (history, Vec::new(), None),
        )?;
        self.insert_agent_loop_turn(
            started.turn_id.clone(),
            RuntimeAgentLoopTurn {
                loop_id: state.loop_id.clone(),
                pane_id: pane_id.to_string(),
                kind: RuntimeAgentLoopTurnKind::Work,
                iteration: state.iteration,
            },
        );
        let turn = self
            .agent_turn_ledger()
            .turns()
            .iter()
            .find(|turn| turn.turn_id == started.turn_id)
            .cloned()
            .ok_or_else(|| MezError::invalid_state("queued loop work turn is unavailable"))?;
        self.register_routed_loop_continuation(&state, &turn)?;
        self.append_agent_trace_turn_event(
            pane_id,
            &started.turn_id,
            &format!(
                "loop work queued iteration={} limit={} mode={} parent_conversation={} conversation_id={} entries={}",
                state.iteration,
                state.max_iterations,
                runtime_agent_loop_mode_name(state.mode),
                state.parent_conversation_id,
                session_id,
                transcript_entries
            ),
        )?;
        Ok(started)
    }

    /// Prepares the pane conversation binding for one loop-owned work turn.
    fn prepare_agent_loop_work_conversation(
        &mut self,
        pane_id: &str,
        state: &RuntimeAgentLoopState,
    ) -> Result<(String, u64)> {
        if state.mode == RuntimeAgentLoopMode::ReuseCurrentConversation {
            let session = self.agent_shell_store().get(pane_id).ok_or_else(|| {
                MezError::new(
                    crate::error::MezErrorKind::NotFound,
                    "agent shell session not found for pane",
                )
            })?;
            return Ok((session.session_id.clone(), session.transcript_entries));
        }
        // Only an exact routed continuation or the installed ordinary loop can
        // carry existing cleanup proofs across this code-owned binding.
        // Independent resume has no token. Keep binding and proof atomic before later
        // fallible queue/trace work, whose recovery can itself fail.
        let cleanup = self.prepare_routed_loop_cleanup_rebind(state);
        let previous = self
            .agent_shell_store()
            .get(pane_id)
            .cloned()
            .ok_or_else(|| MezError::invalid_state("loop work shell is unavailable"))?;
        let previous_frozen = self
            .frozen_replay_binding(pane_id, &previous.session_id)
            .cloned();
        let target = Self::runtime_new_agent_conversation_id();
        let owned_cleanup = self.prepare_loop_work_cleanup_rebind(state, &target)?;
        let fork = state.mode == RuntimeAgentLoopMode::ForkEachIteration;
        let bound: Result<(String, u64)> =
            if let Some(source) = state.parent_frozen_replay.as_ref().filter(|_| fork) {
                self.bind_ephemeral_replay_history(
                    pane_id,
                    &target,
                    source,
                    state.parent_prompt_cache_lineage_id.clone(),
                )
            } else {
                self.agent_shell_store_mut()
                    .bind_ephemeral_conversation_with_lineage_and_transcript_source(
                        pane_id,
                        &target,
                        0,
                        if fork {
                            state.parent_prompt_cache_lineage_id.clone()
                        } else {
                            None
                        },
                        fork.then(|| state.parent_conversation_id.clone()),
                        if fork {
                            state.parent_transcript_high_water
                        } else {
                            0
                        },
                    )
                    .map(|session| (session.session_id.clone(), session.transcript_entries))
                    .map_err(MezError::from)
            };
        let binding = match bound {
            Ok(binding) => binding,
            Err(error) => {
                // Lower binding validation can fail after partial mutation.
                self.agent_shell_store_mut()
                    .restore_session(pane_id, previous)?;
                self.set_frozen_replay_binding(pane_id, previous_frozen);
                return Err(error);
            }
        };
        if let Err(error) =
            self.capture_runtime_budget_inheritance(&state.parent_conversation_id, pane_id)
        {
            self.agent_shell_store_mut()
                .restore_session(pane_id, previous)?;
            self.set_frozen_replay_binding(pane_id, previous_frozen);
            return Err(error);
        }
        if let Some(cleanup) = cleanup
            && let Err(error) = self.commit_routed_cleanup_rebind(cleanup, &target)
        {
            self.agent_shell_store_mut()
                .restore_session(pane_id, previous)?;
            self.set_frozen_replay_binding(pane_id, previous_frozen);
            return Err(error);
        }
        if let Some(cleanup) = owned_cleanup
            && let Err(error) = self.commit_owned_loop_cleanup_rebind(cleanup)
        {
            self.agent_shell_store_mut()
                .restore_session(pane_id, previous)?;
            self.set_frozen_replay_binding(pane_id, previous_frozen);
            return Err(error);
        }
        self.agent_shell_store_mut()
            .restore_allowed_actions(pane_id, state.parent_allowed_actions.clone())?;
        // Publish workspace inheritance only after this controller actually
        // installed the ephemeral binding and committed its cleanup proofs.
        // A different CID, even with identical history labels,
        // cannot borrow the frozen parent workspace.
        let installed = self
            .agent_loop_state_mut_by_id(&state.loop_id)
            .ok_or_else(|| {
                MezError::invalid_state("loop controller disappeared during work binding")
            })?;
        installed.work_conversation_id = Some(binding.0.clone());
        Ok(binding)
    }

    /// Restores the pane's durable parent conversation after a loop-owned
    /// ephemeral fork attempt finishes or is interrupted.
    pub(crate) fn restore_agent_loop_parent_conversation(
        &mut self,
        pane_id: &str,
        state: &RuntimeAgentLoopState,
        objective: Option<&str>,
    ) -> Result<()> {
        if state.mode == RuntimeAgentLoopMode::ReuseCurrentConversation {
            return Ok(());
        }
        let completion_restore = self.prepare_completion_provider_loop_restore(pane_id, state)?;
        if let Some(parent_turn_id) = state.routed_parent_turn_id.as_deref() {
            if self.agent_shell_store().get(pane_id).is_none() {
                return Ok(());
            }
            // This is the workflow's own same-incarnation restoration, not
            // independent resume. Preserve immutable delegation attribution
            // while observing only its current cleanup binding. No execution
            // fence is introduced: normal handoff may still run in the child.
            let cleanup = self.prepare_routed_cleanup_parent_restore(state);
            let previous = self
                .agent_shell_store()
                .get(pane_id)
                .cloned()
                .ok_or_else(|| MezError::invalid_state("routed parent shell is unavailable"))?;
            let previous_frozen = self
                .frozen_replay_binding(pane_id, &previous.session_id)
                .cloned();
            if let Err(error) = self
                .agent_shell_store_mut()
                .restore_conversation_for_running_turn_with_lineage(
                    pane_id,
                    parent_turn_id,
                    &state.parent_conversation_id,
                    mez_agent::AgentTranscriptPosition {
                        logical_high_water: state.parent_transcript_high_water,
                        active_raw_entries: state.parent_transcript_entries,
                    },
                    state.parent_prompt_cache_lineage_id.clone(),
                )
                .map(|_| ())
                .map_err(MezError::from)
                .and_then(|_| self.restore_agent_loop_parent_replay_binding(pane_id, state))
            {
                self.agent_shell_store_mut()
                    .restore_session(pane_id, previous)?;
                self.set_frozen_replay_binding(pane_id, previous_frozen);
                return Err(error);
            }
            if let Some(cleanup) = cleanup
                && let Err(error) = self
                    .commit_routed_cleanup_parent_restore(cleanup, &state.parent_conversation_id)
            {
                self.agent_shell_store_mut()
                    .restore_session(pane_id, previous)?;
                self.set_frozen_replay_binding(pane_id, previous_frozen);
                return Err(error);
            }
            Self::acknowledge_completion_provider_loop_restore(completion_restore);
            self.restore_agent_loop_parent_projection(&state.loop_id, pane_id);
            self.sync_prepared_runtime_agent_objective_for_conversation(
                pane_id,
                &state.parent_conversation_id,
                objective,
            )?;
            self.agent_shell_store_mut()
                .restore_allowed_actions(pane_id, state.parent_allowed_actions.clone())?;
            self.install_primary_agent_name(pane_id, state.parent_display_name.clone())?;
            if let Some(installed) = self.agent_loop_state_mut_by_id(&state.loop_id) {
                installed.work_conversation_id = None;
            }
            return Ok(());
        }
        let cleanup = self.prepare_owned_loop_cleanup_restore(state)?;
        let previous = self
            .agent_shell_store()
            .get(pane_id)
            .cloned()
            .ok_or_else(|| MezError::invalid_state("loop restoration shell is unavailable"))?;
        let previous_frozen = self
            .frozen_replay_binding(pane_id, &previous.session_id)
            .cloned();
        #[cfg(test)]
        let expected_rollback = previous.clone();
        let binding = if let Some(restore) = completion_restore.as_ref() {
            self.restore_completion_provider_loop_parent(restore)
        } else {
            let binding = if let Some(source) = &state.parent_no_store_source {
                self.agent_shell_store_mut()
                    .bind_ephemeral_conversation_with_lineage_and_transcript_source(
                        pane_id,
                        &state.parent_conversation_id,
                        state.parent_transcript_entries,
                        state.parent_prompt_cache_lineage_id.clone(),
                        source.conversation_id.clone(),
                        source.entries,
                    )
            } else {
                self.agent_shell_store_mut().bind_conversation_with_lineage(
                    pane_id,
                    &state.parent_conversation_id,
                    state.parent_transcript_entries,
                    state.parent_prompt_cache_lineage_id.clone(),
                )
            };
            binding
                .map(|_| ())
                .and_then(|_| {
                    self.agent_shell_store_mut()
                        .restore_transcript_position(
                            pane_id,
                            mez_agent::AgentTranscriptPosition {
                                logical_high_water: state.parent_transcript_high_water,
                                active_raw_entries: state.parent_transcript_entries,
                            },
                        )
                        .map(|_| ())
                })
                .map_err(MezError::from)
        };
        let binding =
            binding.and_then(|_| self.restore_agent_loop_parent_replay_binding(pane_id, state));
        if let Err(error) = binding {
            let _rolled_back = self
                .agent_shell_store_mut()
                .restore_session(pane_id, previous)?;
            #[cfg(test)]
            Self::observe_completion_provider_loop_rollback(
                completion_restore.as_ref(),
                _rolled_back == &expected_rollback,
            );
            self.set_frozen_replay_binding(pane_id, previous_frozen);
            return Err(error);
        }
        if let Some(cleanup) = cleanup {
            #[cfg(test)]
            let committed = if completion_restore.is_some()
                && self.take_provider_handoff_fault_for_tests("loop_cleanup_commit")
            {
                Err(MezError::invalid_state(
                    "injected negative loop cleanup commit failure",
                ))
            } else {
                self.commit_owned_loop_cleanup_rebind(cleanup)
            };
            #[cfg(not(test))]
            let committed = self.commit_owned_loop_cleanup_rebind(cleanup);
            if let Err(error) = committed {
                let _rolled_back = self
                    .agent_shell_store_mut()
                    .restore_session(pane_id, previous)?;
                #[cfg(test)]
                Self::observe_completion_provider_loop_rollback(
                    completion_restore.as_ref(),
                    _rolled_back == &expected_rollback,
                );
                self.set_frozen_replay_binding(pane_id, previous_frozen);
                return Err(error);
            }
        }
        #[cfg(test)]
        let scoped_restore = completion_restore.is_some();
        Self::acknowledge_completion_provider_loop_restore(completion_restore);
        #[cfg(test)]
        if scoped_restore && self.take_provider_handoff_fault_for_tests("loop_after_commit") {
            return Err(MezError::invalid_state(
                "injected negative loop postcommit failure",
            ));
        }
        self.agent_shell_store_mut()
            .restore_allowed_actions(pane_id, state.parent_allowed_actions.clone())?;
        self.install_primary_agent_name(pane_id, state.parent_display_name.clone())?;
        self.restore_agent_loop_parent_projection(&state.loop_id, pane_id);
        self.sync_prepared_runtime_agent_objective_for_conversation(
            pane_id,
            &state.parent_conversation_id,
            objective,
        )?;
        if let Some(installed) = self.agent_loop_state_mut_by_id(&state.loop_id) {
            installed.work_conversation_id = None;
        }
        Ok(())
    }

    /// Reads the fallible parent objective metadata before loop restoration mutates bindings.
    pub(crate) fn preflight_agent_loop_parent_objective(
        &self,
        state: &RuntimeAgentLoopState,
    ) -> Result<Option<String>> {
        if state.mode == RuntimeAgentLoopMode::ReuseCurrentConversation
            || (state.routed_parent_turn_id.is_some()
                && self
                    .agent_shell_store()
                    .get(&state.invoking_pane_id)
                    .is_none())
        {
            return Ok(None);
        }
        let Some(store) = self.persistence.cloned_transcript_store() else {
            return Ok(None);
        };
        store
            .user_objective(&state.parent_conversation_id)
            .map_err(MezError::from)
    }

    /// Injects user steering input into the currently running pane turn.
    ///
    /// Provider requests already in flight cannot be edited, so the actor
    /// commits steering immediately to canonical chronology. Completion ingress
    /// discards any older provider generation whose consumed event high-water
    /// mark predates this event. The visible agent prompt has already logged the
    /// submitted user text before this helper runs.
    #[cfg(test)]
    pub(super) fn inject_agent_steering_for_running_turn(
        &mut self,
        pane_id: &str,
        input: &str,
    ) -> Result<Option<String>> {
        self.inject_agent_steering_with_display(pane_id, input, input)
    }

    /// Commits exact steering and retains its independent display source.
    pub(super) fn inject_agent_steering_with_display(
        &mut self,
        pane_id: &str,
        input: &str,
        display: &str,
    ) -> Result<Option<String>> {
        let Some(turn_id) = self
            .agent_shell_store()
            .get(pane_id)
            .and_then(|session| session.running_turn_id.as_deref())
            .map(str::to_string)
        else {
            return Ok(None);
        };
        let Some(turn) = self
            .agent_turn_ledger()
            .turns()
            .iter()
            .find(|turn| {
                turn.turn_id == turn_id
                    && turn.pane_id == pane_id
                    && matches!(
                        turn.state,
                        AgentTurnState::Running | AgentTurnState::Blocked
                    )
            })
            .cloned()
        else {
            return Ok(None);
        };
        let steering = AgentTurnSteering {
            input: input.to_string(),
            submitted_at_unix_seconds: current_unix_seconds(),
        };
        if self
            .agent_shell_store()
            .get(pane_id)
            .is_none_or(|session| session.session_id != turn.conversation_id)
        {
            return Err(MezError::conflict("steering turn conversation changed"));
        }
        self.check_new_steering_order()?;
        self.check_steering_receipt_capacity(&turn, input, display)?;
        let insertion = (|| {
            let context = self
                .agent_turn_contexts_mut()
                .get_mut(&turn.turn_id)
                .ok_or_else(|| {
                    MezError::invalid_state("runtime agent turn context is unavailable")
                })?;
            let steering_ordinal = context
                .blocks()
                .iter()
                .filter(|block| block.label.starts_with("user steering "))
                .count()
                .saturating_add(1);
            let steering_label = format!("user steering {steering_ordinal}");
            context
                .append_user_event(
                    steering_label,
                    mez_agent::agent_turn_steering_context_content(&steering),
                )
                .map_err(|error| MezError::invalid_state(error.to_string()))
        })();
        let sequence = match insertion {
            Ok(sequence) => sequence,
            Err(error) => {
                self.release_empty_steering_reservation(&turn);
                return Err(error);
            }
        };
        self.retain_steering_receipt(&turn, sequence.get(), input, display);
        // Canonical input and its occurrence receipt are already committed.
        // Optional diagnostics cannot undo acceptance or invite input replay.
        let presentation = self.append_agent_status_text_to_terminal_buffer(
            pane_id,
            &format!(
                "agent: applied steering input to current turn {} at event sequence {}",
                turn.turn_id,
                sequence.get()
            ),
        );
        let trace = self.append_agent_trace_turn_event(
            pane_id,
            &turn.turn_id,
            &format!(
                "user_steering applied reason=mid_turn_agent_prompt event_sequence={}",
                sequence.get()
            ),
        );
        if presentation.is_err() || trace.is_err() {
            let _ = self.append_lifecycle_event(
                EventKind::Diagnostic,
                r#"{"diagnostic":"accepted steering retained; presentation or trace unavailable"}"#
                    .to_string(),
            );
        }
        if turn.state == AgentTurnState::Running
            && !self.agent_turn_is_human_paused(&turn.turn_id)
            && !self.agent_provider_task_is_owned(&turn.turn_id)
            && self
                .agent_turn_executions()
                .get(&turn.turn_id)
                .is_some_and(runtime_execution_ready_for_provider_continuation)
        {
            self.queue_agent_provider_task(turn.turn_id.clone());
            let _ = self.append_agent_trace_turn_event(
                pane_id,
                &turn.turn_id,
                "provider_task queued reason=user_steering_ready_for_provider_continuation",
            );
        }
        Ok(Some(turn.turn_id))
    }

    /// Runs the start agent prompt turn with cooperation operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    pub(super) fn start_agent_prompt_turn_with_cooperation(
        &mut self,
        pane_id: &str,
        prompt: &str,
        cooperation_mode: Option<String>,
        initial_capability: Option<mez_agent::AgentCapability>,
        initial_model_selection: Option<mez_agent::AutoSizingSelection>,
    ) -> Result<RuntimeAgentPromptTurnStart> {
        self.start_agent_prompt_turn_inner(
            pane_id,
            prompt,
            cooperation_mode,
            initial_capability,
            initial_model_selection,
        )
    }

    /// Runs the start agent prompt turn inner operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    fn start_agent_prompt_turn_inner(
        &mut self,
        pane_id: &str,
        prompt: &str,
        cooperation_mode: Option<String>,
        initial_capability: Option<mez_agent::AgentCapability>,
        initial_model_selection: Option<mez_agent::AutoSizingSelection>,
    ) -> Result<RuntimeAgentPromptTurnStart> {
        self.check_agent_prompt_submission(pane_id, prompt, false)?;
        let history = self.runtime_agent_history_epoch_context(pane_id)?;
        self.start_agent_prompt_turn_with_history(
            pane_id,
            prompt,
            cooperation_mode,
            initial_capability,
            initial_model_selection,
            (history, Vec::new(), None),
        )
    }

    /// Starts the original child prompt without borrowing execution authority
    /// for its submit hooks from a staged spawn claim.
    pub(in crate::runtime) fn start_spawned_agent_prompt_turn(
        &mut self,
        pane_id: &str,
        prompt: &str,
        cooperation_mode: String,
        initial_model_selection: Option<mez_agent::AutoSizingSelection>,
        history: Option<crate::runtime::control::RuntimeAgentTranscriptContext>,
        staged_spawn: bool,
    ) -> Result<RuntimeAgentPromptTurnStart> {
        self.check_agent_prompt_submission(pane_id, prompt, staged_spawn)?;
        let history = match history {
            Some(history) => history,
            None => self.runtime_agent_history_epoch_context(pane_id)?,
        };
        self.start_agent_prompt_turn_with_history(
            pane_id,
            prompt,
            Some(cooperation_mode),
            None,
            initial_model_selection,
            (history, Vec::new(), None),
        )
    }

    /// Checks prompt submission policy independently of historical storage reads.
    fn check_agent_prompt_submission(
        &mut self,
        pane_id: &str,
        prompt: &str,
        staged_unclaimed: bool,
    ) -> Result<()> {
        if self.native_directory_command_is_pending(pane_id) {
            return Err(MezError::conflict(
                "native navigation is active; a new prompt cannot use its outgoing directory",
            ));
        }
        self.ensure_completion_admission_open()?;
        self.refresh_project_config_layers_for_pane(pane_id)?;
        if let Some(project_trust_request) = self
            .pending_project_trust_requests_for_agent_work()
            .into_iter()
            .next()
        {
            self.append_agent_status_text_to_terminal_buffer(
                pane_id,
                &agent_project_trust_log_line(&project_trust_request),
            )?;
            return Err(MezError::conflict(format!(
                "project trust decision pending for {}",
                project_trust_request.project_root.display()
            )));
        }
        if let Some(block) = self.admit_autonomous_pre_action_hooks(
            HookEvent::UserPromptSubmit,
            &runtime_user_prompt_hook_payload(pane_id, prompt),
            staged_unclaimed,
        )? {
            return Err(MezError::forbidden(format!(
                "user prompt blocked by hook `{}`: {}",
                block.hook_id, block.message
            )));
        }
        Ok(())
    }

    /// Rejects unavailable preparation capacity before recording a submission.
    pub(super) fn reserve_agent_prompt_overlay_preparation(
        &self,
        pane_id: &str,
    ) -> Result<std::sync::Arc<tokio::sync::OwnedSemaphorePermit>> {
        self.check_deferred_prompt_preconditions(pane_id)?;
        self.reserve_agent_source_preparation()
    }

    /// Queues one authenticated prompt with its pre-reserved worker slot.
    /// No hook or history admission takes place until the result is checked.
    pub(super) fn begin_agent_prompt_overlay_preparation(
        &mut self,
        primary_client_id: mez_core::ids::ClientId,
        pane_id: &str,
        prompt: &str,
        permit: std::sync::Arc<tokio::sync::OwnedSemaphorePermit>,
    ) -> Result<()> {
        self.begin_agent_prompt_overlay_with_receipts(
            primary_client_id,
            pane_id,
            prompt,
            permit,
            &[],
        )
    }

    fn begin_agent_prompt_overlay_with_receipts(
        &mut self,
        primary_client_id: mez_core::ids::ClientId,
        pane_id: &str,
        prompt: &str,
        permit: std::sync::Arc<tokio::sync::OwnedSemaphorePermit>,
        receipts: &[crate::runtime::agent::RuntimeSteeringReceipt],
    ) -> Result<()> {
        self.check_deferred_history_owner_capacity(receipts)?;
        let session = self
            .agent_shell_store()
            .get(pane_id)
            .ok_or_else(|| MezError::invalid_state("agent prompt session is unavailable"))?;
        let conversation_id = session.session_id.clone();
        let frozen_history = self
            .frozen_replay_binding(pane_id, &conversation_id)
            .cloned();
        let history_epoch = if session.ephemeral && frozen_history.is_some() {
            None
        } else if let Some(store) = self.persistence.transcript_store() {
            let source = session
                .ephemeral_transcript_source_conversation_id
                .as_deref()
                .unwrap_or(&conversation_id)
                .to_owned();
            let path = store.transcript_path(&source)?;
            Some(
                self.persistence
                    .capture_transcript_admission_stamp(&path, &source)
                    .prompt_worker_epoch(),
            )
        } else {
            self.persistence.prompt_without_store_epoch()
        };
        let claim_generation = self
            .agent
            .begin_agent_prompt_overlay_claim(pane_id, &conversation_id)?;
        self.retain_deferred_history_receipts(
            pane_id,
            &conversation_id,
            claim_generation,
            receipts,
        );
        let dispatch = crate::runtime::RuntimeAgentPromptOverlayDispatch {
            primary_client_id,
            pane_id: pane_id.to_string(),
            conversation_id,
            compaction_epoch: self.agent_compaction_epoch(pane_id),
            claim_generation,
            prompt: prompt.to_string(),
            work: Some(self.capture_prompt_overlay_work(pane_id)),
            frozen_history,
            history_epoch,
            worker_receipt: None,
            permit,
        };
        let _ = self.append_agent_status_text_to_terminal_buffer(
            pane_id,
            "agent: preparing project configuration",
        );
        self.presentation.push_pending_agent_prompt_history(
            crate::runtime::RuntimeAgentHistoryPreparationDispatch::PromptOverlay(Box::new(
                dispatch,
            )),
        );
        Ok(())
    }

    pub(crate) fn claim_agent_prompt_overlay_preparation(
        &mut self,
        dispatch: &crate::runtime::RuntimeAgentPromptOverlayDispatch,
    ) -> bool {
        let receipts = self.deferred_prompt_receipts(
            &dispatch.pane_id,
            &dispatch.conversation_id,
            dispatch.claim_generation,
        );
        if !self
            .session
            .is_attached_primary(&dispatch.primary_client_id)
            || self.pane_is_closing(&dispatch.pane_id)
            || self.agent_compaction_epoch(&dispatch.pane_id) != dispatch.compaction_epoch
            || self.agent_is_compacting(&dispatch.pane_id)
            || (!receipts.is_empty() && self.agent_is_human_paused(&dispatch.pane_id))
            || !self.deferred_steering_roots_are_current(&dispatch.pane_id, receipts)
            || !self
                .agent_shell_store()
                .get(&dispatch.pane_id)
                .is_some_and(|session| {
                    session.session_id == dispatch.conversation_id
                        && session.visibility == mez_agent::AgentShellVisibility::Visible
                })
            || self.frozen_replay_binding(&dispatch.pane_id, &dispatch.conversation_id)
                != dispatch.frozen_history.as_ref()
            || !dispatch
                .work
                .as_ref()
                .is_some_and(|work| self.prompt_overlay_work_is_current(&dispatch.pane_id, work))
        {
            self.agent.cancel_matching_agent_command(
                &dispatch.pane_id,
                &dispatch.conversation_id,
                dispatch.claim_generation,
            );
            return false;
        }
        self.agent.claim_agent_command(
            &dispatch.pane_id,
            &dispatch.conversation_id,
            dispatch.claim_generation,
        )
    }

    /// Obtains the decision endpoint for the original claimed prompt stage.
    pub(crate) fn issue_prompt_worker_claim(
        &mut self,
        pane: &str,
        conversation: &str,
        generation: u64,
        client: &mez_core::ids::ClientId,
        history: Option<crate::runtime::service_state::RuntimePromptWorkerEpoch>,
    ) -> Option<crate::runtime::service_state::RuntimePromptWorkerClaim> {
        self.agent.issue_prompt_worker_claim(
            pane,
            conversation,
            generation,
            client,
            self.integration.prompt_policy_epoch.clone(),
            history,
        )
    }

    /// Only the original overlay owner may install policy or run submit hooks.
    /// Retire that claim before queuing history under a new generation, so a
    /// duplicate overlay callback can never act on the history claim.
    pub(crate) fn complete_agent_prompt_overlay_preparation(
        &mut self,
        dispatch: crate::runtime::RuntimeAgentPromptOverlayDispatch,
        outcome: Result<crate::runtime::RuntimePreparedPromptOverlay>,
    ) -> Result<bool> {
        use crate::runtime::RuntimeAgentCommandLifecyclePhase::{Completed, Failed};
        let pane = &dispatch.pane_id;
        let conversation = &dispatch.conversation_id;
        let generation = dispatch.claim_generation;
        if !self
            .agent
            .agent_command_is_claimed(pane, conversation, generation)
        {
            return Ok(false);
        }
        let receipts = self.deferred_prompt_receipts(pane, conversation, generation);
        if !self
            .session
            .is_attached_primary(&dispatch.primary_client_id)
            || self.pane_is_closing(pane)
            || self.agent_compaction_epoch(pane) != dispatch.compaction_epoch
            || self.agent_is_compacting(pane)
            || self.agent_shell_pane_has_active_turn(pane)
            || (!receipts.is_empty() && self.agent_is_human_paused(pane))
            || !self.deferred_steering_roots_are_current(pane, receipts)
            || !self.agent_shell_store().get(pane).is_some_and(|session| {
                session.session_id == *conversation
                    && session.visibility == mez_agent::AgentShellVisibility::Visible
            })
        {
            self.agent
                .cancel_matching_agent_command(pane, conversation, generation);
            return Ok(false);
        }
        let receipts = receipts.to_vec();
        // Revocation settles the original input; it is not a pre-hook hold
        // that can authorize another submission of the same occurrence.
        let decision_current = self
            .agent
            .consume_prompt_worker_decision(pane, dispatch.worker_receipt.as_ref());
        use crate::runtime::service::PromptOverlayAdoption::{Ready, Refused};
        let result = self.check_deferred_prompt_preconditions(pane).map_or_else(
            |error| Ok(Refused(error)),
            |()| {
                let prepared = outcome?;
                if !decision_current {
                    return Err(MezError::conflict(
                        "prompt overlay worker decision was not committed",
                    ));
                }
                let admitted = dispatch
                    .worker_receipt
                    .as_ref()
                    .is_none_or(|receipt| receipt.admitted());
                self.adopt_prompt_overlay_for_submission(pane, prepared, admitted)
            },
        );
        if !receipts.is_empty() {
            if !decision_current {
                self.agent
                    .settle_agent_command(pane, conversation, generation, Failed);
                if let Err(error) = &result {
                    self.report_retained_steering_refusal(pane, error);
                }
                return result.map(|_| false);
            }
            let result = match result {
                Ok(adoption) => adoption,
                Err(error) => {
                    self.agent
                        .settle_agent_command(pane, conversation, generation, Failed);
                    let reason: String = error.message().chars().take(256).collect();
                    let _ = self.append_agent_error_text_to_terminal_buffer(
                        pane,
                        &format!(
                            "agent: steering not submitted; policy preparation failed: {reason}"
                        ),
                    );
                    return Err(error);
                }
            };
            return self.complete_retained_prompt_overlay(dispatch, receipts, result);
        }
        let result = result.and_then(|adoption| match adoption {
            Ready(_, Some(root)) => Err(Self::deferred_prompt_trust_error(&root)),
            Ready(sources, None) => {
                self.check_deferred_prompt_hooks(pane, &dispatch.prompt)?;
                Ok(sources)
            }
            Refused(error) => Err(error),
        });
        self.agent.settle_agent_command(
            pane,
            conversation,
            generation,
            if result.is_ok() { Completed } else { Failed },
        );
        let result = result.and_then(|sources| {
            self.queue_agent_prompt_history(
                dispatch.primary_client_id,
                pane,
                &dispatch.prompt,
                dispatch.permit,
                sources,
            )
        });
        if let Err(error) = &result {
            let _ = self.append_agent_error_text_to_terminal_buffer(
                pane,
                &format!(
                    "agent: failed to prepare project configuration: {}",
                    error.message()
                ),
            );
        }
        result
    }

    fn complete_retained_prompt_overlay(
        &mut self,
        dispatch: crate::runtime::RuntimeAgentPromptOverlayDispatch,
        receipts: Vec<crate::runtime::agent::RuntimeSteeringReceipt>,
        result: crate::runtime::service::PromptOverlayAdoption,
    ) -> Result<bool> {
        use crate::runtime::service::PromptOverlayAdoption::{Ready, Refused};
        let pane = &dispatch.pane_id;
        // Release the old command owner before transferring these occurrences
        // to a new history claim or restoring them as a pre-hook hold.
        self.agent.settle_agent_command(
            pane,
            &dispatch.conversation_id,
            dispatch.claim_generation,
            crate::runtime::RuntimeAgentCommandLifecyclePhase::Completed,
        );
        let admission = match result {
            Ready(sources, None) => self.reserve_prompt_and_enter_hooks(
                dispatch.primary_client_id.clone(),
                pane,
                &dispatch.prompt,
                receipts.clone(),
                Some(dispatch.permit),
                Some(sources),
            ),
            Ready(_, Some(root)) => {
                let error = Self::deferred_prompt_trust_error(&root);
                Ok(DeferredPromptAdmission::HeldForTrust(root, error))
            }
            Refused(error) => Ok(DeferredPromptAdmission::HeldBeforeHooks(error)),
        };
        let steering = receipts
            .into_iter()
            .map(|receipt| crate::runtime::agent::RuntimeDeferredSteering {
                client: dispatch.primary_client_id.clone(),
                conversation: dispatch.conversation_id.clone(),
                epoch: dispatch.compaction_epoch,
                receipt,
            })
            .collect();
        // An owned hold or refusal can still publish trust notices, queue
        // policy maintenance, and update the pane. Report that settlement to
        // the actor even when there is no hook or history dispatch to transfer.
        self.settle_retained_steering_admission(pane, steering, admission)?;
        Ok(true)
    }

    /// Accepts one interactive prompt before its immutable history enters a worker.
    ///
    /// Trust and submit hooks stay on the actor. The worker receives only the
    /// captured history epoch; receipt acknowledgement and provider scheduling
    /// remain in [`Self::complete_agent_prompt_history_preparation`].
    pub(crate) fn begin_agent_prompt_history_preparation(
        &mut self,
        primary_client_id: mez_core::ids::ClientId,
        pane_id: &str,
        prompt: &str,
    ) -> Result<()> {
        self.begin_agent_prompt_history_with_receipts(
            primary_client_id,
            pane_id,
            prompt,
            Vec::new(),
        )
        .and_then(|admission| match admission {
            DeferredPromptAdmission::Queued
            | DeferredPromptAdmission::HookPending
            | DeferredPromptAdmission::Stale => Ok(()),
            DeferredPromptAdmission::HeldForTrust(_, error)
            | DeferredPromptAdmission::HeldBeforeHooks(error)
            | DeferredPromptAdmission::Blocked(error)
            | DeferredPromptAdmission::HookPipelineFailed(error) => Err(error),
        })
    }

    /// Carries accepted compaction occurrences through the exact history claim.
    fn begin_agent_prompt_history_with_receipts(
        &mut self,
        primary_client_id: mez_core::ids::ClientId,
        pane_id: &str,
        prompt: &str,
        steering_receipts: Vec<crate::runtime::agent::RuntimeSteeringReceipt>,
    ) -> Result<DeferredPromptAdmission> {
        self.check_deferred_prompt_preconditions(pane_id)?;
        if let crate::runtime::service::ProjectOverlayRefresh::Refused(error) =
            self.refresh_project_config_layers_for_admission(pane_id)?
        {
            return Ok(DeferredPromptAdmission::HeldBeforeHooks(error));
        }
        if let Some(request) = self
            .pending_project_trust_requests_for_agent_work()
            .into_iter()
            .next()
        {
            let error = Self::deferred_prompt_trust_error(&request.project_root);
            return Ok(DeferredPromptAdmission::HeldForTrust(
                request.project_root,
                error,
            ));
        }
        let permit = if self.agent_source_preparation_uses_adapter() {
            match self.reserve_agent_source_preparation() {
                Ok(permit) => Some(permit),
                Err(error) => return Ok(DeferredPromptAdmission::HeldBeforeHooks(error)),
            }
        } else {
            None
        };
        self.reserve_prompt_and_enter_hooks(
            primary_client_id,
            pane_id,
            prompt,
            steering_receipts,
            permit,
            None,
        )
    }

    fn reserve_prompt_and_enter_hooks(
        &mut self,
        primary_client_id: mez_core::ids::ClientId,
        pane_id: &str,
        prompt: &str,
        steering_receipts: Vec<crate::runtime::agent::RuntimeSteeringReceipt>,
        permit: Option<std::sync::Arc<tokio::sync::OwnedSemaphorePermit>>,
        sources: Option<Vec<PathBuf>>,
    ) -> Result<DeferredPromptAdmission> {
        let retained = !steering_receipts.is_empty();
        if !retained && let Some(error) = self.deferred_prompt_block(pane_id, prompt, false)? {
            return Ok(DeferredPromptAdmission::Blocked(error));
        }
        let mut dispatch = match self.reserve_agent_prompt_history(
            primary_client_id,
            pane_id,
            prompt,
            steering_receipts,
            permit,
        ) {
            Ok(Some(dispatch)) => dispatch,
            Ok(None) => return Ok(DeferredPromptAdmission::Stale),
            Err(error) if retained => return Ok(DeferredPromptAdmission::HeldBeforeHooks(error)),
            Err(error) => return Err(error),
        };
        dispatch.resolved_overlay_sources = sources;
        if retained {
            if self.persistence.hook_uses_adapter() {
                return self.start_retained_prompt_hook_pipeline(dispatch);
            }
            let refusal = match self.deferred_prompt_block(pane_id, prompt, true) {
                Ok(None) => None,
                Ok(Some(error)) => Some(DeferredPromptAdmission::Blocked(error)),
                Err(error) => Some(DeferredPromptAdmission::HookPipelineFailed(error)),
            };
            if let Some(refusal) = refusal {
                self.agent.cancel_matching_agent_command(
                    pane_id,
                    &dispatch.conversation_id,
                    dispatch.claim_generation,
                );
                return Ok(refusal);
            }
        }
        self.publish_agent_prompt_history(dispatch);
        Ok(DeferredPromptAdmission::Queued)
    }

    fn check_deferred_prompt_preconditions(&self, pane_id: &str) -> Result<()> {
        if self
            .agent_shell_store()
            .get(pane_id)
            .is_some_and(|session| {
                self.persistence
                    .initial_transcript_pending(&session.session_id)
            })
        {
            return Err(MezError::conflict(
                "initial fork publication must settle before another prompt",
            ));
        }
        self.ensure_completion_admission_open()
    }

    fn check_deferred_prompt_hooks(&mut self, pane_id: &str, prompt: &str) -> Result<()> {
        self.deferred_prompt_block(pane_id, prompt, false)?
            .map_or(Ok(()), Err)
    }

    pub(in crate::runtime) fn deferred_prompt_trust_error(root: &std::path::Path) -> MezError {
        MezError::conflict(format!(
            "project trust decision pending for {}",
            root.display()
        ))
    }

    /// Planning, auditing, and runtime failures still use the outer error channel.
    fn deferred_prompt_block(
        &mut self,
        pane_id: &str,
        prompt: &str,
        retained: bool,
    ) -> Result<Option<MezError>> {
        let payload = runtime_user_prompt_hook_payload(pane_id, prompt);
        let block = if retained {
            self.admit_retained_prompt_hooks(&payload)?
        } else {
            self.run_configured_pre_action_hooks(HookEvent::UserPromptSubmit, &payload)?
        };
        Ok(block.map(|block| {
            MezError::forbidden(format!(
                "user prompt blocked by hook `{}`: {}",
                block.hook_id, block.message
            ))
        }))
    }

    fn queue_agent_prompt_history(
        &mut self,
        primary_client_id: mez_core::ids::ClientId,
        pane_id: &str,
        prompt: &str,
        permit: std::sync::Arc<tokio::sync::OwnedSemaphorePermit>,
        resolved_sources: Vec<std::path::PathBuf>,
    ) -> Result<bool> {
        let Some(mut dispatch) = self.reserve_agent_prompt_history(
            primary_client_id,
            pane_id,
            prompt,
            Vec::new(),
            Some(permit),
        )?
        else {
            return Ok(false);
        };
        dispatch.resolved_overlay_sources = Some(resolved_sources);
        self.publish_agent_prompt_history(dispatch);
        Ok(true)
    }

    /// Reserves the pane and checks receipt capacity without publishing work.
    /// Retained prompts do this before any submit hook may take effect.
    fn reserve_agent_prompt_history(
        &mut self,
        primary_client_id: mez_core::ids::ClientId,
        pane_id: &str,
        prompt: &str,
        steering_receipts: Vec<crate::runtime::agent::RuntimeSteeringReceipt>,
        permit: Option<std::sync::Arc<tokio::sync::OwnedSemaphorePermit>>,
    ) -> Result<Option<crate::runtime::RuntimeAgentPromptHistoryDispatch>> {
        let session = self
            .agent_shell_store()
            .get(pane_id)
            .ok_or_else(|| MezError::invalid_state("agent prompt session is unavailable"))?;
        let conversation_id = session.session_id.clone();
        let transcript_entries = if session.ephemeral {
            session.ephemeral_transcript_source_entries
        } else {
            session.transcript_entries
        };
        if !self.deferred_steering_roots_are_current(pane_id, &steering_receipts) {
            // Terminal rejection, distinct from retryable trust/hook/capacity
            // errors: the caller must settle rather than restore these IDs.
            return Ok(None);
        }
        self.check_deferred_history_owner_capacity(&steering_receipts)?;
        let claim_generation = self.begin_agent_command_claim(pane_id, &conversation_id)?;
        self.retain_deferred_history_receipts(
            pane_id,
            &conversation_id,
            claim_generation,
            &steering_receipts,
        );
        #[cfg(test)]
        let (prompt_history_preparation_started, prompt_history_preparation_release) =
            self.integration.prompt_history_preparation_probe();
        Ok(Some(crate::runtime::RuntimeAgentPromptHistoryDispatch {
            primary_client_id,
            pane_id: pane_id.to_string(),
            conversation_id,
            config_generation: self.session.config_generation,
            working_directory: self.agent_effective_working_directory(pane_id),
            resolved_overlay_sources: None,
            compaction_epoch: self.agent_compaction_epoch(pane_id),
            transcript_entries,
            claim_generation,
            prompt: prompt.to_string(),
            steering_receipts,
            // The drain captures current history only after bookkeeping
            // releases this exact conversation.
            history_work: Default::default(),
            history_admission: None,
            history_epoch: None,
            policy_observation: None,
            context_inputs: None,
            worker_receipt: None,
            permit,
            #[cfg(test)]
            prompt_history_preparation_started,
            #[cfg(test)]
            prompt_history_preparation_release,
        }))
    }

    pub(super) fn publish_agent_prompt_history(
        &mut self,
        dispatch: crate::runtime::RuntimeAgentPromptHistoryDispatch,
    ) {
        // Once queued, this exact command owns the receipts. Optional display
        // failure must not return them to the compaction queue for duplication.
        let _ = self.append_agent_status_text_to_terminal_buffer(
            &dispatch.pane_id,
            "agent: preparing conversation history",
        );
        self.presentation.push_pending_agent_prompt_history(
            crate::runtime::RuntimeAgentHistoryPreparationDispatch::Prompt(Box::new(dispatch)),
        );
    }

    /// Resumes authenticated prompts retained while manual compaction owned a pane.
    ///
    /// Prompts are submitted as one ordered turn against the settled transcript
    /// epoch; stale compaction generations never call this path while a newer
    /// compaction still owns the pane.
    pub(crate) fn resume_agent_compaction_steering(&mut self, pane_id: &str) -> Result<bool> {
        self.resume_agent_compaction_steering_with_permit(pane_id, None)
    }

    /// A joined trust observation transfers its reserved slot to this overlay.
    pub(in crate::runtime) fn resume_agent_compaction_steering_with_permit(
        &mut self,
        pane_id: &str,
        permit: Option<std::sync::Arc<tokio::sync::OwnedSemaphorePermit>>,
    ) -> Result<bool> {
        // Pause also fences submit hooks: they can run before a provider turn
        // exists, so provider scheduling alone cannot enforce this boundary.
        if self.agent_is_compacting(pane_id)
            || self.agent_is_human_paused(pane_id)
            || self.retained_steering_trust_audit_pending(pane_id)
        {
            return Ok(false);
        }
        let steering = self.take_agent_compaction_steering(pane_id);
        let Some(session) = self.agent_shell_store().get(pane_id) else {
            self.agent
                .settle_compaction_steering_entries(pane_id, steering);
            return Ok(false);
        };
        let conversation_id = session.session_id.clone();
        let compaction_epoch = self.agent_compaction_epoch(pane_id);
        let (steering, stale): (Vec<_>, Vec<_>) = steering.into_iter().partition(|entry| {
            entry.conversation == conversation_id
                && entry.epoch == compaction_epoch
                && self.deferred_steering_roots_are_current(
                    pane_id,
                    std::slice::from_ref(&entry.receipt),
                )
        });
        self.agent
            .settle_compaction_steering_entries(pane_id, stale);
        let Some(first) = steering.first() else {
            return Ok(false);
        };
        let primary_client_id = first.client.clone();
        if !self.session.is_attached_primary(&primary_client_id)
            || steering
                .iter()
                .any(|entry| entry.client != primary_client_id)
        {
            // The aggregated prompt has one admission owner. Do not attach
            // another client's input to that owner, or let a replacement
            // primary adopt input from a detached client.
            self.agent
                .settle_compaction_steering_entries(pane_id, steering);
            self.report_retained_steering_refusal(
                pane_id,
                &MezError::conflict(
                    "retained steering no longer has one attached submission owner",
                ),
            );
            return Ok(false);
        }
        let prompt = steering
            .iter()
            .map(|entry| entry.receipt.input.as_str())
            .collect::<Vec<_>>()
            .join("\n\n");
        let receipts = steering
            .iter()
            .map(|entry| entry.receipt.clone())
            .collect::<Vec<_>>();
        let admission = if self.agent_source_preparation_uses_adapter() {
            let reservation = match permit {
                Some(permit) => self
                    .check_deferred_prompt_preconditions(pane_id)
                    .map(|()| permit),
                None => self.reserve_agent_prompt_overlay_preparation(pane_id),
            };
            let result = reservation.and_then(|permit| {
                self.begin_agent_prompt_overlay_with_receipts(
                    primary_client_id,
                    pane_id,
                    &prompt,
                    permit,
                    &receipts,
                )
            });
            Ok(match result {
                Ok(()) => DeferredPromptAdmission::Queued,
                Err(error) => DeferredPromptAdmission::HeldBeforeHooks(error),
            })
        } else {
            self.begin_agent_prompt_history_with_receipts(
                primary_client_id,
                pane_id,
                &prompt,
                receipts,
            )
        };
        self.settle_retained_steering_admission(pane_id, steering, admission)
    }

    fn settle_retained_steering_admission(
        &mut self,
        pane_id: &str,
        steering: Vec<crate::runtime::agent::RuntimeDeferredSteering>,
        admission: Result<DeferredPromptAdmission>,
    ) -> Result<bool> {
        match admission {
            Ok(DeferredPromptAdmission::Queued | DeferredPromptAdmission::HookPending) => Ok(true),
            Ok(DeferredPromptAdmission::Stale) => {
                self.agent
                    .settle_compaction_steering_entries(pane_id, steering);
                Ok(false)
            }
            Ok(DeferredPromptAdmission::HeldForTrust(root, error)) => {
                self.remember_retained_steering_trust_hold(pane_id, root, &steering);
                self.restore_agent_compaction_steering(pane_id, steering);
                self.report_retained_steering_refusal(pane_id, &error);
                Ok(false)
            }
            Ok(DeferredPromptAdmission::HeldBeforeHooks(error)) => {
                // No hook entered. Keep the exact owner without scheduling a retry.
                self.restore_agent_compaction_steering(pane_id, steering);
                self.report_retained_steering_refusal(pane_id, &error);
                Ok(false)
            }
            Ok(DeferredPromptAdmission::Blocked(error)) => {
                // A refusal is terminal for this admission attempt. Retain
                // the original occurrences as evidence, not executable work:
                // earlier matching hooks may already have entered.
                self.report_retained_steering_refusal(pane_id, &error);
                Ok(false)
            }
            Ok(DeferredPromptAdmission::HookPipelineFailed(error)) => {
                // A failed pipeline may have entered a hook or audit append.
                // Keep its error and original input, but never offer it again.
                self.report_retained_steering_refusal(pane_id, &error);
                Err(error)
            }
            Err(error) => {
                self.restore_agent_compaction_steering(pane_id, steering);
                Err(error)
            }
        }
    }

    pub(super) fn report_retained_steering_refusal(&mut self, pane_id: &str, error: &MezError) {
        let reason: String = error.message().chars().take(256).collect();
        let _ = self.append_agent_error_text_to_terminal_buffer(
            pane_id,
            &format!("agent: steering retained, not submitted: {reason}"),
        );
    }

    /// An idle Pause invalidates an already reserved retained submission, not
    /// the pre-hook batch still owned by compaction. Cancel the exact command
    /// even if Resume runs before a worker reports its result. An issued read
    /// still owns its worker permit until it retires.
    pub(super) fn cancel_retained_prompt_for_pause(&mut self, pane_id: &str) {
        if self.cancel_retained_prompt_command(pane_id) {
            self.retire_cancelled_prompt_preparations(pane_id);
            self.report_retained_steering_refusal(
                pane_id,
                &MezError::conflict("submission paused"),
            );
        }
    }

    pub(super) fn retained_prompt_history_owner_is_current(
        &self,
        dispatch: &crate::runtime::RuntimeAgentPromptHistoryDispatch,
    ) -> bool {
        // Ordinary submissions, like retained steering, cannot transfer to a
        // replacement primary while their history preparation is outstanding.
        self.session
            .is_attached_primary(&dispatch.primary_client_id)
            && !self.pane_is_closing(&dispatch.pane_id)
            && (dispatch.steering_receipts.is_empty()
                || !self.agent_is_human_paused(&dispatch.pane_id))
    }

    /// Claims a queued prompt-history preparation while its actor snapshot remains current.
    pub(crate) fn claim_agent_prompt_history_preparation(
        &mut self,
        dispatch: &crate::runtime::RuntimeAgentPromptHistoryDispatch,
    ) -> bool {
        let current = self.agent_shell_store().get(&dispatch.pane_id);
        let transcript_entries = current.map(|session| {
            if session.ephemeral {
                session.ephemeral_transcript_source_entries
            } else {
                session.transcript_entries
            }
        });
        let current_conversation = current.map(|session| session.session_id.as_str());
        let current = current_conversation == Some(dispatch.conversation_id.as_str())
            && transcript_entries == Some(dispatch.transcript_entries)
            && self.session.config_generation == dispatch.config_generation
            && self.agent_effective_working_directory(&dispatch.pane_id)
                == dispatch.working_directory
            && self.agent_compaction_epoch(&dispatch.pane_id) == dispatch.compaction_epoch
            && !self.agent_is_compacting(&dispatch.pane_id)
            && self.retained_prompt_history_owner_is_current(dispatch)
            && self.deferred_steering_roots_are_current(
                &dispatch.pane_id,
                &dispatch.steering_receipts,
            );
        if !current {
            self.settle_deferred_history_receipts(dispatch);
            self.agent.cancel_matching_agent_command(
                &dispatch.pane_id,
                &dispatch.conversation_id,
                dispatch.claim_generation,
            );
            return false;
        }
        // Duplicate claims leave the first worker's exact ownership intact.
        self.agent.claim_agent_command(
            &dispatch.pane_id,
            &dispatch.conversation_id,
            dispatch.claim_generation,
        )
    }

    /// Commits one worker-prepared prompt history epoch when its admission fence remains current.
    pub(crate) fn complete_agent_prompt_history_preparation(
        &mut self,
        dispatch: &crate::runtime::RuntimeAgentPromptHistoryDispatch,
        history: Result<crate::runtime::control::RuntimeAgentTranscriptContext>,
    ) -> Result<bool> {
        let current = self.agent_shell_store().get(&dispatch.pane_id);
        let current_entries = current.map(|session| {
            if session.ephemeral {
                session.ephemeral_transcript_source_entries
            } else {
                session.transcript_entries
            }
        });
        let current_conversation = current.map(|session| session.session_id.as_str());
        if current_conversation != Some(dispatch.conversation_id.as_str())
            || current_entries != Some(dispatch.transcript_entries)
            || self.session.config_generation != dispatch.config_generation
            || self.agent_effective_working_directory(&dispatch.pane_id)
                != dispatch.working_directory
            || self.agent_compaction_epoch(&dispatch.pane_id) != dispatch.compaction_epoch
            || self.agent_is_compacting(&dispatch.pane_id)
            || !self.retained_prompt_history_owner_is_current(dispatch)
            || !self
                .deferred_steering_roots_are_current(&dispatch.pane_id, &dispatch.steering_receipts)
            || !self.agent.agent_command_is_claimed(
                &dispatch.pane_id,
                &dispatch.conversation_id,
                dispatch.claim_generation,
            )
        {
            self.settle_deferred_history_receipts(dispatch);
            self.agent.cancel_matching_agent_command(
                &dispatch.pane_id,
                &dispatch.conversation_id,
                dispatch.claim_generation,
            );
            return Ok(false);
        }
        // A new unchecked candidate can arrive without changing the pane's
        // transcript count. Recheck live history custody before admission.
        let history = match (|| {
            // A failed physical worker cannot report policy. Preserve its
            // original diagnostic rather than manufacturing an observation.
            let history = if dispatch.policy_observation.is_none() {
                Ok(history?)
            } else {
                history
            };
            if !self
                .agent
                .consume_prompt_worker_decision(&dispatch.pane_id, dispatch.worker_receipt.as_ref())
            {
                return Err(MezError::conflict(
                    "prompt history worker decision was not committed",
                ));
            }
            self.check_agent_history_admission(&dispatch.pane_id)?;
            if let Some(stamp) = &dispatch.history_admission
                && (!self.persistence.transcript_admission_matches(stamp)
                    || !self.persistence.transcript_store().is_some_and(|store| {
                        store
                            .transcript_path(&stamp.conversation_id)
                            .is_ok_and(|path| path == stamp.path)
                    }))
            {
                return Err(MezError::conflict(
                    "transcript source changed during prompt history preparation",
                ));
            }
            let observation = dispatch.policy_observation.as_deref().cloned();
            // Direct service fixtures have no worker; execute the same check
            // only after revalidating the original in-process ownership.
            #[cfg(test)]
            let observation = observation
                .or_else(|| Some(self.capture_prompt_history_policy_work(dispatch).observe()));
            self.apply_prompt_history_policy_observation(
                observation.ok_or_else(|| {
                    MezError::invalid_state("prompt history policy observation is missing")
                })?,
                dispatch.config_generation,
            )?;
            let history = history?;
            if dispatch
                .worker_receipt
                .as_ref()
                .is_some_and(|receipt| !receipt.admitted())
            {
                return Err(MezError::conflict("prompt history admission was refused"));
            }
            let context_inputs = match dispatch.context_inputs.clone() {
                Some(inputs) => Some(inputs),
                // Direct service fixtures do not simulate the physical worker.
                None if cfg!(test) && dispatch.worker_receipt.is_none() => None,
                None => {
                    return Err(MezError::invalid_state(
                        "prepared prompt context inputs are missing",
                    ));
                }
            };
            Ok((history, context_inputs))
        })() {
            Ok(history) => history,
            Err(error) => {
                self.settle_deferred_history_receipts(dispatch);
                self.agent.settle_agent_command(
                    &dispatch.pane_id,
                    &dispatch.conversation_id,
                    dispatch.claim_generation,
                    crate::runtime::RuntimeAgentCommandLifecyclePhase::Failed,
                );
                let _ = self.append_agent_error_text_to_terminal_buffer(
                    &dispatch.pane_id,
                    &format!(
                        "agent: failed to prepare conversation history: {}",
                        error.message()
                    ),
                );
                return Err(error);
            }
        };
        let result = self.start_agent_prompt_turn_with_history(
            &dispatch.pane_id,
            &dispatch.prompt,
            None,
            None,
            None,
            (history.0, dispatch.steering_receipts.clone(), history.1),
        );
        if result.is_err() {
            self.settle_failed_deferred_steering_transfer(dispatch)?;
        }
        self.agent.settle_agent_command(
            &dispatch.pane_id,
            &dispatch.conversation_id,
            dispatch.claim_generation,
            if result.is_ok() {
                crate::runtime::RuntimeAgentCommandLifecyclePhase::Completed
            } else {
                crate::runtime::RuntimeAgentCommandLifecyclePhase::Failed
            },
        );
        if let Err(error) = &result {
            self.settle_deferred_history_receipts(dispatch);
            let _ = self.append_agent_error_text_to_terminal_buffer(
                &dispatch.pane_id,
                &format!(
                    "agent: failed to prepare conversation history: {}",
                    error.message()
                ),
            );
        }
        result.map(|_| true)
    }

    /// Commits one prompt turn after its immutable transcript epoch is ready.
    ///
    /// Configuration, trust, and hooks remain at the admission boundary above.
    /// The history epoch may later be prepared outside the actor, while receipts,
    /// scheduling, and provider dispatch remain serialized in this commit path.
    fn start_agent_prompt_turn_with_history(
        &mut self,
        pane_id: &str,
        prompt: &str,
        cooperation_mode: Option<String>,
        initial_capability: Option<mez_agent::AgentCapability>,
        initial_model_selection: Option<mez_agent::AutoSizingSelection>,
        history: (
            crate::runtime::control::RuntimeAgentTranscriptContext,
            Vec<crate::runtime::agent::RuntimeSteeringReceipt>,
            Option<crate::runtime::agent::RuntimePreparedPromptContextInputs>,
        ),
    ) -> Result<RuntimeAgentPromptTurnStart> {
        self.ensure_provider_failure_pane_open(pane_id)?;
        if self.message_restore_pending() {
            return Err(MezError::conflict(
                "new agent turn paused for layout restore",
            ));
        }
        let (history, receipts, context_inputs) = history;
        self.ensure_primary_agent_name_with_observation(
            pane_id,
            context_inputs
                .as_ref()
                .map(|inputs| inputs.primary_name.clone()),
        )?;
        let crate::runtime::control::RuntimeAgentPromptContext {
            history_source,
            context,
            prompt_sequence,
            delivered_message_sequence,
            delivered_messages,
            imported_history_sequence_high_water,
            current_environment_snapshot,
            new_environment_snapshot,
        } = self.agent_context_for_pane_prompt_with_observation(
            pane_id,
            prompt,
            true,
            history,
            context_inputs.as_ref(),
        )?;
        let agent_id = format!("agent-{pane_id}");
        if self.subagent_lineage(&agent_id).is_none() {
            self.presentation.acknowledge_completion_attention(pane_id);
        }
        let recipient = AgentId::opaque(agent_id.clone())
            .ok_or_else(|| MezError::invalid_state("runtime agent id is invalid for MMP"))?;
        if !self.can_admit_received_peer_message_presentation_batch(&recipient, &delivered_messages)
        {
            return Err(MezError::conflict(
                "peer message receiver presentation outbox is at capacity",
            ));
        }
        let observed_actions = context_inputs
            .as_ref()
            .map(|inputs| (inputs.primary_name.clone(), inputs.skills_available));
        let (fresh_context, prepared_objective) = match context_inputs {
            Some(inputs) => (
                Self::apply_prepared_context_documents(context, inputs.documents)?,
                Some(inputs.objective),
            ),
            None => (
                self.apply_persisted_context_documents(pane_id, context)?,
                None,
            ),
        };
        self.reset_agent_peer_message_turns(&agent_id);
        let conversation_id = self
            .agent_shell_store()
            .get(pane_id)
            .map(|session| session.session_id.clone())
            .ok_or_else(|| MezError::invalid_state("agent turn conversation is unavailable"))?;
        let Some(objective) = prepared_objective.or_else(|| {
            self.runtime_agent_effective_objective(
                &conversation_id,
                Self::runtime_agent_objective_from_prompt(prompt).as_deref(),
            )
        }) else {
            return Err(MezError::invalid_state(
                "conversation objective metadata is unavailable",
            ));
        };
        self.publish_prepared_runtime_agent_objective(&agent_id, objective.as_deref());
        let (
            context,
            continued_interrupted_turn,
            active_imported_history_sequence_high_water,
            prompt_sequence,
        ) = self.prepare_interrupted_agent_continuation_context(
            &agent_id,
            &conversation_id,
            fresh_context,
            imported_history_sequence_high_water,
            prompt_sequence,
        )?;
        context.validate_placement_order()?;
        let history_source = if continued_interrupted_turn {
            crate::runtime::control::RuntimeAgentHistorySource::with_continued_sources(
                self.interrupted_agent_history_source(&agent_id, &conversation_id),
                history_source.as_ref(),
                &context,
            )?
            .map(|source| {
                source.with_continued_occurrences(
                    self.interrupted_agent_occurrences(&agent_id, &conversation_id),
                )
            })
        } else {
            history_source
        };
        let turn_id = self.next_agent_turn_id();
        let context_blocks = context.blocks().len();
        let created_at_unix_seconds = current_unix_seconds();
        let prompt_preview = prompt.chars().take(160).collect::<String>();
        let (mut model_profile_name, mut model_profile) =
            self.active_model_profile_for_pane(pane_id, &agent_id, None)?;
        let mut turn = AgentTurnRecord {
            turn_id: turn_id.clone(),
            conversation_id: conversation_id.clone(),
            agent_id: agent_id.clone(),
            pane_id: pane_id.to_string(),
            trigger: mez_agent::AgentTurnTrigger::UserPrompt,
            started_at_unix_seconds: created_at_unix_seconds,
            deadline_at_unix_millis: crate::runtime::current_unix_millis()
                .saturating_add(self.agent_turn_timeout_ms()),
            policy_profile: "runtime".to_string(),
            model_profile: model_profile_name.clone(),
            parent_turn_id: None,
            cooperation_mode: cooperation_mode.clone(),
            state: AgentTurnState::Queued,
            initial_capability,
        };
        if let Some((redirected_profile_name, redirected_profile)) =
            self.prepare_interrupted_subagent_redirected_turn(&mut turn)?
        {
            model_profile_name = redirected_profile_name;
            model_profile = redirected_profile;
        }
        let initial_model_selection = initial_model_selection
            .map(|selection| (selection.selected_profile_name, selection.selected_profile));
        if let Some((selected_profile_name, selected_profile)) = initial_model_selection.as_ref() {
            model_profile_name = selected_profile_name.clone();
            model_profile = selected_profile.clone();
            turn.model_profile = selected_profile_name.clone();
        }
        if !self.can_admit_peer_receipts_for_turn(&recipient, &turn, &delivered_messages) {
            return Err(MezError::conflict(
                "peer message receiver receipt byte capacity",
            ));
        }
        self.capture_agent_session_allowed_actions_with_observation(
            &turn.pane_id,
            observed_actions,
        )?;
        #[cfg(test)]
        if self.take_peer_message_turn_commit_failure_for_tests() {
            return Err(MezError::invalid_state(
                "injected peer-message user-turn pre-commit failure",
            ));
        }
        self.check_deferred_steering_receipts(&turn, prompt_sequence.get(), &receipts)?;
        for (sequence, _) in &delivered_messages {
            self.prepare_native_input_context(
                &recipient,
                *sequence,
                &turn,
                &context,
                active_imported_history_sequence_high_water,
            )?;
        }
        self.agent_turn_ledger_mut().queue_turn(turn.clone())?;
        self.bind_deferred_steering_receipts(&turn, prompt_sequence.get(), receipts);
        self.snapshot_agent_native_shell_timeout_for_turn(&turn_id);
        let _ = self.append_agent_trace_turn_event(
            pane_id,
            &turn_id,
            "created state=queued reason=user_prompt_submitted",
        );
        let _ = self.append_agent_trace_turn_event(
            pane_id,
            &turn_id,
            &format!(
                "context prepared blocks={} model_profile={}",
                context_blocks, model_profile_name
            ),
        );
        self.agent_turn_contexts_mut()
            .insert(turn_id.clone(), context);
        self.set_agent_turn_imported_history_sequence_high_water(
            turn_id.clone(),
            active_imported_history_sequence_high_water,
        );
        self.set_agent_turn_history_source(turn_id.clone(), history_source);
        if let Some(content) = current_environment_snapshot {
            self.set_agent_turn_current_environment_snapshot(turn_id.clone(), content);
        }
        if let Some(content) = new_environment_snapshot {
            self.set_agent_turn_environment_snapshot(turn_id.clone(), content);
        }
        self.set_agent_turn_model_profile(turn_id.clone(), model_profile);
        if let Some((selected_profile_name, _)) = initial_model_selection.as_ref() {
            self.set_agent_turn_configured_model_profile(
                turn_id.clone(),
                selected_profile_name.clone(),
            );
            self.mark_agent_turn_routing_applied(turn_id.clone());
        }
        for (sequence, envelope) in delivered_messages.iter().cloned() {
            self.register_received_peer_message_presentation(
                recipient.clone(),
                sequence,
                &turn,
                envelope,
            )?;
        }
        #[cfg(test)]
        if self.take_peer_message_receive_after_context_storage_failure_for_tests() {
            return Err(MezError::invalid_state(
                "injected peer-message user-turn failure after context storage",
            ));
        }
        if let Some(sequence) = delivered_message_sequence {
            self.advance_runtime_message_subscription(&recipient, sequence)?;
            #[cfg(test)]
            if self.take_peer_message_receive_after_cursor_advance_failure_for_tests() {
                return Err(MezError::invalid_state(
                    "injected peer-message user-turn failure after cursor advancement",
                ));
            }
            // The cursor and receipt are committed. A display or persistence
            // fault leaves that receipt pending for the delivery sweep but must
            // not strand this user-started provider turn.
            let _ = self.flush_received_peer_message_presentations();
        }
        if !self.agent_work_is_scheduled(&turn_id) {
            self.enqueue_agent_work(ScheduledWork {
                turn_id: turn_id.clone(),
                conversation_id: conversation_id.clone(),
                agent_id: agent_id.clone(),
                pane_id: Some(pane_id.to_string()),
                kind: ScheduledWorkKind::ShellCapable,
            })?;
        }
        // The enqueue above counted this prompt turn, so the generated-title
        // cadence sees the current prompt ordinal before admission runs here.
        self.mirror_runtime_agent_objective(&conversation_id, objective.as_deref());
        // Conversation start is the first point a generated title may be
        // admitted. This is a cheap no-op when the shared objective mirror above
        // already queued one.
        let _ = self.schedule_runtime_agent_session_title(&conversation_id, objective.as_deref());
        self.consume_interrupted_agent_continuation(&agent_id);
        if continued_interrupted_turn {
            let _ = self.append_agent_trace_turn_event(
                pane_id,
                &turn_id,
                "interrupted canonical context transferred to follow-up turn",
            );
        }
        if self.transfer_interrupted_subagent_redirection(&agent_id, &conversation_id, &turn_id) {
            let _ = self.append_agent_trace_turn_event(
                pane_id,
                &turn_id,
                "interrupted subagent redirection transferred to follow-up turn",
            );
        }
        let _ = self.append_agent_trace_turn_event(
            pane_id,
            &turn_id,
            "scheduler enqueue kind=shell_capable",
        );
        self.start_ready_agent_turns_suppressing_status_for(Some(&turn_id))?;
        let state = self
            .agent_turn_ledger()
            .turns()
            .iter()
            .find(|turn| turn.turn_id == turn_id)
            .map(|turn| turn.state)
            .ok_or_else(|| MezError::invalid_state("queued agent turn disappeared"))?;
        match state {
            AgentTurnState::Queued => {
                let _ = self.append_agent_status_text_to_terminal_buffer(
                    pane_id,
                    "agent: queued and waiting for a turn slot",
                );
            }
            AgentTurnState::Running => {
                let _ = self.append_agent_status_text_to_terminal_buffer(
                    pane_id,
                    "agent: working on the request",
                );
            }
            AgentTurnState::Blocked
            | AgentTurnState::Completed
            | AgentTurnState::Failed
            | AgentTurnState::Interrupted => {}
        }
        self.append_lifecycle_event(
            EventKind::AgentStatus,
            format!(
                r#"{{"pane_id":"{}","agent_prompt_turn":"{}","state":"{}","model_profile":"{}"}}"#,
                json_escape(pane_id),
                json_escape(&turn_id),
                runtime_agent_turn_state_name(state),
                json_escape(&model_profile_name)
            ),
        )?;
        self.note_composer_prompt(&conversation_id, prompt);
        Ok(RuntimeAgentPromptTurnStart {
            turn_id,
            agent_id,
            state,
            created_at_unix_seconds,
            started_at_unix_seconds: matches!(state, AgentTurnState::Running)
                .then_some(created_at_unix_seconds),
            finished_at_unix_seconds: None,
            prompt_preview,
            approval_ids: Vec::new(),
            result_summary: None,
            context_blocks,
        })
    }

    /// Runs the pending project trust requests for agent work operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    fn pending_project_trust_requests_for_agent_work(&self) -> Vec<AgentProjectTrustRequest> {
        let mut requests: BTreeMap<PathBuf, Vec<PathBuf>> = BTreeMap::new();
        for layer in self.integration.config_layers() {
            if layer.scope != ConfigScope::ProjectOverlay || layer.trusted {
                continue;
            }
            let root = layer
                .path
                .as_ref()
                .and_then(|path| path.parent().map(discover_project_root))
                .or_else(|| layer.path.as_ref().map(|path| discover_project_root(path)))
                .unwrap_or_else(|| PathBuf::from("."));
            let decision = self
                .project_trust_store()
                .as_ref()
                .and_then(|store| store.get(&root))
                .map(|record| record.state)
                .unwrap_or(TrustDecision::Pending);
            if decision == TrustDecision::Pending {
                if let Some(path) = layer.path.as_ref() {
                    requests.entry(root).or_default().push(path.clone());
                } else {
                    requests.entry(root).or_default();
                }
            }
        }
        requests
            .into_iter()
            .map(|(project_root, mut overlay_files)| {
                overlay_files.sort();
                overlay_files.dedup();
                AgentProjectTrustRequest {
                    project_root,
                    overlay_files,
                }
            })
            .collect()
    }

    /// Runs the next agent turn id operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    pub(super) fn next_agent_turn_id(&self) -> String {
        let mut index = self.agent_turn_ledger().turns().len().saturating_add(1);
        loop {
            let candidate = format!("turn-{index}");
            if !self
                .agent_turn_ledger()
                .turns()
                .iter()
                .any(|turn| turn.turn_id == candidate)
            {
                return candidate;
            }
            index = index.saturating_add(1);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        AgentContext, BTreeMap, ContextBlock, ContextSourceKind, ModelInteractionKind,
        ModelProfile, ModelResponse, RuntimeAgentLoopMode, RuntimeAgentLoopState,
        parse_agent_loop_args, runtime_agent_loop_work_prompt,
        runtime_model_catalog_unavailable_reason,
    };
    use mez_agent::{AgentAction, AllowedActionSet, MaapBatch};

    /// Verifies model compaction consumes the structured `say` action text
    /// returned by the provider. This keeps manual and automatic compaction
    /// tied to the model-authored summary rather than accidentally storing the
    /// provider's raw MAAP envelope as durable memory.
    #[test]
    fn runtime_model_compaction_summary_prefers_say_action_text() {
        let response = ModelResponse {
            provider: "openai".to_string(),
            model: "gpt-test".to_string(),
            raw_text: "raw envelope".to_string(),
            usage: Default::default(),
            latest_request_usage: None,
            quota_usage: Default::default(),
            action_batch: Some(MaapBatch {
                rationale: "test action batch rationale".to_string(),
                actions: vec![AgentAction {
                    id: "summary".to_string(),
                    payload: mez_agent::AgentActionPayload::Say {
                        status: mez_agent::SayStatus::Final,
                        text: "## Summary\n\nKeep this.".to_string(),
                        content_type: "text/markdown; charset=utf-8".to_string(),
                    },
                }],
            }),
            provider_transcript_events: Vec::new(),
        };

        let summary = mez_agent::epoch_compaction::decode_completed_summary(
            &response,
            "compact-fixture",
            "agent-%1",
        )
        .unwrap();

        assert_eq!(summary, "## Summary\n\nKeep this.");
    }

    /// Verifies that restricted API-key model-list failures are collapsed to a
    /// stable user-facing reason. This keeps `/model list` readable when the
    /// provider rejects `/v1/models` because the credential is missing the
    /// `api.model.read` scope.
    #[test]
    fn runtime_model_catalog_unavailable_reason_names_missing_model_read_scope() {
        let reason = runtime_model_catalog_unavailable_reason(
            "You have insufficient permissions for this operation. Missing scopes: api.model.read.",
        );

        assert_eq!(reason, "missing-model-read-scope");
    }

    /// Verifies the model compaction prompt retains the session action catalog
    /// and includes bounded transcript source material. Its non-MAAP
    /// interaction kind prevents that catalog from becoming a wire tool schema.
    #[test]
    fn runtime_model_compaction_request_preserves_session_catalog() {
        let profile = ModelProfile {
            provider: "openai".to_string(),
            model: "gpt-test".to_string(),
            model_capabilities: Default::default(),
            reasoning_profile: None,
            latency_preference: None,
            multimodal_required: false,
            provider_options: BTreeMap::new(),
            safety_tier: None,
        };
        let context = AgentContext::new(vec![ContextBlock {
            source: ContextSourceKind::UserInstruction,
            placement: mez_agent::ContextPlacement::ConversationAppend,
            label: "user prompt".to_string(),
            content: "Need a compact summary".to_string(),
        }])
        .unwrap();
        let allowed_actions = AllowedActionSet::all_enabled();
        let request = mez_agent::epoch_compaction::provider::request_from_source(
            &profile,
            "%1",
            "as1",
            context.blocks()[0].content.clone(),
            allowed_actions.clone(),
        );

        assert_eq!(request.interaction_kind, ModelInteractionKind::Compaction);
        assert_eq!(request.allowed_actions, allowed_actions);
        assert!(
            request
                .messages
                .iter()
                .any(|message| message.content.contains("Need a compact summary")),
            "{request:?}"
        );
    }

    /// Verifies `/loop` work prompts remain identical across iterations so the
    /// model restarts from the original task instead of inheriting prior loop
    /// attempt context.
    #[test]
    fn runtime_agent_loop_work_prompt_stays_fresh_across_iterations() {
        let first = runtime_agent_loop_work_prompt(&RuntimeAgentLoopState {
            loop_id: "loop-1".to_string(),
            operation_started_at_unix_seconds: 1,
            invoking_pane_id: "%1".to_string(),
            execution_pane_id: "%1".to_string(),
            original_prompt: "review this document".to_string(),
            goal: None,
            mode: RuntimeAgentLoopMode::ReuseCurrentConversation,
            parent_conversation_id: "parent-conversation".to_string(),
            parent_native_directory: None,
            work_conversation_id: None,
            parent_transcript_entries: 0,
            parent_transcript_high_water: 0,
            parent_frozen_replay: None,
            parent_legacy_history: None,
            parent_no_store_source: None,
            parent_allowed_actions: AllowedActionSet::say_only(),
            parent_prompt_cache_lineage_id: Some("lineage-1".to_string()),
            iteration: 1,
            parent_display_name: None,
            emitted_apply_patch: false,
            max_iterations: 8,
            routed_parent_turn_id: None,
            routed_worker_profile: None,
            completion: None,
        });
        let later = runtime_agent_loop_work_prompt(&RuntimeAgentLoopState {
            loop_id: "loop-1".to_string(),
            operation_started_at_unix_seconds: 1,
            invoking_pane_id: "%1".to_string(),
            execution_pane_id: "%1".to_string(),
            original_prompt: "review this document".to_string(),
            goal: None,
            mode: RuntimeAgentLoopMode::ReuseCurrentConversation,
            parent_conversation_id: "parent-conversation".to_string(),
            parent_native_directory: None,
            work_conversation_id: None,
            parent_transcript_entries: 0,
            parent_transcript_high_water: 0,
            parent_frozen_replay: None,
            parent_legacy_history: None,
            parent_no_store_source: None,
            parent_allowed_actions: AllowedActionSet::say_only(),
            parent_prompt_cache_lineage_id: Some("lineage-1".to_string()),
            iteration: 3,
            parent_display_name: None,
            emitted_apply_patch: false,
            max_iterations: 8,
            routed_parent_turn_id: None,
            routed_worker_profile: None,
            completion: None,
        });

        assert_eq!(first, later);
        assert!(first.contains("review this document"), "{first}");
        assert!(first.contains("Start from this prompt alone"), "{first}");
        assert!(!first.contains("work iteration 3/8"), "{first}");
        assert!(!first.contains("Previous loop assessment"), "{first}");
    }

    /// Verifies `/loop --goal` accepts a quoted semantic goal independently
    /// of the work prompt that follows it.
    ///
    /// Goals commonly contain spaces, so parsing must retain the complete
    /// quoted value while preserving the remaining prompt verbatim.
    #[test]
    fn runtime_agent_loop_goal_parses_quoted_value_and_prompt() {
        let parsed = parse_agent_loop_args(
            "--fork --limit 3 --goal 'all deployment checks pass' run release checks",
        )
        .unwrap();

        assert_eq!(parsed.mode, RuntimeAgentLoopMode::ForkEachIteration);
        assert_eq!(parsed.max_iterations, Some(3));
        assert_eq!(parsed.goal.as_deref(), Some("all deployment checks pass"));
        assert_eq!(parsed.original_prompt, "run release checks");
    }

    /// Verifies `/loop --goal` rejects empty and malformed quoted values.
    ///
    /// Accepting either form would create a semantic loop whose completion
    /// condition cannot be evaluated reliably.
    #[test]
    fn runtime_agent_loop_goal_rejects_invalid_values() {
        let empty = parse_agent_loop_args("--goal='' run checks").unwrap_err();
        assert!(
            empty
                .to_string()
                .contains("/loop --goal requires a non-empty string"),
            "{empty}"
        );

        let malformed = parse_agent_loop_args("--goal 'all checks pass run checks").unwrap_err();
        assert!(
            malformed
                .to_string()
                .contains("/loop --goal contains invalid quoting"),
            "{malformed}"
        );
    }

    /// Verifies goal-mode work prompts require an explicit conservative
    /// met/unmet assessment without changing the original task text.
    #[test]
    fn runtime_agent_loop_goal_prompt_requests_completion_assessment() {
        let prompt = runtime_agent_loop_work_prompt(&RuntimeAgentLoopState {
            loop_id: "loop-goal".to_string(),
            operation_started_at_unix_seconds: 1,
            invoking_pane_id: "%1".to_string(),
            execution_pane_id: "%1".to_string(),
            original_prompt: "run release checks".to_string(),
            goal: Some("all checks pass".to_string()),
            mode: RuntimeAgentLoopMode::ReuseCurrentConversation,
            parent_conversation_id: "parent-conversation".to_string(),
            parent_native_directory: None,
            work_conversation_id: None,
            parent_transcript_entries: 0,
            parent_transcript_high_water: 0,
            parent_frozen_replay: None,
            parent_legacy_history: None,
            parent_no_store_source: None,
            parent_allowed_actions: AllowedActionSet::say_only(),
            parent_display_name: None,
            parent_prompt_cache_lineage_id: Some("lineage-1".to_string()),
            iteration: 1,
            emitted_apply_patch: false,
            max_iterations: 8,
            routed_parent_turn_id: None,
            routed_worker_profile: None,
            completion: None,
        });

        assert!(prompt.starts_with("run release checks"), "{prompt}");
        assert!(prompt.contains("all checks pass"), "{prompt}");
        assert!(prompt.contains("[loop goal: met]"), "{prompt}");
        assert!(prompt.contains("[loop goal: unmet]"), "{prompt}");
    }
}
