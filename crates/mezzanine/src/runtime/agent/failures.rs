//! Runtime agent failure settlement helpers.
//!
//! This module owns terminal failure conversion for provider completion,
//! provider errors, hook blocks, and shell transaction failures. It keeps
//! cleanup, transcript persistence, subagent result emission, and status display
//! decisions grouped around failure handling.

use crate::runtime::render::RuntimeAgentShellPreviewOwner;

use super::{
    ActionResult, ActionStatus, AgentTurnExecution, AgentTurnRecord, AgentTurnState, EventKind,
    MezError, ModelProfile, ModelResponse, Result, RunningShellTransactionRef,
    RuntimeHookPipelineBlock, RuntimeSessionService, RuntimeShellTransactionActionFailure,
    assemble_model_request, json_escape, local_action_plan, runtime_action_status_name,
    runtime_agent_execution_failure_error, runtime_agent_execution_prompt_display_lines,
    runtime_agent_terminal_preview, runtime_agent_turn_state_from_action_results,
    runtime_agent_turn_state_name, runtime_hook_event_name, runtime_mezzanine_error_code,
};

impl RuntimeSessionService {
    /// Settles a provider completion that failed while applying runtime state.
    ///
    /// Provider workers submit deterministic completions back to the runtime
    /// actor after the claim lease has been cleared. Any error while applying
    /// those completions must therefore become a pane-local failed turn or an
    /// explicit retained refusal. Failed retirement never authorizes deleting
    /// source or terminating unrelated daemon request paths.
    ///
    /// # Parameters
    /// - `turn`: The active turn being settled.
    /// - `provider_id`: The provider that produced the completion.
    /// - `model_profile`: The effective model profile for the completion.
    /// - `error`: The runtime application error to surface.
    pub(crate) fn fail_agent_turn_after_provider_completion_application_error(
        &mut self,
        turn: &AgentTurnRecord,
        provider_id: &str,
        model_profile: Option<&ModelProfile>,
        error: &MezError,
    ) {
        if self.agent_provider_failure_is_refused(&turn.turn_id) {
            return;
        }
        let _ = self.append_agent_trace_turn_event(
        &turn.pane_id,
        &turn.turn_id,
        &format!(
            "provider_execution failed reason=completion_application_error error_kind={} error={}",
            runtime_mezzanine_error_code(error.kind()),
            runtime_agent_terminal_preview(error.message())
        ),
    );
        let current_state = self
            .agent_turn_ledger()
            .turns()
            .iter()
            .find(|candidate| candidate.turn_id == turn.turn_id)
            .map(|candidate| candidate.state);
        if !matches!(
            current_state,
            Some(AgentTurnState::Queued | AgentTurnState::Running | AgentTurnState::Blocked)
        ) {
            return;
        }
        let Some(source) = self.capture_provider_failure_source(&turn.turn_id) else {
            return;
        };
        if self.provider_offer_has_completion_progress_owner(&turn.turn_id) {
            self.retain_provider_failure_refusal(
                source,
                error,
                MezError::invalid_state(
                    "provider completion failure retained behind original completion ownership",
                ),
            );
            return;
        }
        let result = match model_profile {
            Some(profile) => {
                self.fail_agent_turn_for_provider_error(turn, provider_id, profile, error)
            }
            None => Err(MezError::invalid_state(
                "provider completion failure has no retained model profile",
            )),
        };
        if let Err(mut settlement) = result {
            if !error.is_agent_request_assembly_failure()
                && !settlement.is_agent_request_assembly_failure()
            {
                // A detached worker can still retire through the original
                // checked path without assembling a replacement request. Try
                // that valid fallback before retaining a refusal. Its gates
                // still own persistence, source retention and parent recovery.
                match self.complete_running_agent_turn_and_start_ready(
                    turn,
                    AgentTurnState::Failed,
                    "completion_application_error_checked_cleanup",
                ) {
                    Ok(()) => return,
                    Err(cleanup) => {
                        settlement = cleanup.with_context(format!(
                            "provider failure reporting also failed: {settlement}; checked terminal cleanup"
                        ));
                    }
                }
            }
            // Required retirement failure cannot authorize deletion of the
            // original context, effects, profile or pending append obligations.
            self.retain_provider_failure_refusal(source, error, settlement);
        }
    }

    /// Runs the fail agent turn for provider error operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    pub(crate) fn fail_agent_turn_for_provider_error(
        &mut self,
        turn: &AgentTurnRecord,
        provider_id: &str,
        model_profile: &ModelProfile,
        error: &MezError,
    ) -> Result<()> {
        if error.is_agent_request_assembly_failure() {
            // The actor failure boundary retains a bounded refusal. Rebuilding
            // the rejected request here could repeat the same validation error
            // and fabricate execution/persistence evidence for an unissued call.
            return Err(error.clone());
        }
        self.refresh_agent_turn_mcp_catalog_context(turn)?;
        self.refresh_agent_turn_project_guidance_context(turn)?;
        let context = self
            .agent_turn_contexts()
            .get(&turn.turn_id)
            .cloned()
            .ok_or_else(|| MezError::invalid_state("runtime agent turn context is unavailable"))?;
        let request = match self.provider_registry().provider(&model_profile.provider) {
            Some(provider_config) => {
                let api = mez_agent::resolve_provider_api(
                    &provider_config.kind,
                    provider_config.api.as_deref(),
                )?;
                assemble_model_request(model_profile, api, turn, &context)?
            }
            None => crate::integrations::agent::context::assemble_model_request_fail_closed(
                model_profile,
                turn,
                &context,
            )?,
        };
        let missing_budget = error.missing_compaction_budget();
        let mut raw_text = match (missing_budget, error.provider_raw_text()) {
            (Some(facts), _) => {
                let (provider, model) = facts
                    .rejected_model
                    .as_ref()
                    .map(|(provider, model)| (provider.as_str(), model.as_str()))
                    .unwrap_or((provider_id, model_profile.model.as_str()));
                format!(
                    "provider_error: {provider:?}/{model:?} rejected the request for exceeding its context limit; {}",
                    facts.guidance(),
                )
            }
            (None, Some(raw_text)) => format!("{raw_text}\nprovider_error: {error}"),
            (None, None) => format!("provider_error: {error}"),
        };
        if let Some(facts) = error.compaction_failure() {
            // A typed auxiliary record is rendered independently of ordinary
            // MAAP attribution. Only enums/counters/units enter the transcript.
            raw_text.push('\n');
            raw_text.push_str(&facts.diagnostic_line());
        }
        let safe_fallbacks = match self
            .agent
            .agent_turn_configured_model_profiles
            .get(&turn.turn_id)
        {
            _ if missing_budget.is_some() => Vec::new(),
            Some(profile_name) => self
                .provider_registry()
                .safe_fallback_profiles(profile_name)?,
            None if turn.model_profile.starts_with("routed:") => Vec::new(),
            None => self
                .provider_registry()
                .safe_fallback_profiles(&turn.model_profile)?,
        };
        if !safe_fallbacks.is_empty() {
            raw_text.push_str("\nsafe_fallback_profiles: ");
            raw_text.push_str(&safe_fallbacks.join(","));
        }
        let mut execution = AgentTurnExecution {
            request,
            response: ModelResponse {
                provider: provider_id.to_string(),
                model: model_profile.model.clone(),
                raw_text,
                usage: Default::default(),
                latest_request_usage: None,
                quota_usage: Default::default(),
                action_batch: None,
                provider_transcript_events: Vec::new(),
            },
            latest_response_usage: Default::default(),
            routing_token_usage_by_model: std::collections::BTreeMap::new(),
            action_results: Vec::new(),
            final_turn: true,
            terminal_state: AgentTurnState::Failed,
        };
        if let Some(facts) = error.recovery_facts() {
            execution.attach_recovery_facts(facts.clone());
        }
        self.retain_canonical_recovery_diagnostic(turn, &execution)?;
        self.capture_completion_before_provider_error(turn)?;
        self.agent_turn_executions_mut()
            .insert(turn.turn_id.clone(), execution.clone());
        let transcript_entries =
            self.persist_runtime_agent_turn_execution_transcript(turn, &execution)?;
        let inhibits_new_work =
            crate::integrations::agent::provider::provider_failure_inhibits_new_work(error);
        self.emit_provider_error_terminal_result(turn, &execution, inhibits_new_work)?;
        if !self
            .complete_provider_error_routed_presentation(&turn.turn_id, AgentTurnState::Failed)?
        {
            self.complete_running_agent_turn_and_start_ready(
                turn,
                AgentTurnState::Failed,
                "provider_error",
            )?;
        }
        if turn.cooperation_mode.as_deref() == Some("macro-orchestration") {
            let parent_agent_id = format!("agent-{}", turn.pane_id);
            let _ = self.close_subagent_descendants_for_parent_conversation(
                &parent_agent_id,
                &turn.conversation_id,
                "macro orchestration turn failed",
            );
        }
        self.append_provider_outcome_status(
            &turn.turn_id,
            AgentTurnState::Failed,
            format!(
                r#"{{"pane_id":"{}","agent_prompt_turn":"{}","state":"failed","provider":"{}","error":"{}","transcript_entries":{}}}"#,
                json_escape(&turn.pane_id),
                json_escape(&turn.turn_id),
                json_escape(provider_id),
                if missing_budget.is_some() {
                    crate::error::MissingCompactionBudget::CODE
                } else {
                    "provider_error"
                },
                transcript_entries
            ),
        )?;
        self.set_agent_prompt_display_lines_if_pane_present(
            &turn.pane_id,
            runtime_agent_execution_prompt_display_lines(
                &turn.turn_id,
                provider_id,
                &execution,
                0,
                transcript_entries,
            ),
        )?;
        Ok(())
    }

    /// Settles a running shell action as a runtime failure after its external
    /// pane transaction fails to reach a normal action-result boundary.
    pub(crate) fn fail_running_shell_transaction_action(
        &mut self,
        transaction_ref: &RunningShellTransactionRef,
        marker: &str,
        failure: RuntimeShellTransactionActionFailure,
    ) -> Result<usize> {
        if !self.shell_action_occurrence_is_current(transaction_ref, &failure.action_id) {
            return Ok(0);
        }
        let turn = self
            .agent_turn_ledger()
            .turns()
            .iter()
            .find(|turn| turn.turn_id == transaction_ref.turn_id)
            .cloned();
        // Resolve the boundary this settlement failed under before the fallback
        // audit entry and active bypass marker are consumed: the audit entry and
        // the active bypass are the only evidence that it ran outside the
        // sandbox, and the audit append removes that entry.
        let sandbox_evidence = turn
            .as_ref()
            .map(|turn| self.sandbox_evidence_for_action_id(turn, &failure.action_id, None, None));
        let audit = self.append_sandbox_fallback_result_audit(
            &transaction_ref.turn_id,
            &failure.action_id,
            "failed",
        );
        self.settle_pane_result_audit(&transaction_ref.turn_id, audit)?;
        self.clear_sandbox_bypass_for_action(&transaction_ref.turn_id, &failure.action_id);
        let Some(turn) = turn else {
            return Ok(0);
        };
        let maybe_failure = {
            let execution = self
                .agent_turn_executions_mut()
                .get_mut(&turn.turn_id)
                .ok_or_else(|| MezError::invalid_state("running agent execution is unavailable"))?;
            let batch = execution.response.action_batch.as_ref().ok_or_else(|| {
                MezError::invalid_state("running agent execution has no action batch")
            })?;
            let Some(action) = batch
                .actions
                .iter()
                .find(|action| action.id == failure.action_id)
                .cloned()
            else {
                // A timeout/failure for an already-superseded action is stale.
                return Ok(0);
            };
            let Some(result_index) = execution
                .action_results
                .iter()
                .position(|result| result.action_id == failure.action_id)
            else {
                // A timeout/failure for an already-superseded result is stale.
                return Ok(0);
            };
            if execution.action_results[result_index].status != ActionStatus::Running {
                None
            } else {
                let plan = local_action_plan(&action)?.ok_or_else(|| {
                    MezError::invalid_state(
                        "shell transaction failure does not match shell-backed action payload",
                    )
                })?;
                let structured_content = mez_agent::shell_action_structured_content_json(
                    &action,
                    &plan,
                    Some("pane_shell"),
                    failure.sent_to_pane,
                    serde_json::Value::Null,
                    &[],
                    failure.terminal_observation.clone(),
                );
                let mut result = ActionResult::failed(
                    &turn,
                    &action,
                    failure.status,
                    failure.code.clone(),
                    failure.message.clone(),
                )?;
                result.structured_content_json = Some(structured_content);
                if let Some(evidence) = sandbox_evidence.as_ref() {
                    evidence.attach_to_shell_result(&action, &mut result);
                }
                execution.action_results[result_index] = result;
                execution.terminal_state = runtime_agent_turn_state_from_action_results(
                    &execution.action_results,
                    execution.final_turn,
                );
                let observed_result = execution.action_results[result_index].clone();
                let terminal_state = execution.terminal_state;
                let transition_trace = format!(
                    "action {} {} reason={} terminal_state={}",
                    failure.action_id,
                    runtime_action_status_name(failure.status),
                    failure.trace_reason,
                    runtime_agent_turn_state_name(terminal_state)
                );
                Some((
                    execution.clone(),
                    observed_result,
                    terminal_state,
                    transition_trace,
                ))
            }
        };
        let Some((mut execution, observed_result, mut terminal_state, transition_trace)) =
            maybe_failure
        else {
            return Ok(0);
        };
        self.settle_agent_shell_output_preview(
            &turn.pane_id,
            &RuntimeAgentShellPreviewOwner {
                turn_id: turn.turn_id.clone(),
                action_id: observed_result.action_id.clone(),
                marker: marker.to_string(),
            },
        );

        if self.agent_provider_failure_is_refused(&turn.turn_id) {
            self.retain_refused_pane_result(&turn.turn_id, std::slice::from_ref(&observed_result));
            return Ok(1);
        }
        self.append_agent_trace_turn_event(&turn.pane_id, &turn.turn_id, &transition_trace)?;
        self.append_agent_trace_maap_action_results(
            &turn.pane_id,
            &turn.turn_id,
            "shell_transaction_failure_action_result",
            std::slice::from_ref(&observed_result),
        )?;
        self.record_runtime_agent_patch_results_for_turn(&turn, &execution);
        self.append_agent_error_text_to_terminal_buffer(
            &turn.pane_id,
            &format!("agent: {}", failure.message),
        )?;
        self.present_agent_action_outcomes_to_terminal_buffer(&turn.pane_id, &execution)?;
        self.append_runtime_agent_execution_failure_audit(&turn, &execution)?;
        let feedback = self.settle_agent_failure_feedback_for_correction(
            &turn,
            &mut execution,
            "shell_transaction_runtime_failure",
        )?;
        if feedback == super::CompletionSettlementDisposition::Retained {
            return Ok(1);
        }
        let transcript_entries = if feedback == super::CompletionSettlementDisposition::Queued {
            self.agent_turn_executions_mut().remove(&turn.turn_id);
            terminal_state = AgentTurnState::Running;
            0
        } else {
            let transcript_entries =
                self.persist_runtime_agent_turn_execution_transcript(&turn, &execution)?;
            self.emit_subagent_task_result_for_execution(&turn, &execution)?;
            self.complete_running_agent_turn_and_start_ready(
                &turn,
                terminal_state,
                &failure.trace_reason,
            )?;
            transcript_entries
        };
        self.append_pane_outcome_status(
            transaction_ref,
            marker,
            terminal_state,
            format!(
                r#"{{"pane_id":"{}","agent_prompt_turn":"{}","state":"{}","shell_transaction":"failed","marker":"{}","reason":"{}","transcript_entries":{}}}"#,
                json_escape(&turn.pane_id),
                json_escape(&turn.turn_id),
                runtime_agent_turn_state_name(terminal_state),
                json_escape(marker),
                json_escape(&failure.trace_reason),
                transcript_entries
            ),
        )?;
        self.set_agent_prompt_display_lines_if_pane_present(
            &turn.pane_id,
            runtime_agent_execution_prompt_display_lines(
                &turn.turn_id,
                &execution.response.provider,
                &execution,
                0,
                transcript_entries,
            ),
        )?;
        Ok(1)
    }

    /// Settles multiple actions owned by one shell transaction and turn before
    /// applying terminal lifecycle cleanup.
    ///
    /// Shared prerequisite transactions, such as one Bubblewrap capability
    /// probe with multiple waiters, must update every waiting action while the
    /// execution is still live. The turn is persisted and completed only after
    /// all matching running results have become terminal.
    pub(crate) fn fail_running_shell_transaction_actions(
        &mut self,
        transaction_ref: &RunningShellTransactionRef,
        marker: &str,
        failures: Vec<RuntimeShellTransactionActionFailure>,
    ) -> Result<usize> {
        if failures.is_empty() {
            return Ok(0);
        }
        let turn = self
            .agent_turn_ledger()
            .turns()
            .iter()
            .find(|turn| turn.turn_id == transaction_ref.turn_id)
            .cloned();
        // Resolve every settled action's boundary before the fallback audit
        // entries and active bypass markers are consumed: they are the only
        // evidence that these settlements ran outside the sandbox.
        let sandbox_evidence = turn.as_ref().map(|turn| {
            failures
                .iter()
                .map(|failure| {
                    (
                        failure.action_id.clone(),
                        self.sandbox_evidence_for_action_id(turn, &failure.action_id, None, None),
                    )
                })
                .collect::<Vec<_>>()
        });
        for failure in &failures {
            self.append_sandbox_fallback_result_audit(
                &transaction_ref.turn_id,
                &failure.action_id,
                "failed",
            )?;
            self.clear_sandbox_bypass_for_action(&transaction_ref.turn_id, &failure.action_id);
        }
        let Some(turn) = turn else {
            return Ok(0);
        };
        let (mut execution, observed_results, transition_traces) = {
            let execution = self
                .agent_turn_executions_mut()
                .get_mut(&turn.turn_id)
                .ok_or_else(|| MezError::invalid_state("running agent execution is unavailable"))?;
            let batch = execution.response.action_batch.as_ref().ok_or_else(|| {
                MezError::invalid_state("running agent execution has no action batch")
            })?;
            let mut observed_results = Vec::new();
            let mut transition_traces = Vec::new();
            for failure in &failures {
                let Some(action) = batch
                    .actions
                    .iter()
                    .find(|action| action.id == failure.action_id)
                    .cloned()
                else {
                    continue;
                };
                let Some(result_index) = execution
                    .action_results
                    .iter()
                    .position(|result| result.action_id == failure.action_id)
                else {
                    continue;
                };
                if execution.action_results[result_index].status != ActionStatus::Running {
                    continue;
                }
                let plan = local_action_plan(&action)?.ok_or_else(|| {
                    MezError::invalid_state(
                        "shell transaction failure does not match shell-backed action payload",
                    )
                })?;
                let structured_content = mez_agent::shell_action_structured_content_json(
                    &action,
                    &plan,
                    Some("pane_shell"),
                    failure.sent_to_pane,
                    serde_json::Value::Null,
                    &[],
                    failure.terminal_observation.clone(),
                );
                let mut result = ActionResult::failed(
                    &turn,
                    &action,
                    failure.status,
                    failure.code.clone(),
                    failure.message.clone(),
                )?;
                result.structured_content_json = Some(structured_content);
                if let Some(evidence) = sandbox_evidence.as_ref().and_then(|evidence| {
                    evidence
                        .iter()
                        .find(|(action_id, _)| action_id == &failure.action_id)
                        .map(|(_, evidence)| evidence)
                }) {
                    evidence.attach_to_shell_result(&action, &mut result);
                }
                execution.action_results[result_index] = result.clone();
                observed_results.push(result);
                transition_traces.push(format!(
                    "action {} {} reason={}",
                    failure.action_id,
                    runtime_action_status_name(failure.status),
                    failure.trace_reason
                ));
            }
            if observed_results.is_empty() {
                return Ok(0);
            }
            execution.terminal_state = runtime_agent_turn_state_from_action_results(
                &execution.action_results,
                execution.final_turn,
            );
            (execution.clone(), observed_results, transition_traces)
        };
        let terminal_state = execution.terminal_state;
        for result in &observed_results {
            self.settle_agent_shell_output_preview(
                &turn.pane_id,
                &RuntimeAgentShellPreviewOwner {
                    turn_id: turn.turn_id.clone(),
                    action_id: result.action_id.clone(),
                    marker: marker.to_string(),
                },
            );
        }
        for transition_trace in transition_traces {
            self.append_agent_trace_turn_event(
                &turn.pane_id,
                &turn.turn_id,
                &format!(
                    "{transition_trace} terminal_state={}",
                    runtime_agent_turn_state_name(terminal_state)
                ),
            )?;
        }
        self.append_agent_trace_maap_action_results(
            &turn.pane_id,
            &turn.turn_id,
            "shell_transaction_failure_action_results",
            &observed_results,
        )?;
        self.record_runtime_agent_patch_results_for_turn(&turn, &execution);
        self.append_agent_error_text_to_terminal_buffer(
            &turn.pane_id,
            &format!("agent: {}", failures[0].message),
        )?;
        self.present_agent_action_outcomes_to_terminal_buffer(&turn.pane_id, &execution)?;
        self.append_runtime_agent_execution_failure_audit(&turn, &execution)?;
        let trace_reason = failures[0].trace_reason.as_str();
        let feedback = self.settle_agent_failure_feedback_for_correction(
            &turn,
            &mut execution,
            "shell_transaction_runtime_failure",
        )?;
        if feedback == super::CompletionSettlementDisposition::Retained {
            return Ok(1);
        }
        let transcript_entries = if feedback == super::CompletionSettlementDisposition::Queued {
            self.agent_turn_executions_mut().remove(&turn.turn_id);
            0
        } else {
            let transcript_entries =
                self.persist_runtime_agent_turn_execution_transcript(&turn, &execution)?;
            self.emit_subagent_task_result_for_execution(&turn, &execution)?;
            self.complete_running_agent_turn_and_start_ready(&turn, terminal_state, trace_reason)?;
            transcript_entries
        };
        self.append_lifecycle_event(
            EventKind::AgentStatus,
            format!(
                r#"{{"pane_id":"{}","agent_prompt_turn":"{}","state":"{}","shell_transaction":"failed","marker":"{}","reason":"{}","failed_actions":{},"transcript_entries":{}}}"#,
                json_escape(&turn.pane_id),
                json_escape(&turn.turn_id),
                runtime_agent_turn_state_name(terminal_state),
                json_escape(marker),
                json_escape(trace_reason),
                observed_results.len(),
                transcript_entries
            ),
        )?;
        self.set_agent_prompt_display_lines_if_pane_present(
            &turn.pane_id,
            runtime_agent_execution_prompt_display_lines(
                &turn.turn_id,
                &execution.response.provider,
                &execution,
                0,
                transcript_entries,
            ),
        )?;
        Ok(observed_results.len())
    }

    /// Records provider-style audit metadata for an execution that failed after
    /// the provider response was accepted by the runtime.
    pub(crate) fn append_runtime_agent_execution_failure_audit(
        &mut self,
        turn: &AgentTurnRecord,
        execution: &AgentTurnExecution,
    ) -> Result<()> {
        if self.completion_owns_transcript_policy(&turn.turn_id) {
            return self.append_completion_failure_audit_once(
                turn,
                execution,
                Self::append_runtime_agent_execution_failure_audit_unowned,
            );
        }
        self.append_runtime_agent_execution_failure_audit_unowned(turn, execution)
    }

    /// Unchanged no-group audit/profile behavior and actual append operation.
    fn append_runtime_agent_execution_failure_audit_unowned(
        &mut self,
        turn: &AgentTurnRecord,
        execution: &AgentTurnExecution,
    ) -> Result<()> {
        let Some(model_profile) = self
            .agent
            .agent_turn_model_profiles
            .get(&turn.turn_id)
            .cloned()
        else {
            return Ok(());
        };
        let error = runtime_agent_execution_failure_error(execution);
        let provider_id = model_profile.provider.clone();
        self.append_provider_request_failure_audit(turn, &model_profile, &provider_id, &error)
    }

    /// Runs the fail agent turn for hook block operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    pub(crate) fn fail_agent_turn_for_hook_block(
        &mut self,
        turn: &AgentTurnRecord,
        model_profile: &ModelProfile,
        block: &RuntimeHookPipelineBlock,
    ) -> Result<()> {
        self.refresh_agent_turn_mcp_catalog_context(turn)?;
        self.refresh_agent_turn_project_guidance_context(turn)?;
        let context = self
            .agent_turn_contexts()
            .get(&turn.turn_id)
            .cloned()
            .ok_or_else(|| MezError::invalid_state("runtime agent turn context is unavailable"))?;
        let request = match self.provider_registry().provider(&model_profile.provider) {
            Some(provider_config) => {
                let api = mez_agent::resolve_provider_api(
                    &provider_config.kind,
                    provider_config.api.as_deref(),
                )?;
                assemble_model_request(model_profile, api, turn, &context)?
            }
            None => crate::integrations::agent::context::assemble_model_request_fail_closed(
                model_profile,
                turn,
                &context,
            )?,
        };
        let execution = AgentTurnExecution {
            request,
            response: ModelResponse {
                provider: "runtime".to_string(),
                model: model_profile.model.clone(),
                raw_text: format!(
                    "hook_blocked: hook_id={} event={} message={}",
                    block.hook_id,
                    runtime_hook_event_name(block.event),
                    block.message
                ),
                usage: Default::default(),
                latest_request_usage: None,
                quota_usage: Default::default(),
                action_batch: None,
                provider_transcript_events: Vec::new(),
            },
            latest_response_usage: Default::default(),
            routing_token_usage_by_model: std::collections::BTreeMap::new(),
            action_results: Vec::new(),
            final_turn: true,
            terminal_state: AgentTurnState::Failed,
        };
        let transcript_entries =
            self.persist_runtime_agent_turn_execution_transcript(turn, &execution)?;
        // A blocking hook is an explicit admission decision, not an ordinary
        // failed attempt that permits the loop to offer the work again.
        self.emit_subagent_task_result_for_failure(turn, &execution, true)?;
        self.complete_running_agent_turn_and_start_ready(
            turn,
            AgentTurnState::Failed,
            "hook_blocked",
        )?;
        self.append_provider_outcome_status(
            &turn.turn_id,
            AgentTurnState::Failed,
            format!(
                r#"{{"pane_id":"{}","agent_prompt_turn":"{}","state":"failed","error":"hook_blocked","hook_id":"{}","transcript_entries":{}}}"#,
                json_escape(&turn.pane_id),
                json_escape(&turn.turn_id),
                json_escape(&block.hook_id),
                transcript_entries
            ),
        )?;
        self.set_agent_prompt_display_lines_if_pane_present(
            &turn.pane_id,
            runtime_agent_execution_prompt_display_lines(
                &turn.turn_id,
                "runtime",
                &execution,
                0,
                transcript_entries,
            ),
        )?;
        Ok(())
    }
}
