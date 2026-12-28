//! Agent turn outcome, failure, and recovery-output helpers.
//!
//! This module owns provider-completion validation, action-result failure
//! classification, model-recovery guidance, and terminal-safe failure output
//! shaping for runtime agent turns. Keeping these helpers outside the service
//! facade leaves the facade focused on state transitions and dispatch.

use super::{
    ActionPresentationInput, ActionResult, ActionStatus, AgentAction, AgentActionPayload,
    AgentTurnExecution, AgentTurnRecord, AgentTurnState, BlockedApprovalRequest, ContextSourceKind,
    MezError, ProviderApiCompatibility, Result, RuntimeSessionService, action_outcome_line,
    action_summary, current_unix_seconds, local_action_plan, network_action_plan,
    runtime_action_abandoned_not_started_code, runtime_action_feedback_admission_reason,
    runtime_action_result_is_abandoned_unstarted, runtime_action_result_is_feedback_candidate,
    runtime_action_type_is_local_unstarted_sibling, runtime_action_type_is_shell_backed,
    runtime_agent_terminal_preview, runtime_agent_turn_duration_display,
    runtime_agent_turn_state_name, runtime_execution_can_feed_failure_to_model,
    runtime_execution_uses_unbounded_apply_patch_recovery, runtime_failure_feedback_attempt_keys,
    runtime_failure_feedback_status_line, runtime_mezzanine_error_code,
    runtime_provider_audit_error_message,
};
use std::collections::BTreeMap;

/// Collects newly terminal action results in the order the actor observes
/// terminal transitions.
///
/// Callers invoke this after planning and after each executor family. The
/// result vector is therefore ordered by actor transition boundaries rather
/// than MAAP array position or one final category scan.
#[derive(Debug, Default, Clone)]
pub(super) struct RuntimeTerminalActionObservations {
    action_ids: std::collections::BTreeSet<String>,
    results: Vec<ActionResult>,
}

impl RuntimeTerminalActionObservations {
    /// Observes terminal transitions visible at the current actor boundary.
    pub(super) fn observe(&mut self, execution: &AgentTurnExecution) {
        self.observe_results(&execution.action_results);
    }

    /// Observes one actor-boundary result projection without using action-array
    /// order as a substitute for prior observation order.
    pub(super) fn observe_results(&mut self, results: &[ActionResult]) {
        for result in results {
            if result.is_terminal() && self.action_ids.insert(result.action_id.clone()) {
                self.results.push(result.clone());
            }
        }
    }

    /// Returns terminal results in actor observation order.
    pub(super) fn results(&self) -> &[ActionResult] {
        &self.results
    }
}

/// Builds the native tool-result event required by one continuity owner's API.
fn provider_tool_result_event(
    provider_owner: &mez_agent::ProviderContinuityOwner,
    tool_call_id: &str,
    content: &str,
) -> Result<mez_agent::ProviderTranscriptEvent> {
    let event = match provider_owner.api() {
        ProviderApiCompatibility::OpenAiResponses => Ok(
            mez_agent::ProviderTranscriptEvent::OpenAiFunctionCallOutput {
                call_id: tool_call_id.to_string(),
                output: content.to_string(),
            },
        ),
        ProviderApiCompatibility::DeepSeekChatCompletions => {
            Ok(mez_agent::ProviderTranscriptEvent::DeepSeekToolResult {
                tool_call_id: tool_call_id.to_string(),
                content: content.to_string(),
            })
        }
        ProviderApiCompatibility::OpenAiChatCompletions => Ok(
            mez_agent::ProviderTranscriptEvent::OpenAiChatCompletionsToolResult {
                provider_id: provider_owner.provider_id().to_string(),
                tool_call_id: tool_call_id.to_string(),
                content: content.to_string(),
            },
        ),
        ProviderApiCompatibility::AnthropicMessages => Err(MezError::invalid_state(format!(
            "provider API `{}` does not support native tool-result continuity",
            provider_owner.api().as_str()
        ))),
    }?;
    event
        .bounded_tool_result()
        .ok_or_else(|| MezError::invalid_state("native tool-result envelope exceeds durable limit"))
}

impl RuntimeSessionService {
    /// Isolated fixture budget oracle; reading does not consume a correction.
    #[cfg(test)]
    pub(crate) fn failure_feedback_attempt_total_for_tests(&self) -> usize {
        self.agent
            .agent_turn_failure_feedback_attempts
            .values()
            .copied()
            .sum()
    }
    /// Retains already observed terminal effects before an application error
    /// escapes its execution owner. This commits only original action evidence,
    /// in observation order; it neither retries effects nor queues a provider.
    /// A retention failure keeps the causal error and reports both failures.
    pub(super) fn retain_settled_results_after_application_error(
        &mut self,
        turn_id: &str,
        execution: &AgentTurnExecution,
        results: &[ActionResult],
        error: MezError,
    ) -> MezError {
        let facts = error
            .recovery_facts()
            .cloned()
            .or_else(|| execution.recovery_facts().cloned());
        let error = if !results.is_empty()
            && let Err(retention) = self.commit_settled_action_results_context(turn_id, results)
        {
            MezError::invalid_state(format!(
                "{error}; settled action evidence retention failed: {retention}"
            ))
        } else {
            error
        };
        match facts {
            Some(facts) => error.with_recovery_facts(facts),
            None => error,
        }
    }

    /// Queues one provider continuation after model-correctable action
    /// failures.
    ///
    /// Most model-correctable failures consume a bounded recovery budget keyed
    /// by stable failed-action signatures. Only eligible `apply_patch` hunk
    /// mismatches bypass that budget so the model can refresh exact context.
    /// Pre-execution malformed batch syntax uses the separate bounded canonical
    /// MAAP repair owner, not an unbounded failed-action retry loop.
    ///
    /// Real execution failures are useful model context: a bad shell command,
    /// timeout, or failed tool call often gives the model enough information to
    /// correct itself. Policy/user denials, cancellations and user interrupts
    /// stay excluded. An opaque pre-effect unavailable `close_agent` rejection
    /// permits bounded rediscovery or a changed course, not automatic replay or
    /// any relaxation of persistent-child ownership.
    #[cfg(test)]
    pub(crate) fn queue_agent_failure_feedback_for_correction(
        &mut self,
        turn: &AgentTurnRecord,
        execution: &mut AgentTurnExecution,
        reason: &str,
    ) -> Result<bool> {
        // Queue-only compatibility: false means no insertion, not a terminal
        // decision. Settlement consumers must handle the three-way facade.
        Ok(matches!(
            self.settle_agent_failure_feedback_for_correction(turn, execution, reason)?,
            super::completion::CompletionSettlementDisposition::Queued
        ))
    }

    /// Retains original canonical source before budget/context/append changes.
    /// Retained keeps the bounded group and eligible recovery obligation; only
    /// an actual insertion is Queued, and only policy exhaustion is Declined.
    pub(crate) fn settle_agent_failure_feedback_for_correction(
        &mut self,
        turn: &AgentTurnRecord,
        execution: &mut AgentTurnExecution,
        reason: &str,
    ) -> Result<super::completion::CompletionSettlementDisposition> {
        use super::completion::{
            CompletionScope, CompletionSettlementDisposition, CompletionSettlementIntent,
        };
        if !self.completion_owns_transcript_policy(&turn.turn_id) {
            return self.queue_agent_failure_feedback_after_retention(turn, execution, reason);
        }
        if let Err(error) = self.ensure_completion_settlement_source_current(turn, execution) {
            self.record_completion_required_failure(
                &turn.turn_id,
                "settlement_source",
                None,
                None,
                &error,
            );
            return Err(error);
        }
        let scope = self.begin_completion_scope(&turn.turn_id, CompletionScope::Callback);
        let result = (|| -> Result<CompletionSettlementDisposition> {
            self.stage_completion_group_transcript(&turn.turn_id)?;
            self.retain_completion_settlement_intent(
                &turn.turn_id,
                CompletionSettlementIntent::Failure,
            );
            if !self.completion_settlement_binding_current(&turn.turn_id)
                || !self
                    .agent_turn_ledger()
                    .turn(&turn.turn_id)
                    .is_some_and(|current| current.state == AgentTurnState::Running)
                || self.agent_turn_is_human_paused(&turn.turn_id)
                || !self.completion_group_publication_ready(&turn.turn_id)
                || self.completion_settlement_publication_pending(&turn.turn_id)
                || self.agent_provider_task_is_owned(&turn.turn_id)
            {
                return Ok(CompletionSettlementDisposition::Retained);
            }
            let disposition =
                self.queue_agent_failure_feedback_after_retention(turn, execution, reason)?;
            match disposition {
                CompletionSettlementDisposition::Queued => {
                    self.retain_queued_completion_correction_source(turn)?;
                    self.clear_completion_settlement_intent(&turn.turn_id);
                    Ok(disposition)
                }
                CompletionSettlementDisposition::Declined => {
                    if execution.terminal_state == AgentTurnState::Running {
                        self.clear_completion_settlement_intent(&turn.turn_id);
                    }
                    Ok(disposition)
                }
                CompletionSettlementDisposition::Retained => Ok(disposition),
            }
        })();
        let result = result.map_err(|error| {
            self.retain_completion_settlement_error(
                &turn.turn_id,
                "ordinary_failure_feedback",
                error,
            )
        });
        self.end_completion_scope(scope, "ordinary_failure_feedback", false, result)
    }

    /// A pending key owns a late-bound ordinary turn, not a frozen request or
    /// claim generation. Reusing it grants no dispatch/policy/lease authority.
    /// Reject incompatible ownership BEFORE budget/context mutation, then check
    /// again after canonical feedback is committed. Actual claim admission still
    /// validates current context, identity, policy and its newly allocated lease.
    fn failure_feedback_pending_destination_is_current(&self, turn: &AgentTurnRecord) -> bool {
        if self.completion_owns_transcript_policy(&turn.turn_id)
            || !self.agent_provider_task_is_pending(&turn.turn_id)
            || self.agent_provider_task_is_claimed(&turn.turn_id)
            || self.agent_turn_is_human_paused(&turn.turn_id)
            || self.subagent_descendant_is_fenced(&turn.agent_id)
            || self.agent_is_compacting(&turn.pane_id)
            || self.persistence.bookkeeping_pending(&turn.conversation_id)
            || self
                .macro_judge_step_index_for_turn(&turn.turn_id)
                .is_some()
            || self
                .agent
                .sandbox_failure_assessments
                .contains_key(&turn.turn_id)
            || self.routed_presentation_turn(&turn.turn_id)
            || !self.agent_turn_contexts().contains_key(&turn.turn_id)
        {
            return false;
        }
        if !self
            .agent_turn_ledger()
            .turn(&turn.turn_id)
            .is_some_and(|current| {
                current.state == AgentTurnState::Running
                    && current.agent_id == turn.agent_id
                    && current.pane_id == turn.pane_id
                    && current.conversation_id == turn.conversation_id
            })
            || !self
                .agent_shell_store()
                .get(&turn.pane_id)
                .is_some_and(|session| {
                    session.session_id == turn.conversation_id
                        && session.running_turn_id.as_deref() == Some(turn.turn_id.as_str())
                })
        {
            return false;
        }
        let Some(task) = self.runtime_agent_provider_task(&turn.turn_id) else {
            return false;
        };
        task.agent_id == turn.agent_id
            && task.pane_id == turn.pane_id
            && self
                .runtime_auto_sizing_dispatch_for_turn(turn, &task.model_profile)
                .is_ok_and(|dispatch| dispatch.is_none())
    }

    /// Existing correction policy/budget transition, entered only after the
    /// owning facade retained source and publication is eligible (or no group).
    fn queue_agent_failure_feedback_after_retention(
        &mut self,
        turn: &AgentTurnRecord,
        execution: &mut AgentTurnExecution,
        reason: &str,
    ) -> Result<super::completion::CompletionSettlementDisposition> {
        use super::completion::CompletionSettlementDisposition;
        self.settle_unstarted_action_siblings(turn, execution)?;
        if self.agent_turn_is_human_paused(&turn.turn_id)
            || !self.completion_group_publication_ready(&turn.turn_id)
        {
            return Ok(CompletionSettlementDisposition::Declined);
        }
        if !self.execution_can_feed_failure_to_model(&turn.turn_id, execution) {
            return Ok(CompletionSettlementDisposition::Declined);
        }
        let existing_pending = self.agent_provider_task_is_pending(&turn.turn_id);
        if existing_pending {
            self.ensure_completion_required_gates_ready(&turn.turn_id)?;
            self.ensure_completion_admission_open()?;
            if !self.failure_feedback_pending_destination_is_current(turn) {
                return Err(MezError::invalid_state(
                    "existing failure feedback provider destination is not current ordinary work",
                ));
            }
        }
        let attempt_limit = self.agent_action_failure_retry_limit();
        let attempt_keys = runtime_failure_feedback_attempt_keys(&turn.turn_id, execution);
        let unbounded_apply_patch_recovery =
            runtime_execution_uses_unbounded_apply_patch_recovery(execution);
        let mut attempts_after_update = Vec::with_capacity(attempt_keys.len());
        let mut any_budget_remaining = unbounded_apply_patch_recovery;
        for attempt_key in &attempt_keys {
            let attempts = self
                .agent
                .agent_turn_failure_feedback_attempts
                .entry(attempt_key.clone())
                .or_insert(0);
            if unbounded_apply_patch_recovery {
                *attempts += 1;
            } else if *attempts < attempt_limit {
                *attempts += 1;
                any_budget_remaining = true;
            }
            attempts_after_update.push(*attempts);
        }
        let exhausted = !unbounded_apply_patch_recovery && !any_budget_remaining;
        let attempt = attempts_after_update.into_iter().max().unwrap_or(0);
        if exhausted {
            let trace = self.append_agent_trace_turn_event(
                &turn.pane_id,
                &turn.turn_id,
                "failure feedback exhausted; ending turn as failed",
            );
            self.note_completion_optional_error(&turn.turn_id, trace);
            return Ok(CompletionSettlementDisposition::Declined);
        }
        let settled_results = execution
            .action_results
            .iter()
            .filter(|result| result.is_terminal())
            .cloned()
            .collect::<Vec<_>>();
        self.commit_settled_action_results_context(&turn.turn_id, &settled_results)?;
        if self.completion_owns_transcript_policy(&turn.turn_id) {
            self.retain_completion_group_transcript(&turn.turn_id)?;
        }
        execution.final_turn = false;
        execution.terminal_state = AgentTurnState::Running;
        if existing_pending {
            let destination = self
                .ensure_completion_required_gates_ready(&turn.turn_id)
                .and_then(|()| self.ensure_completion_admission_open())
                .and_then(|()| {
                    if self.failure_feedback_pending_destination_is_current(turn) {
                        Ok(())
                    } else {
                        Err(MezError::invalid_state(
                            "committed failure feedback lost its existing provider destination",
                        ))
                    }
                });
            if let Err(error) = destination {
                return Err(self.retain_settled_results_after_application_error(
                    &turn.turn_id,
                    execution,
                    &settled_results,
                    error,
                ));
            }
            // The existing turn-keyed intent will read the newly committed
            // context at actual claim. No insertion, queued trace or ACK here.
            return Ok(CompletionSettlementDisposition::Retained);
        }
        if !self.queue_completion_policy_feedback_task(turn.turn_id.clone()) {
            self.ensure_completion_required_gates_ready(&turn.turn_id)?;
            self.ensure_completion_admission_open()?;
            return Err(MezError::invalid_state(
                "failure feedback provider insertion was not accepted",
            ));
        }
        let feedback_status_line = runtime_failure_feedback_status_line(
            execution,
            attempt,
            attempt_limit,
            unbounded_apply_patch_recovery,
        );
        let status =
            self.append_agent_status_text_to_terminal_buffer(&turn.pane_id, &feedback_status_line);
        self.note_completion_optional_error(&turn.turn_id, status);
        let trace = self.append_agent_trace_turn_event(
            &turn.pane_id,
            &turn.turn_id,
            &format!(
                "provider_task queued reason=action_failure_feedback source={}",
                reason
            ),
        );
        self.note_completion_optional_error(&turn.turn_id, trace);
        Ok(CompletionSettlementDisposition::Queued)
    }

    /// Returns true when a failed execution can be retried by the model.
    ///
    /// Most failed executions must be fully settled before feedback is safe.
    /// A common exception is a sequential shell-backed batch: the first file
    /// action may fail before execution while later shell-backed siblings are
    /// still only pending dispatch. Those inactive siblings have not reached
    /// the pane and should not block bounded self-correction.
    ///
    /// # Parameters
    /// - `turn_id`: The owning turn id used to inspect active shell work.
    /// - `execution`: The failed execution being evaluated.
    pub(in crate::runtime::agent) fn execution_can_feed_failure_to_model(
        &self,
        turn_id: &str,
        execution: &AgentTurnExecution,
    ) -> bool {
        if runtime_execution_can_feed_failure_to_model(execution) {
            return true;
        }
        if execution.terminal_state != AgentTurnState::Failed {
            return false;
        }
        if !execution
            .action_results
            .iter()
            .any(runtime_action_result_is_feedback_candidate)
        {
            return false;
        }
        execution.action_results.iter().all(|result| {
            if result.is_error {
                return runtime_action_result_is_feedback_candidate(result)
                    || runtime_action_result_is_abandoned_unstarted(result);
            }
            if matches!(result.status, ActionStatus::Succeeded) {
                return true;
            }
            self.action_result_is_inactive_pending_shell_sibling(turn_id, result)
                || Self::action_result_is_inactive_unstarted_local_sibling(result)
        })
    }

    /// Returns true for a synchronous local sibling that its executor never
    /// started.
    ///
    /// Read-only agent/MCP discovery executors settle synchronously and only
    /// skip while the execution is not Running after an earlier failure. A
    /// surviving `Running` placeholder for one of those types therefore has no
    /// external work in flight and may be abandoned so the bounded
    /// failed-action correction can run. Memory, issue and validated-config
    /// families remain outside this assumption until their owner proves no
    /// generation-owned work started.
    fn action_result_is_inactive_unstarted_local_sibling(result: &ActionResult) -> bool {
        result.status == ActionStatus::Running
            && !result.is_error
            && runtime_action_type_is_local_unstarted_sibling(result.action_type)
    }

    /// Settles planned siblings whose executors never started.
    ///
    /// Executor families refuse to begin after an earlier family failed, and
    /// shell dispatch itself refuses to start while the execution is already
    /// failed, so a read-only discovery or shell-backed placeholder can remain
    /// `Running` without any work, event, owner or side effect. Replace only
    /// those unstarted placeholders with one truthful terminal abandonment
    /// result and commit them to canonical chronology independently of whether
    /// bounded correction is admitted or has budget left, so abandoned actions
    /// in an otherwise settled group carry a complete disposition instead of
    /// leaving the provider tool-result group permanently incomplete. Shell
    /// siblings are admitted only through the same owner checks that already
    /// prove no pane shell transaction, native dispatch owner or pre-shell hook
    /// owns them; active external, subagent, approval, cancellation and
    /// persistence ownership is untouched.
    pub(crate) fn settle_unstarted_action_siblings(
        &mut self,
        turn: &AgentTurnRecord,
        execution: &mut AgentTurnExecution,
    ) -> Result<usize> {
        self.settle_unstarted_siblings(turn, execution, true)
    }

    /// External settlement must preserve deferred shell redispatch.
    pub(super) fn settle_unstarted_discovery_siblings(
        &mut self,
        turn: &AgentTurnRecord,
        execution: &mut AgentTurnExecution,
    ) -> Result<usize> {
        self.settle_unstarted_siblings(turn, execution, false)
    }

    fn settle_unstarted_siblings(
        &mut self,
        turn: &AgentTurnRecord,
        execution: &mut AgentTurnExecution,
        include_shell: bool,
    ) -> Result<usize> {
        if execution.terminal_state != AgentTurnState::Failed
            || !execution
                .action_results
                .iter()
                .any(runtime_action_result_is_feedback_candidate)
        {
            return Ok(0);
        }
        let unstarted = execution
            .action_results
            .iter()
            .map(|result| {
                runtime_action_type_is_local_unstarted_sibling(result.action_type)
                    || (include_shell
                        && self
                            .action_result_is_inactive_pending_shell_sibling(&turn.turn_id, result))
            })
            .collect::<Vec<_>>();
        let mut abandoned = Vec::new();
        for (index, result) in execution.action_results.iter().enumerate() {
            if result.status != ActionStatus::Running || result.is_error || !unstarted[index] {
                continue;
            }
            abandoned.push((index, Self::unstarted_sibling_result(result)));
        }
        if abandoned.is_empty() {
            return Ok(0);
        }
        let count = abandoned.len();
        let committed = abandoned
            .iter()
            .map(|(_, result)| result.clone())
            .collect::<Vec<_>>();
        // Commit before mutating the live execution: a failed commit leaves the
        // original Running placeholders intact for retention or a later
        // deduplicated retry, with no effect replay implied.
        self.commit_settled_action_results_context(&turn.turn_id, &committed)?;
        for (index, result) in abandoned {
            execution.action_results[index] = result;
        }
        Ok(count)
    }

    /// Settle slots skipped by a blocked search batch before releasing its
    /// existing external owners. A retained family owner forbids abandonment.
    pub(super) fn settle_failed_search_skipped_slots(
        &mut self,
        turn: &AgentTurnRecord,
        execution: &mut AgentTurnExecution,
    ) -> Result<Vec<ActionResult>> {
        if !Self::network_batch_has_search(execution) {
            return Ok(Vec::new());
        }
        let id = &turn.turn_id;
        let original_suffix_parked = self.retained_search_suffix_matches(execution)?;
        // A pending pane prompt masks failure after the original local phase
        // has returned, even though the parked source has transferred. Only
        // the exact prompt or the still-parked original source qualifies.
        if execution.terminal_state != AgentTurnState::Failed
            && !(execution.terminal_state == AgentTurnState::Blocked
                && execution
                    .action_results
                    .iter()
                    .any(|slot| slot.is_terminal() && slot.is_error)
                && (original_suffix_parked
                    || execution.action_results.iter().any(|slot| {
                        slot.status == ActionStatus::Blocked
                            && self.has_original_pending_search_pane_prompt(turn, execution, slot)
                    })))
        {
            return Ok(Vec::new());
        }
        let persistence_owned = self.agent.pending_agent_provider_persistence.contains(id)
            || self.agent.persistence_custody.has_unwithdrawn_phase(id);
        let close_owned = self
            .agent
            .retained_metadata_continuations
            .get(id)
            .is_some_and(|source| {
                source.family == super::metadata_effects::RuntimeMetadataEffectFamily::CloseAgents
            });
        let skipped = execution
            .action_results
            .iter()
            .enumerate()
            .filter_map(|(index, slot)| {
                let unowned = match slot.action_type {
                    "memory_search" | "memory_store" | "issue_add" | "issue_update"
                    | "issue_query" | "issue_delete" => !persistence_owned,
                    "close_agent" => !close_owned,
                    // The matching source was captured before either phase.
                    "spawn_agent" => original_suffix_parked,
                    "config_change" => {
                        original_suffix_parked
                            && !persistence_owned
                            && !self.agent.retained_config_continuations.contains_key(id)
                    }
                    "shell_command" => {
                        original_suffix_parked
                            && self.action_result_is_inactive_pending_shell_sibling(id, slot)
                    }
                    _ => false,
                };
                (slot.status == ActionStatus::Running && !slot.is_error && unowned)
                    .then(|| (index, Self::unstarted_sibling_result(slot)))
            })
            .collect::<Vec<_>>();
        let results = skipped
            .iter()
            .map(|(_, result)| result.clone())
            .collect::<Vec<_>>();
        if !results.is_empty() {
            self.commit_settled_action_results_context(id, &results)?;
            for (index, result) in skipped {
                execution.action_results[index] = result;
            }
        }
        if !persistence_owned && !close_owned {
            self.retire_failed_search_suffix(execution)?;
        }
        Ok(results)
    }

    /// Construct a terminal disposition only after the calling owner proves
    /// this action cannot start. The batch can fail out of array order.
    pub(super) fn unstarted_sibling_result(result: &ActionResult) -> ActionResult {
        let message = "action was not started because another action in the same batch failed";
        let mut settled = result.clone();
        settled.status = ActionStatus::Cancelled;
        settled.is_error = true;
        settled.content = vec![mez_agent::ActionContentBlock::text(message)];
        settled.error = Some(mez_agent::ActionError {
            code: runtime_action_abandoned_not_started_code.to_string(),
            message: message.to_string(),
            data_json: Some(
                serde_json::json!({"state": "not_started", "automatic_replay": false}).to_string(),
            ),
        });
        settled.structured_content_json = Some(
            serde_json::json!({
                "state": "not_started",
                "code": runtime_action_abandoned_not_started_code,
                "automatic_replay": false
            })
            .to_string(),
        );
        settled
    }

    /// Returns true when a running shell-backed sibling has not reached the
    /// pane shell yet.
    ///
    /// A shell-backed action is only ever "unsent" when no owner retains any
    /// deferred work for it. Beyond a live pane shell transaction, native
    /// dispatch ownership and a pending pre-shell hook, this includes semantic
    /// `apply_patch` progress: a started patch batch and a retained generated
    /// follow-up phase both own work that outlives their live shell owner, so
    /// they must never be reclassified as never started even after the stored
    /// execution has already failed.
    ///
    /// # Parameters
    /// - `turn_id`: The owning turn id.
    /// - `result`: The action result being classified.
    pub(crate) fn action_result_is_inactive_pending_shell_sibling(
        &self,
        turn_id: &str,
        result: &ActionResult,
    ) -> bool {
        result.status == ActionStatus::Running
            && !result.is_error
            && runtime_action_type_is_shell_backed(result.action_type)
            && !self.shell_sibling_retains_deferred_work(turn_id, &result.action_id)
    }

    /// Returns true when any owner still retains deferred work for one
    /// shell-backed action identity.
    ///
    /// `apply_patch` is the case that matters most: its read phase can complete
    /// and release live native ownership while a generated write/read follow-up
    /// phase or a started semantic batch remains queued for the same action, so
    /// status and live-owner checks alone are not proof that nothing started.
    ///
    /// # Parameters
    /// - `turn_id`: The owning turn id.
    /// - `action_id`: The action identity being classified.
    fn shell_sibling_retains_deferred_work(&self, turn_id: &str, action_id: &str) -> bool {
        let identity = Self::apply_patch_batch_state_key(turn_id, action_id);
        self.agent
            .pending_apply_patch_phases
            .contains_key(&identity)
            || self.agent.apply_patch_batch_states.contains_key(&identity)
            || self.agent_action_has_running_shell_transaction(turn_id, action_id)
            || self.agent_action_has_native_owner(turn_id, action_id)
            || self.agent_action_has_pending_pre_shell_hook(turn_id, action_id)
    }

    /// Removes all request-recovery attempt counters owned by one turn.
    pub(crate) fn clear_agent_failure_feedback_attempts_for_turn(&mut self, turn_id: &str) {
        self.agent.message_pressure_decisions.remove(turn_id);
        let scoped_prefix = format!("{turn_id}:");
        self.agent
            .agent_turn_failure_feedback_attempts
            .retain(|key, _| key != turn_id && !key.starts_with(&scoped_prefix));
        self.agent
            .agent_turn_output_limit_recovery_attempts
            .remove(turn_id);
        self.agent.agent_turn_maap_repair_attempts.remove(turn_id);
        self.agent.agent_turn_interaction_kinds.remove(turn_id);
    }

    /// Atomically commits deterministic action results to active chronology.
    pub(crate) fn commit_settled_action_results_context(
        &mut self,
        turn_id: &str,
        results: &[ActionResult],
    ) -> Result<usize> {
        let made_progress_beyond_search = results.iter().any(|result| {
            if result.action_type != "web_search" {
                return result.is_terminal();
            }
            result.is_error
                && !matches!(
                    result.error.as_ref().map(|error| error.code.as_str()),
                    Some(
                        "network_action_no_progress"
                            | "search_profile_unavailable"
                            | "search_plan_stale"
                            | "search_approval_required"
                            | "policy_forbidden"
                    )
                )
        });
        if made_progress_beyond_search {
            self.mark_network_action_progress(turn_id);
        }
        let action_ownership = self
            .agent
            .agent_execution_groups_by_turn
            .get(turn_id)
            .cloned()
            .unwrap_or_default();
        let provider_tool_calls = self
            .agent
            .agent_provider_tool_calls_by_turn
            .get(turn_id)
            .cloned()
            .unwrap_or_default();
        let execution_groups = results
            .iter()
            .map(|result| action_ownership.get(&result.action_id).cloned())
            .collect::<Vec<_>>();
        let mut context = self
            .agent_turn_contexts()
            .get(turn_id)
            .cloned()
            .ok_or_else(|| MezError::invalid_state("runtime agent turn context is unavailable"))?;
        let mut committed = 0usize;
        let mut replay_before = execution_groups
            .iter()
            .flatten()
            .map(|group| {
                (
                    group.clone(),
                    context.replay_execution_append_owner(group).cloned(),
                )
            })
            .collect::<BTreeMap<_, _>>();
        let mut touched_groups = Vec::new();
        let mut stall_progress = Vec::new();
        for (result, execution_group) in results.iter().zip(execution_groups) {
            if let Some(group) = execution_group.as_ref()
                && !touched_groups.contains(group)
            {
                touched_groups.push(group.clone());
            }
            let added = match execution_group.as_ref() {
                Some(group) => context.commit_settled_action_results_in_group(
                    std::slice::from_ref(result),
                    group.clone(),
                ),
                None => context.commit_settled_action_results(std::slice::from_ref(result)),
            }
            .map_err(|error| MezError::invalid_state(error.to_string()))?;
            committed = committed.saturating_add(added);
            if added != 0 {
                stall_progress.push(result);
            }
            if let Some(content) = mez_agent::mcp_server_search_result_for_action_result(result) {
                let label = format!(
                    "{}{}",
                    mez_agent::MCP_SERVER_SEARCH_RESULT_CONTEXT_LABEL_PREFIX,
                    result.action_id
                );
                if !context.chronology().iter().any(|event| {
                    event.block().source == ContextSourceKind::McpServerSearchResult
                        && event.block().label == label
                        && event.block().content == content
                }) {
                    context
                        .append_reference_event(
                            ContextSourceKind::McpServerSearchResult,
                            label,
                            content,
                        )
                        .map_err(|error| MezError::invalid_state(error.to_string()))?;
                }
            }
            if let (Some(group), Some((server_id, content))) = (
                execution_group.as_ref(),
                mez_agent::mcp_retrieved_manifest_for_action_result(result, &context),
            ) {
                let label = format!(
                    "{}{}",
                    mez_agent::MCP_RETRIEVED_MANIFEST_CONTEXT_LABEL_PREFIX,
                    server_id
                );
                if !context.chronology().iter().any(|event| {
                    event.block().source == ContextSourceKind::McpRetrievedManifest
                        && event.block().label == label
                        && event.block().content == content
                }) {
                    context
                        .append_evidence_event(
                            ContextSourceKind::McpRetrievedManifest,
                            label,
                            content,
                            group.clone(),
                            None,
                            true,
                        )
                        .map_err(|error| MezError::invalid_state(error.to_string()))?;
                }
            }
        }
        for group in &touched_groups {
            let Some(tool_calls) = provider_tool_calls.get(group) else {
                continue;
            };
            let owned_action_ids = action_ownership
                .iter()
                .filter(|(_, owner)| *owner == group)
                .map(|(action_id, _)| action_id.clone())
                .collect::<Vec<_>>();
            append_provider_tool_results_in_group(
                &mut context,
                group,
                &owned_action_ids,
                tool_calls,
            )?;
        }
        let replay_changes = touched_groups
            .into_iter()
            .map(|group| {
                let before = replay_before.remove(&group).flatten();
                let after = context.replay_execution_append_owner(&group).cloned();
                (group, before, after)
            })
            .collect::<Vec<_>>();
        for (group, before, after) in &replay_changes {
            if before != after {
                self.ensure_replay_execution_append_source(turn_id, group, before.as_ref())?;
            }
        }
        for (group, before, after) in replay_changes {
            self.record_replay_execution_append(turn_id, &group, before, after)?;
        }
        self.agent_turn_contexts_mut()
            .insert(turn_id.to_string(), context);
        self.record_request_stall_progress(turn_id, &stall_progress);
        Ok(committed)
    }

    /// Commits one deterministic action result if it is not already recorded.
    pub(crate) fn append_action_result_context_if_absent(
        &mut self,
        turn_id: &str,
        result: &ActionResult,
    ) -> Result<()> {
        self.commit_settled_action_results_context(turn_id, std::slice::from_ref(result))?;
        Ok(())
    }
}

/// Runs the runtime agent execution failure error operation for this subsystem.
///
/// The function keeps parsing, state changes, and error propagation in
/// the owning module so callers receive typed results instead of relying
/// on duplicated control-flow logic.
pub(super) fn runtime_agent_execution_failure_error(execution: &AgentTurnExecution) -> MezError {
    let failure = mez_agent::outcome::classify_agent_execution_failure(execution);
    let failure_json = runtime_agent_execution_failure_json(execution, &failure);
    let kind = match failure.kind() {
        mez_agent::outcome::AgentExecutionFailureKind::InvalidState => {
            crate::error::MezErrorKind::InvalidState
        }
        mez_agent::outcome::AgentExecutionFailureKind::InvalidArguments => {
            crate::error::MezErrorKind::InvalidArgs
        }
    };
    let mut error =
        MezError::new(kind, failure.message()).with_provider_failure_json(failure_json.to_string());
    if !execution.response.raw_text.trim().is_empty() {
        error = error.with_provider_raw_text(execution.response.raw_text.clone());
    }
    error
}

/// Runs the runtime agent execution failure json operation for this subsystem.
///
/// The function keeps parsing, state changes, and error propagation in
/// the owning module so callers receive typed results instead of relying
/// on duplicated control-flow logic.
pub(super) fn runtime_agent_execution_failure_json(
    execution: &AgentTurnExecution,
    failure: &mez_agent::outcome::AgentExecutionFailure,
) -> serde_json::Value {
    let kind = match failure.kind() {
        mez_agent::outcome::AgentExecutionFailureKind::InvalidState => {
            crate::error::MezErrorKind::InvalidState
        }
        mez_agent::outcome::AgentExecutionFailureKind::InvalidArguments => {
            crate::error::MezErrorKind::InvalidArgs
        }
    };
    let mut value = serde_json::json!({
        "type": "agent_turn_execution_failure",
        "stage": failure.stage(),
        "terminal_state": runtime_agent_turn_state_name(execution.terminal_state),
        "error": {
            "kind": runtime_mezzanine_error_code(kind),
            "message": runtime_provider_audit_error_message(failure.message())
        },
        "response": {
            "raw_text_bytes": execution.response.raw_text.len(),
            "action_batch_present": execution.response.action_batch.is_some(),
            "action_count": execution
                .response
                .action_batch
                .as_ref()
                .map(|batch| batch.actions.len())
                .unwrap_or(0)
        },
        "action_results": {
            "count": execution.action_results.len(),
            "error_count": execution
                .action_results
                .iter()
                .filter(|result| result.is_error)
                .count()
        },
        "action_feedback": {
            "admission": runtime_action_feedback_admission_reason(execution),
            "candidate_count": execution
                .action_results
                .iter()
                .filter(|result| runtime_action_result_is_feedback_candidate(result))
                .count(),
            "abandoned_unstarted_count": execution
                .action_results
                .iter()
                .filter(|result| runtime_action_result_is_abandoned_unstarted(result))
                .count()
        }
    });
    if let Some(stop) = execution.request.messages.provider_safety_stop() {
        value["provider_safety_stop"] = serde_json::json!(stop.as_str());
    }
    if let Some(action) = failure.action() {
        value["action"] = serde_json::json!({
            "action_id": action.action_id(),
            "action_type": action.action_type(),
            "status": action.status(),
            "error_code": action.error_code(),
            "error_message": action.error_message()
        });
    }
    value
}

/// Returns the validated product action plans supplied to neutral lower-crate
/// presentation and policy decisions.
fn runtime_agent_action_plans(
    action: &AgentAction,
) -> (
    Option<mez_agent::LocalActionPlan>,
    Option<mez_agent::NetworkActionPlan>,
) {
    (
        if matches!(action.payload, AgentActionPayload::ApplyPatch { .. }) {
            None
        } else {
            local_action_plan(action).ok().flatten()
        },
        network_action_plan(action),
    )
}

/// Returns a command string safe for model context, transcripts, and status
/// payloads. Raw shell commands remain visible, while runtime-generated
/// semantic commands are represented by their compact policy command so inline
/// file contents are not retained or replayed.
pub(super) fn runtime_agent_context_command(action: &AgentAction, command: &str) -> String {
    if matches!(action.payload, AgentActionPayload::ShellCommand { .. }) {
        return command.to_string();
    }
    mez_agent::local_action_policy(action)
        .ok()
        .flatten()
        .map(|plan| plan.policy_command)
        .unwrap_or_else(|| runtime_agent_terminal_preview(command))
}

/// Converts compact internal transition labels into readable diagnostic text.
///
/// Debug and trace output still needs to be precise enough for state-machine
/// diagnosis, but it should read as an operator-facing sentence fragment rather
/// than as raw key/value telemetry.
pub(super) fn runtime_humanize_agent_diagnostic(value: &str) -> String {
    value
        .trim()
        .replace('_', " ")
        .replace(" reason=", ", reason: ")
        .replace(" provider=", ", provider: ")
        .replace(" model=", ", model: ")
        .replace(" context_blocks=", ", context blocks: ")
        .replace(" terminal_state=", ", terminal state: ")
        .replace(" pending_shell_dispatch=", ", pending shell dispatch: ")
        .replace(
            " ready_for_provider_continuation=",
            ", ready for provider continuation: ",
        )
        .replace("=", ": ")
}

/// Runs the runtime agent pending approval log line operation for this subsystem.
///
/// The function keeps parsing, state changes, and error propagation in
/// the owning module so callers receive typed results instead of relying
/// on duplicated control-flow logic.
pub(super) fn runtime_agent_pending_approval_log_line(approval: &BlockedApprovalRequest) -> String {
    format!(
        "agent approval {} pending: {} {} (browse with /show-approvals; approve in this pane with /approve {})",
        approval.id,
        approval.action_kind,
        runtime_agent_terminal_preview(&approval.action_summary),
        approval.id
    )
}

/// Runs the runtime agent shell summary operation for this subsystem.
///
/// The function keeps parsing, state changes, and error propagation in
/// the owning module so callers receive typed results instead of relying
/// on duplicated control-flow logic.
pub(super) fn runtime_agent_action_summary(action: &AgentAction) -> Option<String> {
    if matches!(action.payload, AgentActionPayload::ApplyPatch { .. }) {
        return mez_agent::local_action_summary(action).ok().flatten();
    }
    let (local_plan, network_plan) = runtime_agent_action_plans(action);
    action_summary(
        action,
        ActionPresentationInput {
            local_plan: local_plan.as_ref(),
            network_plan: network_plan.as_ref(),
            show_runtime_target: false,
        },
    )
}

/// Runs the runtime agent shell status operation for this subsystem.
///
/// The function keeps parsing, state changes, and error propagation in
/// the owning module so callers receive typed results instead of relying
/// on duplicated control-flow logic.
pub(super) fn runtime_agent_shell_status(action: &AgentAction, fallback: &str) -> String {
    format!(
        "agent: {}",
        runtime_agent_action_summary(action).unwrap_or_else(|| fallback.to_string())
    )
}

/// Builds the terminal footer that replaces the live working timer.
pub(super) fn runtime_agent_finished_footer_line(
    state: AgentTurnState,
    display_duration_started_at_unix_seconds: u64,
) -> Option<String> {
    let elapsed = runtime_agent_turn_duration_display(
        current_unix_seconds().saturating_sub(display_duration_started_at_unix_seconds),
    );
    match state {
        AgentTurnState::Completed => Some(format!("Worked for {elapsed}")),
        AgentTurnState::Failed => Some(format!("Failed after {elapsed}")),
        AgentTurnState::Interrupted => Some(format!("Stopped after {elapsed}")),
        AgentTurnState::Queued | AgentTurnState::Running | AgentTurnState::Blocked => None,
    }
}

/// Builds a concise visible outcome. Typed filesystem facts are summarized
/// directly without shell lowering; other actions retain their existing plans.
/// Returns no line for actions without a visible outcome and grants no authority.
pub(super) fn runtime_agent_action_outcome_line(
    action: &AgentAction,
    result: &ActionResult,
    show_shell_details: bool,
) -> Option<(bool, String)> {
    // Filesystem-native results already carry validated semantic facts. Do not
    // lower a shell adapter merely to summarize their presentation.
    if matches!(action.payload, AgentActionPayload::ApplyPatch { .. })
        && let Some(metadata) = result.structured_content_json.as_deref()
        && let Ok(value) = serde_json::from_str::<serde_json::Value>(metadata)
        && value.get("enforcement").and_then(serde_json::Value::as_str)
            == Some(
                mez_agent::native_action::NativeFilesystemEnforcement::RuntimeCapabilities.as_str(),
            )
    {
        let certainty = value
            .get("effect_certainty")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("unknown");
        let count = value
            .get("confirmed_endpoints")
            .and_then(serde_json::Value::as_array)
            .map_or(0, Vec::len);
        if certainty == "unexecuted" && result.status == ActionStatus::Failed {
            // Existing patch correction/terminal diagnostics own this failure
            // row. No confirmed effect or unknown completion is hidden.
            return None;
        }
        let directories = value
            .get("confirmed_endpoints")
            .and_then(serde_json::Value::as_array)
            .map_or(0, |endpoints| {
                endpoints
                    .iter()
                    .filter(|endpoint| {
                        endpoint.get("kind").and_then(serde_json::Value::as_str)
                            == Some("directory_created")
                    })
                    .count()
            });
        let count = count.saturating_sub(directories);
        let mut line = format!("native patch: {certainty}; {count} confirmed file endpoint(s)");
        if directories > 0 {
            line.push_str(&format!("; {directories} directory effect(s)"));
        }
        if let Some(error) = &result.error {
            line.push_str(&format!(
                "; {}",
                runtime_agent_terminal_preview(&error.message)
            ));
        }
        return Some((result.is_error, line));
    }
    let (local_plan, network_plan) = runtime_agent_action_plans(action);
    action_outcome_line(
        action,
        result,
        ActionPresentationInput {
            local_plan: local_plan.as_ref(),
            network_plan: network_plan.as_ref(),
            show_runtime_target: show_shell_details,
        },
    )
    .map(|outcome| (outcome.is_error, outcome.line))
}

/// Emits provider-native result continuity for one actual original group only
/// after all its canonical actions settle. Reusable for moved failed context;
/// metadata comes from the admitted group, never a replacement pane/provider.
pub(in crate::runtime::agent) fn append_provider_tool_results_in_group(
    context: &mut mez_agent::AgentContext,
    group: &mez_agent::ContextExecutionGroupId,
    owned_action_ids: &[String],
    tool_calls: &[(mez_agent::ProviderContinuityOwner, String)],
) -> Result<()> {
    let all_actions_settled = owned_action_ids.iter().all(|action_id| {
        context.chronology().iter().any(|event| {
            event.execution_group_id() == Some(group)
                && event.block().source == ContextSourceKind::ActionResult
                && event.block().label == format!("action result {action_id}")
        })
    });
    if !all_actions_settled {
        return Ok(());
    }
    let tool_result_content = context
        .chronology()
        .iter()
        .filter(|event| {
            event.execution_group_id() == Some(group)
                && event.block().source == ContextSourceKind::ActionResult
        })
        .map(|event| event.block().content.as_str())
        .collect::<Vec<_>>()
        .join("\n\n");
    for (provider_owner, tool_call_id) in tool_calls {
        let event = provider_tool_result_event(provider_owner, tool_call_id, &tool_result_content)?;
        let content = event.to_transcript_content();
        if context
            .blocks()
            .iter()
            .any(|block| block.content == content)
        {
            continue;
        }
        context
            .append_evidence_event(
                ContextSourceKind::TranscriptTool,
                format!("provider tool result {tool_call_id}"),
                content,
                group.clone(),
                Some(provider_owner.clone()),
                true,
            )
            .map_err(|error| MezError::invalid_state(error.to_string()))?;
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{
        RuntimeTerminalActionObservations, provider_tool_result_event,
        runtime_agent_pending_approval_log_line,
    };
    use mez_agent::{
        ActionContentBlock, ActionError, ActionResult, ActionStatus, AgentContext, ContextBlock,
        ContextExecutionGroupId, ProviderApiCompatibility, ProviderContinuityOwner,
        ProviderTranscriptEvent,
        permissions::{BlockedApprovalRequest, BlockedApprovalState},
    };

    /// Verifies settled tool results use the native event shape selected by
    /// the exact owner's API and unsupported API families fail closed.
    #[test]
    fn provider_tool_result_shape_follows_owner_api() {
        let openai = ProviderContinuityOwner::new(
            ProviderApiCompatibility::OpenAiResponses,
            "configured-openai",
        )
        .unwrap();
        let deepseek = ProviderContinuityOwner::new(
            ProviderApiCompatibility::DeepSeekChatCompletions,
            "configured-deepseek",
        )
        .unwrap();
        let chat = ProviderContinuityOwner::new(
            ProviderApiCompatibility::OpenAiChatCompletions,
            "configured-chat",
        )
        .unwrap();

        assert_eq!(
            provider_tool_result_event(&openai, "call-openai", "openai result").unwrap(),
            ProviderTranscriptEvent::OpenAiFunctionCallOutput {
                call_id: "call-openai".to_string(),
                output: "openai result".to_string(),
            }
        );
        assert_eq!(
            provider_tool_result_event(&deepseek, "call-deepseek", "deepseek result").unwrap(),
            ProviderTranscriptEvent::DeepSeekToolResult {
                tool_call_id: "call-deepseek".to_string(),
                content: "deepseek result".to_string(),
            }
        );
        assert_eq!(
            provider_tool_result_event(&chat, "call-chat", "chat result").unwrap(),
            ProviderTranscriptEvent::OpenAiChatCompletionsToolResult {
                provider_id: "configured-chat".to_string(),
                tool_call_id: "call-chat".to_string(),
                content: "chat result".to_string(),
            }
        );
    }

    /// A native result carrying multiple escaped canonical observations must
    /// be encodable as one exact execution block before entering chronology.
    #[test]
    fn native_tool_result_aggregate_is_durably_encodable() {
        let owner = ProviderContinuityOwner::new(
            ProviderApiCompatibility::DeepSeekChatCompletions,
            "deepseek",
        )
        .unwrap();
        let content = format!(
            "{}\n\n{}",
            "a".repeat(9 * 1024 * 1024),
            "\\\0".repeat(2 * 1024 * 1024)
        );
        let event = provider_tool_result_event(&owner, "call-large", &content).unwrap();
        let encoded = event.to_transcript_content();
        assert!(
            mez_agent::TranscriptContextEvent::execution_block_with_metadata(
                mez_agent::ContextSourceKind::TranscriptTool,
                "provider tool result call-large",
                encoded,
                ContextExecutionGroupId::new("native-large-group").unwrap(),
                1,
                Some(owner),
            )
            .is_some(),
            "native result envelope must fit the exact durable block contract"
        );
    }

    /// Verifies pending approval output preserves actionable identifiers while
    /// advertising both the session-wide browser and pane-local command.
    #[test]
    fn pending_approval_log_points_to_show_approvals() {
        let approval = BlockedApprovalRequest {
            id: "approval-1".to_string(),
            requesting_agent_id: "agent-1".to_string(),
            pane_id: "%1".to_string(),
            parent_agent_chain: vec!["agent-1".to_string()],
            action_kind: "shell_command".to_string(),
            action_summary: "cargo test".to_string(),
            declared_effects: Vec::new(),
            matched_rules: Vec::new(),
            read_scopes: vec![".".to_string()],
            write_scopes: Vec::new(),
            cooperation_mode: None,
            created_at_unix_seconds: None,
            decided_at_unix_seconds: None,
            decided_by_client_id: None,
            state: BlockedApprovalState::Pending,
            decision: None,
            redirect_instruction: None,
        };

        let line = runtime_agent_pending_approval_log_line(&approval);

        assert!(line.contains("approval-1"), "{line}");
        assert!(line.contains("shell_command cargo test"), "{line}");
        assert!(line.contains("/show-approvals"), "{line}");
        assert!(line.contains("/approve approval-1"), "{line}");
    }

    /// Builds one action result at the supplied actor-visible lifecycle state.
    fn result(action_id: &str, action_type: &'static str, status: ActionStatus) -> ActionResult {
        ActionResult {
            protocol: "maap/1".to_string(),
            turn_id: "turn-1".to_string(),
            agent_id: "agent-1".to_string(),
            action_id: action_id.to_string(),
            action_type,
            status,
            content: vec![ActionContentBlock::text(format!("{action_id} settled"))],
            structured_content_json: None,
            permission_evaluation: None,
            is_error: status == ActionStatus::Failed,
            error: (status == ActionStatus::Failed).then(|| ActionError {
                code: "test_failure".to_string(),
                message: "failed".to_string(),
                data_json: None,
            }),
        }
    }

    /// Verifies heterogeneous terminal transitions observed across actor
    /// boundaries commit once in observation order, even when that order is the
    /// reverse of action-array and executor-family order.
    #[test]
    fn terminal_action_observations_preserve_cross_boundary_settlement_order() {
        let mut observations = RuntimeTerminalActionObservations::default();
        observations.observe_results(&[
            result("skill-1", "use_skill", ActionStatus::Running),
            result("message-1", "send_message", ActionStatus::Succeeded),
            result("config-1", "config_change", ActionStatus::Running),
        ]);
        observations.observe_results(&[
            result("skill-1", "use_skill", ActionStatus::Succeeded),
            result("message-1", "send_message", ActionStatus::Succeeded),
            result("config-1", "config_change", ActionStatus::Running),
        ]);
        observations.observe_results(&[
            result("skill-1", "use_skill", ActionStatus::Succeeded),
            result("message-1", "send_message", ActionStatus::Succeeded),
            result("config-1", "config_change", ActionStatus::Failed),
        ]);
        observations.observe_results(&[
            result("skill-1", "use_skill", ActionStatus::Succeeded),
            result("message-1", "send_message", ActionStatus::Succeeded),
            result("config-1", "config_change", ActionStatus::Failed),
        ]);

        assert_eq!(
            observations
                .results()
                .iter()
                .map(|result| result.action_id.as_str())
                .collect::<Vec<_>>(),
            ["message-1", "skill-1", "config-1"]
        );
        let group = ContextExecutionGroupId::new("provider-execution-1").unwrap();
        let mut context = AgentContext::new_durable(vec![ContextBlock::user_event(
            "user prompt",
            "run heterogeneous actions",
        )])
        .unwrap();
        context
            .append_assistant_event(
                "assistant heterogeneous action request",
                "dispatch message, skill, and config actions",
                group.clone(),
            )
            .unwrap();
        assert_eq!(
            context
                .commit_settled_action_results_in_group(observations.results(), group)
                .unwrap(),
            3
        );
        assert_eq!(
            context
                .chronology()
                .iter()
                .skip(2)
                .map(|event| event.block().label.as_str())
                .collect::<Vec<_>>(),
            [
                "action result message-1",
                "action result skill-1",
                "action result config-1",
            ]
        );
    }
}
