//! Provider completion ingress and settlement handoff.

use super::super::{
    AgentId, AgentTurnExecution, AgentTurnState, MezError, Result, RuntimeSessionService,
    runtime_validate_provider_completion_execution, runtime_validate_provider_completion_identity,
};

impl RuntimeSessionService {
    /// Applies a provider-worker completion event through actor-owned runtime
    /// ingress.
    ///
    /// Async provider workers perform network I/O outside the runtime actor and
    /// submit the deterministic turn execution back through this path. The
    /// completion event is validated against the active turn before it can
    /// update transcript, audit, scheduler, approval, prompt, or terminal state.
    #[cfg_attr(
        not(test),
        allow(dead_code, reason = "compatibility entry point used by focused tests")
    )]
    pub async fn apply_agent_provider_completed_event(
        &mut self,
        agent_id: &AgentId,
        turn_id: &str,
        execution: AgentTurnExecution,
    ) -> Result<bool> {
        Box::pin(self.apply_agent_provider_completed_event_inner(agent_id, turn_id, execution))
            .await
    }

    /// Applies content after exact issued-request expense has already settled.
    pub(crate) async fn apply_accounted_provider_completed_event(
        &mut self,
        agent_id: &AgentId,
        turn_id: &str,
        execution: AgentTurnExecution,
    ) -> Result<bool> {
        Box::pin(self.apply_agent_provider_completed_event_with_accounting(
            agent_id, turn_id, execution, true,
        ))
        .await
    }

    /// Owns provider-completion mutation after the caller validates its pane target.
    async fn apply_agent_provider_completed_event_inner(
        &mut self,
        agent_id: &AgentId,
        turn_id: &str,
        execution: AgentTurnExecution,
    ) -> Result<bool> {
        Box::pin(self.apply_agent_provider_completed_event_with_accounting(
            agent_id, turn_id, execution, false,
        ))
        .await
    }

    /// Separates already-settled incurred expense from accepted response content.
    async fn apply_agent_provider_completed_event_with_accounting(
        &mut self,
        agent_id: &AgentId,
        turn_id: &str,
        mut execution: AgentTurnExecution,
        usage_settled: bool,
    ) -> Result<bool> {
        self.require_live()?;
        let Some(turn) = self
            .agent_turn_ledger()
            .turns()
            .iter()
            .find(|turn| turn.turn_id == turn_id)
            .cloned()
        else {
            self.agent.pending_agent_provider_tasks.remove(turn_id);
            self.agent.claimed_agent_provider_tasks.remove(turn_id);
            self.ingest_provider_log(
                "",
                turn_id,
                super::super::presentation::RuntimeProviderLogInput::DiscardProvisional,
            )?;
            return Ok(false);
        };
        if turn.state != AgentTurnState::Running {
            self.agent.pending_agent_provider_tasks.remove(turn_id);
            self.agent.claimed_agent_provider_tasks.remove(turn_id);
            self.ingest_provider_log(
                "",
                turn_id,
                super::super::presentation::RuntimeProviderLogInput::DiscardProvisional,
            )?;
            return Ok(false);
        }
        if self.subagent_descendant_is_fenced(&turn.agent_id) {
            self.agent.pending_agent_provider_tasks.remove(turn_id);
            self.agent.claimed_agent_provider_tasks.remove(turn_id);
            let _ = self.agent.agent_scheduler.cancel(turn_id);
            self.finish_agent_turn_without_shell_session(&turn, AgentTurnState::Interrupted)?;
            return Ok(false);
        }
        if self
            .agent
            .claimed_agent_provider_tasks
            .get(turn_id)
            .is_some_and(|claim| claim.conversation_id != turn.conversation_id)
        {
            self.agent.pending_agent_provider_tasks.remove(turn_id);
            self.agent.claimed_agent_provider_tasks.remove(turn_id);
            let _ = self.agent.agent_scheduler.cancel(turn_id);
            self.finish_agent_turn_without_shell_session(&turn, AgentTurnState::Interrupted)?;
            return Ok(false);
        }
        if self
            .agent_shell_store()
            .get(&turn.pane_id)
            .is_none_or(|session| session.session_id != turn.conversation_id)
        {
            self.agent.pending_agent_provider_tasks.remove(turn_id);
            self.agent.claimed_agent_provider_tasks.remove(turn_id);
            let _ = self.agent.agent_scheduler.cancel(turn_id);
            self.finish_agent_turn_without_shell_session(&turn, AgentTurnState::Interrupted)?;
            return Ok(false);
        }
        let Some(mut model_profile) = self.agent.agent_turn_model_profiles.get(turn_id).cloned()
        else {
            let error = MezError::invalid_state("runtime agent turn has no model profile");
            self.fail_agent_turn_after_provider_completion_application_error(
                &turn,
                execution.response.provider.as_str(),
                None,
                &error,
            );
            return Ok(true);
        };
        if let Err(error) = runtime_validate_provider_completion_identity(
            &turn,
            agent_id.as_str(),
            turn_id,
            &execution,
        ) {
            let error = MezError::from(error);
            let provider_id = execution.response.provider.clone();
            self.fail_agent_turn_after_provider_completion_application_error(
                &turn,
                &provider_id,
                Some(&model_profile),
                &error,
            );
            return Ok(true);
        }
        let consumed_high_water_mark = self
            .agent
            .claimed_agent_provider_tasks
            .get(turn_id)
            .map(|claim| claim.context_event_high_water_mark);
        let request_wait_context = self
            .agent
            .claimed_agent_provider_tasks
            .get(turn_id)
            .and_then(|claim| claim.request_wait_context);
        let owned_child_completion_context = self
            .agent
            .claimed_agent_provider_tasks
            .get(turn_id)
            .map(|claim| claim.owned_child_completion_context.clone())
            .unwrap_or_default();
        let provider_owner = self
            .agent
            .claimed_agent_provider_tasks
            .get(turn_id)
            .and_then(|claim| claim.provider_owner.clone());
        // A context-commit fault may outlive terminal bridge delivery while an
        // older request is in flight. Recover the exact local reference before
        // high-water validation; if it still cannot commit, retain the receipt
        // and use the existing stale-response path rather than settle old work.
        if let Err(error) = self.recover_owned_child_failure_context_for_turn(&turn) {
            self.append_agent_trace_turn_event(
                &turn.pane_id,
                turn_id,
                &format!(
                    "owned_child_failure context_commit_pending error={}",
                    super::super::runtime_agent_terminal_preview(error.message()),
                ),
            )?;
        }
        let request_context_pending = match self.recover_request_wait_context_for_turn(&turn) {
            Ok(pending) => pending,
            Err(error) => {
                let _ = self.append_agent_trace_turn_event(
                    &turn.pane_id,
                    turn_id,
                    &format!(
                        "request_dependency context_commit_pending error={}",
                        super::super::runtime_agent_terminal_preview(error.message())
                    ),
                );
                true
            }
        };
        let completion_context_fault = self.commit_owned_child_completions(&turn).is_err();
        let owned_child_context_pending = completion_context_fault
            || self.owned_child_completion_context_pending(&turn)
            || self.owned_child_failure_context_pending_for_turn(&turn);
        let current_high_water_mark = self
            .agent_turn_contexts()
            .get(turn_id)
            .map(mez_agent::AgentContext::event_sequence_high_water_mark)
            .unwrap_or_default();
        let joined_purpose_revoked = self.joined_coordination_provider_purpose_revoked(turn_id);
        if owned_child_context_pending
            || request_context_pending
            || joined_purpose_revoked
            || consumed_high_water_mark.is_some_and(|consumed| current_high_water_mark > consumed)
        {
            self.agent.pending_agent_provider_tasks.remove(turn_id);
            self.agent.claimed_agent_provider_tasks.remove(turn_id);
            self.ingest_provider_log(
                &turn.pane_id,
                turn_id,
                super::super::presentation::RuntimeProviderLogInput::Terminal,
            )?;
            if joined_purpose_revoked {
                self.park_joined_coordination_after_settlement(turn_id)?;
            } else if !self.parent_has_pending_joined_tasks(turn_id)
                && self.completion_owns_transcript_policy(turn_id)
                && self
                    .agent_turn_executions()
                    .get(turn_id)
                    .is_some_and(super::super::runtime_execution_ready_for_provider_continuation)
            {
                // A joined child may have completed during this retained-purpose
                // inference. Its original group must transfer ordinary result
                // continuation before a fresh claim can consume that result.
                self.admit_completion_provider_continuation(turn_id)?;
            } else {
                self.agent
                    .pending_agent_provider_tasks
                    .insert(turn_id.to_string());
            }
            self.append_agent_trace_turn_event(
                &turn.pane_id,
                turn_id,
                &format!(
                    "provider_response discarded reason={} consumed_event_sequence={} current_event_sequence={}",
                    if joined_purpose_revoked { "revoked_joined_question" } else { "stale_context" },
                    consumed_high_water_mark.unwrap_or_default(),
                    current_high_water_mark
                ),
            )?;
            return Ok(true);
        }
        if execution.request.interaction_kind
            == mez_agent::ModelInteractionKind::SandboxFailureAssessment
        {
            let provider_id = execution.response.provider.clone();
            self.agent.pending_agent_provider_tasks.remove(turn_id);
            self.agent.claimed_agent_provider_tasks.remove(turn_id);
            self.append_agent_trace_turn_event(
                &turn.pane_id,
                turn_id,
                "provider_task completed reason=sandbox_failure_assessment_provider_event",
            )?;
            if let Err(error) =
                self.apply_sandbox_failure_assessment_provider_response(&turn, &execution.response)
            {
                self.append_agent_trace_provider_error(
                    &turn,
                    &provider_id,
                    &model_profile,
                    &error,
                )?;
                let _ = self.settle_pending_sandbox_failure_assessment(
                    turn_id,
                    "assessment_application_error",
                )?;
            }
            return Ok(true);
        }
        if execution.request.interaction_kind == mez_agent::ModelInteractionKind::MacroJudge {
            let Some(step_index) = self.macro_judge_step_index_for_turn(turn_id) else {
                let error = MezError::invalid_state(
                    "macro judge completion has no pending macro judge step",
                );
                let provider_id = execution.response.provider.clone();
                self.fail_agent_turn_after_provider_completion_application_error(
                    &turn,
                    &provider_id,
                    Some(&model_profile),
                    &error,
                );
                return Ok(true);
            };
            let provider_id = execution.response.provider.clone();
            self.agent.pending_agent_provider_tasks.remove(turn_id);
            self.agent.claimed_agent_provider_tasks.remove(turn_id);
            let budgeted = self.runtime_budget_assembly_enabled();
            let trace = self.append_agent_trace_turn_event(
                &turn.pane_id,
                turn_id,
                "provider_task completed reason=macro_judge_provider_event",
            );
            let result = if budgeted {
                // The original claim is retired. Optional display failure
                // cannot discard the only copy of its accounted judgment.
                if let Err(error) = trace {
                    use std::io::Write as _;
                    let _ = writeln!(
                        std::io::stderr().lock(),
                        "mezzanine: macro judge completion trace refused ({:?})",
                        error.kind()
                    );
                }
                self.stage_budget_macro_judge(&turn, &model_profile, step_index, execution)
            } else {
                trace?;
                self.apply_macro_judge_provider_response(&turn, step_index, &execution.response)
            };
            if let Err(error) = result {
                self.fail_agent_turn_after_provider_completion_application_error(
                    &turn,
                    &provider_id,
                    Some(&model_profile),
                    &error,
                );
            }
            return Ok(true);
        }
        if let Err(error) = runtime_validate_provider_completion_execution(&turn, &mut execution) {
            let error = MezError::from(error);
            let provider_id = execution.response.provider.clone();
            self.fail_agent_turn_after_provider_completion_application_error(
                &turn,
                &provider_id,
                Some(&model_profile),
                &error,
            );
            return Ok(true);
        }
        self.consume_active_request_wait_context(&turn, request_wait_context);
        self.consume_owned_child_completion_context(&turn, &owned_child_completion_context);
        // The streamed header handoff must use the same execution-scoped action
        // identity that runtime dispatch and its authoritative presenter use.
        self.scope_provider_execution_action_ids(&turn, &mut execution)?;
        self.ingest_provider_log(
            &turn.pane_id,
            turn_id,
            super::super::presentation::RuntimeProviderLogInput::Validated(&execution),
        )?;
        let execution_profile = mez_agent::apply_auto_sizing_execution_profile(
            model_profile.clone(),
            &execution.request,
        );
        if execution_profile != model_profile {
            self.agent
                .agent_turn_model_profiles
                .insert(turn_id.to_string(), execution_profile.clone());
            self.append_agent_trace_turn_event(
                &turn.pane_id,
                turn_id,
                &format!(
                    "auto_sizing applied provider={} model={} reasoning={}",
                    execution_profile.provider,
                    execution_profile.model,
                    execution_profile
                        .reasoning_profile
                        .as_deref()
                        .unwrap_or("none")
                ),
            )?;
            model_profile = execution_profile;
        }
        self.agent.pending_agent_provider_tasks.remove(turn_id);
        self.agent.claimed_agent_provider_tasks.remove(turn_id);
        self.append_agent_trace_turn_event(
            &turn.pane_id,
            turn_id,
            "provider_task completed reason=typed_provider_event",
        )?;
        let provider_id = execution.response.provider.clone();
        // Settlement carries captured history; do not inline its future into
        // every actor request and event handler.
        if let Err(error) = Box::pin(self.apply_agent_provider_execution_async(
            &turn,
            &model_profile,
            &provider_id,
            provider_owner,
            execution,
            super::result_apply_async::ProviderExecutionApplyOptions {
                defer_external_actions: true,
                usage_settled,
            },
        ))
        .await
        {
            self.fail_agent_turn_after_provider_completion_application_error(
                &turn,
                &provider_id,
                Some(&model_profile),
                &error,
            );
        }
        Ok(true)
    }
}
