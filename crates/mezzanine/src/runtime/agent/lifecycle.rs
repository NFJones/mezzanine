//! Runtime agent turn lifecycle and scheduler-drain helpers.
//!
//! This module owns service methods for starting turns, finishing turns,
//! draining ready scheduler work, and cleaning up turns when panes or parent
//! subagent trees close. Provider execution, action dispatch, and presentation
//! remain in their narrower runtime-agent modules.

use super::CompletionScope;
use super::{
    AgentShellSession, AgentShellVisibility, AgentTurnRecord, AgentTurnState, EventKind, MezError,
    Result, RuntimeSessionService, TaskState, current_unix_millis, json_escape,
    runtime_agent_finished_footer_line, runtime_agent_pane_id, runtime_agent_turn_state_name,
    runtime_pane_by_id, runtime_unrecovered_failure_reason,
};
use crate::runtime::{PaneCloseLifecycleOrigin, RuntimeLifecycleState};

/// Product-owned pane terminal cause, independent of display diagnostic text.
#[derive(Clone, Copy, PartialEq, Eq)]
enum PaneShutdownCause {
    /// Explicit close, supervisor teardown or unavailable-pane cleanup.
    Requested,
    /// A current pane primary process exited without a prior close request.
    UnexpectedProcessExit,
}

impl RuntimeSessionService {
    /// Runs the start agent turn operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    #[cfg(test)]
    pub fn start_agent_turn(&mut self, turn: AgentTurnRecord) -> Result<AgentShellSession> {
        self.require_live()?;
        runtime_pane_by_id(&self.session, &turn.pane_id)?;
        self.agent_shell_store_mut()
            .ensure_session(turn.pane_id.as_str())?;
        if self
            .agent_shell_store()
            .get(turn.pane_id.as_str())
            .and_then(|session| session.running_turn_id.as_deref())
            .is_some()
        {
            return Err(MezError::conflict(
                "agent shell session already has a running turn",
            ));
        }

        self.agent_turn_ledger_mut().start_turn(turn.clone())?;
        self.snapshot_agent_native_shell_timeout_for_turn(&turn.turn_id);
        self.reconcile_active_turn_sleep_inhibition();
        self.integration
            .runtime_metrics_mut()
            .record_agent_turn_started();
        self.agent_shell_store_mut()
            .start_turn(turn.pane_id.as_str(), turn.turn_id.clone())?;
        self.append_agent_trace_turn_transition(
            &turn,
            turn.state,
            AgentTurnState::Running,
            "runtime_start_agent_turn",
        )?;
        self.checkpoint_agent_session_metadata()?;
        self.agent_shell_store()
            .get(turn.pane_id.as_str())
            .cloned()
            .ok_or_else(|| MezError::invalid_state("started agent shell session was not retained"))
    }

    /// Updates agent prompt display lines only while the pane still exists.
    ///
    /// Terminal subagent completion can close the child pane as part of final
    /// cleanup after the parent receives a task result. Late presentation
    /// updates for that child are no longer meaningful and must not turn a
    /// successful terminal cleanup path into a `pane not found` failure.
    pub(crate) fn set_agent_prompt_display_lines_if_pane_present(
        &mut self,
        pane_id: &str,
        display_lines: Vec<String>,
    ) -> Result<()> {
        if self.find_pane_descriptor(pane_id).is_none() {
            return Ok(());
        }
        self.set_agent_prompt_display_lines(pane_id, display_lines)
    }

    /// Runs the finish agent turn operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    pub fn finish_agent_turn(
        &mut self,
        pane_id: &str,
        turn_id: &str,
        state: AgentTurnState,
    ) -> Result<AgentShellSession> {
        self.require_live()?;
        self.finish_agent_turn_at_admission(
            pane_id,
            turn_id,
            state,
            PaneCloseLifecycleOrigin::Ordinary,
        )
    }

    /// Finishes one already-owned turn while its exact pane generation settles.
    ///
    /// Pane shutdown and unexpected process exit select the turn they fail from
    /// the ledger for a pane they still own, so those paths must keep settling
    /// it while the lifecycle is stopping. They use settlement admission; public
    /// turn finishing keeps the strict live gate. Every obligation of the shared
    /// body still runs unchanged, so the turn is failed, its subagent and
    /// steering obligations settle, and nothing is marked complete without them.
    fn finish_agent_turn_for_pane_settlement(
        &mut self,
        pane_id: &str,
        turn_id: &str,
        state: AgentTurnState,
        origin: PaneCloseLifecycleOrigin,
    ) -> Result<AgentShellSession> {
        self.require_pane_settlement_admissible()?;
        self.finish_agent_turn_at_admission(pane_id, turn_id, state, origin)
    }

    /// Runs the shared turn-finishing body after its caller chose admission.
    fn finish_agent_turn_at_admission(
        &mut self,
        pane_id: &str,
        turn_id: &str,
        state: AgentTurnState,
        origin: PaneCloseLifecycleOrigin,
    ) -> Result<AgentShellSession> {
        runtime_pane_by_id(&self.session, pane_id)?;
        let running_turn = self
            .agent_shell_store()
            .get(pane_id)
            .and_then(|session| session.running_turn_id.as_deref())
            .ok_or_else(|| MezError::invalid_state("agent shell session has no running turn"))?;
        if running_turn != turn_id {
            return Err(MezError::invalid_args(
                "finished turn does not match running agent shell turn",
            ));
        }
        let turn = self
            .agent_turn_ledger()
            .turns()
            .iter()
            .find(|turn| turn.turn_id == turn_id)
            .cloned()
            .ok_or_else(|| MezError::new(crate::error::MezErrorKind::NotFound, "turn not found"))?;
        if turn.pane_id != pane_id {
            return Err(MezError::invalid_state(
                "finished turn no longer owns the selected pane",
            ));
        }
        let scope = self.begin_completion_scope(turn_id, CompletionScope::Finish);
        let result =
            self.finish_agent_turn_after_completion_guard(pane_id, turn_id, state, &turn, origin);
        self.end_completion_scope(scope, "turn_finalization", true, result)
    }

    /// Runs only after exact shell-turn validation; completion obligations are
    /// checked before footer, ledger, task-result, scheduler or backing mutations.
    fn finish_agent_turn_after_completion_guard(
        &mut self,
        pane_id: &str,
        turn_id: &str,
        state: AgentTurnState,
        turn: &AgentTurnRecord,
        origin: PaneCloseLifecycleOrigin,
    ) -> Result<AgentShellSession> {
        if state == AgentTurnState::Interrupted {
            self.prepare_completion_forced_retirement(turn)?;
        } else {
            self.prepare_completion_terminal_cleanup(turn, state)?;
        }
        let completion_attention_eligible = self.subagent_lineage(&turn.agent_id).is_none();
        let suppress_exit_output = self
            .agent_shell_store()
            .get(pane_id)
            .is_some_and(|session| {
                session.visibility == AgentShellVisibility::HidePendingTaskCompletion
            });

        if state == AgentTurnState::Interrupted {
            self.retain_interrupted_worker_effects(turn)?;
            let publication = self.ingest_provider_log(
                pane_id,
                turn_id,
                super::presentation::RuntimeProviderLogInput::Interrupted,
            );
            self.note_completion_optional_error(turn_id, publication);
        } else if matches!(state, AgentTurnState::Completed | AgentTurnState::Failed) {
            let publication = self.ingest_provider_log(
                pane_id,
                turn_id,
                super::presentation::RuntimeProviderLogInput::Terminal,
            );
            self.note_completion_optional_error(turn_id, publication);
        }

        // Retire provisional/transient presentation before installing accepted
        // response components; that retirement must not restore an older suffix
        // over a newly acknowledged accepted log.
        if matches!(
            state,
            AgentTurnState::Completed | AgentTurnState::Failed | AgentTurnState::Interrupted
        ) {
            let publication = self.retain_terminal_provider_logs_for_turn(turn_id, state);
            self.note_completion_optional_error(turn_id, publication);
        }

        if !suppress_exit_output
            && state == AgentTurnState::Failed
            && let Some(execution) = self.agent_turn_executions().get(turn_id).cloned()
            && execution.terminal_state == AgentTurnState::Failed
        {
            let reason = runtime_unrecovered_failure_reason(
                turn_id,
                &execution,
                self.agent_action_failure_retry_limit(),
                &self.agent.agent_turn_failure_feedback_attempts,
            );
            let publication = self
                .present_unrecovered_agent_failure_diagnostics_to_terminal_buffer(
                    pane_id, &execution, &reason,
                );
            self.note_completion_optional_error(turn_id, publication);
        }
        let awaiting_redirection = state == AgentTurnState::Interrupted
            && self.interrupted_subagent_awaits_redirection(turn_id);
        let display_duration_started_at = self.agent_display_duration_started_at(turn);
        if matches!(
            state,
            AgentTurnState::Completed | AgentTurnState::Failed | AgentTurnState::Interrupted
        ) && !awaiting_redirection
            && !self.terminal_result_claimed_by_execution(turn_id)
        {
            self.emit_subagent_task_result_for_state_with_origin(turn, state, origin)?;
        }
        if !suppress_exit_output
            && let Some(footer) =
                runtime_agent_finished_footer_line(state, display_duration_started_at)
        {
            let footer = self.append_agent_status_text_to_terminal_buffer(pane_id, &footer);
            self.note_completion_optional_error(turn_id, footer);
        }
        let previous_state = turn.state;
        self.integration
            .runtime_metrics_mut()
            .record_agent_turn_finished(state);
        self.agent_turn_ledger_mut().finish_turn(turn_id, state)?;
        if matches!(
            state,
            AgentTurnState::Completed | AgentTurnState::Failed | AgentTurnState::Interrupted
        ) {
            self.settle_steering_receipts(turn_id);
        }
        if state == AgentTurnState::Interrupted {
            self.retain_interrupted_agent_continuation(turn);
        }
        self.reconcile_active_turn_sleep_inhibition();
        if !awaiting_redirection
            && completion_attention_eligible
            && matches!(
                state,
                AgentTurnState::Completed | AgentTurnState::Failed | AgentTurnState::Interrupted
            )
        {
            let focused_pane_id = self.active_pane_id().ok().map(|id| id.to_string());
            self.presentation
                .register_completion_attention(pane_id, focused_pane_id.as_deref());
        }
        if state == AgentTurnState::Interrupted {
            self.persist_interrupted_agent_turn_transcript(turn, "agent turn stopped")?;
            self.retain_interrupted_agent_continuation(turn);
        }
        if !suppress_exit_output {
            let trace = self.append_agent_trace_turn_transition(
                turn,
                previous_state,
                state,
                "finish_agent_turn",
            );
            self.note_completion_optional_error(turn_id, trace);
        }
        self.clear_terminal_agent_turn_runtime_state(turn_id)?;
        let finished = self
            .agent_shell_store_mut()
            .finish_turn(pane_id, turn_id)?
            .clone();
        if finished.visibility == AgentShellVisibility::Hidden {
            self.advance_pane_shell_prompt_after_agent_exit(pane_id)?;
        }
        self.finish_deferred_agent_loop_restore(turn)?;
        self.retry_provider_log_handoffs_for_turn(turn_id);
        if matches!(
            state,
            AgentTurnState::Completed | AgentTurnState::Failed | AgentTurnState::Interrupted
        ) {
            self.close_terminal_subagent_pane_if_pending(turn)?;
        }
        self.start_ready_after_completion_cleanup(turn)?;
        if !completion_attention_eligible {
            self.presentation.acknowledge_completion_attention(pane_id);
        }
        self.checkpoint_agent_session_metadata()?;
        Ok(finished)
    }

    /// Clears non-ledger runtime ownership after one agent turn reaches a
    /// terminal state.
    ///
    /// Normal completion, queued-turn cancellation, and missing-pane cleanup
    /// share this operation so provider claims, approvals, action bookkeeping,
    /// and retained execution context cannot outlive any terminal ledger path.
    pub(in crate::runtime) fn clear_terminal_agent_turn_runtime_state(
        &mut self,
        turn_id: &str,
    ) -> Result<()> {
        if self.agent_provider_failure_is_refused(turn_id) {
            return Err(MezError::conflict(
                "provider failure settlement refused; original source must remain retained",
            ));
        }
        self.retain_routed_context_before_cleanup(turn_id);
        self.retain_ephemeral_replay_before_cleanup(turn_id)?;
        if self.provider_refusal_is_armed(turn_id) {
            self.validate_provider_refusal_cleanup_before_cancellation(turn_id)?;
        }
        self.request_agent_worker_cancellation_for_turn(turn_id);
        let completion_retirement = if self.provider_refusal_is_armed(turn_id) {
            let turn = self.completion_original_turn(turn_id).ok_or_else(|| {
                MezError::invalid_state("negative cleanup original turn is missing")
            })?;
            let state = self
                .agent_turn_ledger()
                .turn(turn_id)
                .map(|turn| turn.state)
                .ok_or_else(|| MezError::invalid_state("negative cleanup ledger is missing"))?;
            self.prepare_completion_terminal_cleanup(&turn, state)?;
            Ok(())
        } else if self.ensure_completion_terminal_retirement(turn_id).is_err() {
            if let Some(turn) = self.completion_original_turn(turn_id) {
                self.prepare_completion_forced_retirement(&turn)
            } else {
                Ok(())
            }
        } else {
            Ok(())
        };
        let joined_retirement = self.retain_joined_sources_before_cleanup(turn_id);
        self.settle_steering_receipts(turn_id);
        self.retire_cancelled_mcp_leases_for_turn(turn_id);
        // Only terminal parent ownership retires a local failure handoff.
        // Child cleanup must preserve its still-outstanding parent obligation.
        self.agent.owned_child_failures.retain(|_, receipt| {
            receipt.parent_origin_turn_id != turn_id
                && receipt.committed_turn_id.as_deref() != Some(turn_id)
        });
        self.agent
            .human_pauses
            .retain(|_, pause| pause.turn_id() != Some(turn_id));
        self.agent.skill_discovery_receipts.remove(turn_id);
        self.agent.model_loaded_skills.remove(turn_id);
        // Retained optional cleanup owns its own exact source after live
        // execution disappears; never turn paint refusal into terminal failure.
        let retirement = self.retire_action_presentation_progress_for_turn(turn_id);
        for (_, error) in retirement.errors {
            self.note_completion_optional_error(turn_id, Err(error));
        }
        self.clear_completed_received_peer_message_presentations_for_turn(turn_id);
        self.clear_settled_outbound_message_actions(turn_id);
        self.clear_settled_provider_log_groups_for_turn(turn_id);
        self.clear_accepted_streaming_headers_for_turn(turn_id);
        self.clear_pending_final_say_previews_for_turn(turn_id);
        if !self.provider_refusal_context_is_live(turn_id) {
            self.agent_turn_contexts_mut().remove(turn_id);
            self.agent.agent_turn_history_sources.remove(turn_id);
        }
        self.agent
            .agent_turn_native_shell_timeout_ms
            .remove(turn_id);
        self.agent
            .agent_turn_peer_wait_started_at_ms
            .remove(turn_id);
        self.retire_budget_provider_wait(turn_id);
        self.agent.agent_turn_peer_wait_wake_pending.remove(turn_id);
        self.retire_owned_child_completions(turn_id);
        self.retire_request_wait_edge(turn_id);
        self.agent
            .agent_turn_imported_history_sequence_high_water
            .remove(turn_id);
        self.agent.agent_turn_environment_snapshots.remove(turn_id);
        self.agent
            .agent_turn_current_environment_snapshots
            .remove(turn_id);
        self.agent_turn_executions_mut().remove(turn_id);
        self.agent.retained_config_continuations.remove(turn_id);
        self.agent.retained_metadata_continuations.remove(turn_id);
        self.agent.retained_search_suffixes.remove(turn_id);
        self.agent.sandbox_failure_assessments.remove(turn_id);
        self.clear_agent_failure_feedback_attempts_for_turn(turn_id);
        self.clear_agent_execution_group_ownership_for_turn(turn_id);
        self.clear_agent_issue_query_freshness_for_turn(turn_id);
        self.agent.agent_turn_shell_dispatch_history.remove(turn_id);
        self.agent
            .native_filesystem_actions
            .forget_selected_turn(turn_id);
        self.clear_pending_shell_dispatch_blocked_recovery_attempts_for_turn(turn_id);
        self.agent.agent_turn_network_action_history.remove(turn_id);
        self.agent
            .agent_turn_config_change_successes
            .remove(turn_id);
        if !self.interrupted_subagent_awaits_redirection(turn_id) {
            self.clear_joined_subagent_dependencies_for_turn(turn_id);
        }
        self.clear_agent_pre_shell_hook_completions_for_turn(turn_id);
        self.integration
            .pending_program_hook_continuations_mut()
            .retain(|continuation| continuation.turn_id != turn_id);
        self.remove_agent_turn_provider_request_chain(turn_id);
        self.agent.agent_turn_chatgpt_routing_states.remove(turn_id);
        self.agent
            .agent_turn_observed_input_compaction_turns
            .remove(turn_id);
        self.remove_agent_turn_model_profile(turn_id);
        self.agent.pending_agent_provider_tasks.remove(turn_id);
        self.agent.claimed_agent_provider_tasks.remove(turn_id);
        self.clear_agent_provider_persistence_pending(turn_id);
        self.retire_completion_worker_deliveries(turn_id);
        self.clear_agent_provider_retry_attempt(turn_id);
        self.clear_blocked_agent_approvals_for_turn(turn_id);
        completion_retirement.and(joined_retirement)
    }

    /// Cleans up a queued or blocked turn that is not currently bound as the
    /// pane shell's running turn.
    ///
    /// Some scheduler states, especially queued work and blocked turns whose
    /// scheduler slot has been released, need terminal cleanup without going
    /// through `AgentShellStore::finish_turn`. Callers are responsible for
    /// emitting any transcript or task-result records before using this helper.
    pub(crate) fn finish_agent_turn_without_shell_session(
        &mut self,
        turn: &AgentTurnRecord,
        state: AgentTurnState,
    ) -> Result<Option<AgentShellSession>> {
        let matches = self
            .agent_turn_ledger()
            .turn(&turn.turn_id)
            .is_some_and(|current| {
                current.agent_id == turn.agent_id
                    && current.pane_id == turn.pane_id
                    && current.conversation_id == turn.conversation_id
            });
        if !matches {
            return Err(MezError::invalid_state(
                "terminal cleanup turn owner changed",
            ));
        }
        let scope = self.begin_completion_scope(&turn.turn_id, CompletionScope::Finish);
        let result = self.finish_agent_turn_without_session_after_completion_guard(turn, state);
        self.end_completion_scope(scope, "turn_finalization", true, result)
    }

    /// Applies the same group guard before missing-pane binding retirement or
    /// any terminal ledger/task/scheduler cleanup in the detached-session path.
    fn finish_agent_turn_without_session_after_completion_guard(
        &mut self,
        turn: &AgentTurnRecord,
        state: AgentTurnState,
    ) -> Result<Option<AgentShellSession>> {
        if state == AgentTurnState::Interrupted {
            self.prepare_completion_forced_retirement(turn)?;
        } else {
            self.prepare_completion_terminal_cleanup(turn, state)?;
        }
        let pane_present = self.find_pane_descriptor(&turn.pane_id).is_some();
        if !pane_present {
            self.retire_subagent_cleanup_pane_binding(&turn.pane_id);
        }
        let current_conversation = self
            .agent_shell_store()
            .get(&turn.pane_id)
            .map(|session| session.session_id.as_str());
        let conversation_still_owned = current_conversation == Some(turn.conversation_id.as_str());
        let conversation_was_replaced = current_conversation
            .is_some_and(|conversation_id| conversation_id != turn.conversation_id);
        let completion_attention_eligible = self.subagent_lineage(&turn.agent_id).is_none();
        if state == AgentTurnState::Interrupted {
            self.retain_interrupted_worker_effects(turn)?;
            self.ingest_provider_log(
                &turn.pane_id,
                &turn.turn_id,
                super::presentation::RuntimeProviderLogInput::Interrupted,
            )?;
        } else if matches!(state, AgentTurnState::Completed | AgentTurnState::Failed) {
            self.ingest_provider_log(
                &turn.pane_id,
                &turn.turn_id,
                super::presentation::RuntimeProviderLogInput::Terminal,
            )?;
        }
        if matches!(
            state,
            AgentTurnState::Completed | AgentTurnState::Failed | AgentTurnState::Interrupted
        ) {
            let publication = self.retain_terminal_provider_logs_for_turn(&turn.turn_id, state);
            self.note_completion_optional_error(&turn.turn_id, publication);
        }
        if pane_present
            && conversation_still_owned
            && state == AgentTurnState::Failed
            && let Some(execution) = self.agent_turn_executions().get(&turn.turn_id).cloned()
            && execution.terminal_state == AgentTurnState::Failed
        {
            let reason = runtime_unrecovered_failure_reason(
                &turn.turn_id,
                &execution,
                self.agent_action_failure_retry_limit(),
                &self.agent.agent_turn_failure_feedback_attempts,
            );
            self.present_unrecovered_agent_failure_diagnostics_to_terminal_buffer(
                &turn.pane_id,
                &execution,
                &reason,
            )?;
        }
        let awaiting_redirection = state == AgentTurnState::Interrupted
            && self.interrupted_subagent_awaits_redirection(&turn.turn_id);
        let display_duration_started_at = self.agent_display_duration_started_at(turn);
        if !conversation_was_replaced
            && matches!(
                state,
                AgentTurnState::Completed | AgentTurnState::Failed | AgentTurnState::Interrupted
            )
            && !awaiting_redirection
            && !self.terminal_result_claimed_by_execution(&turn.turn_id)
        {
            self.emit_subagent_task_result_for_state(turn, state)?;
        }
        if pane_present
            && conversation_still_owned
            && let Some(footer) =
                runtime_agent_finished_footer_line(state, display_duration_started_at)
        {
            let footer = self.append_agent_status_text_to_terminal_buffer(&turn.pane_id, &footer);
            self.note_completion_optional_error(&turn.turn_id, footer);
        }
        self.integration
            .runtime_metrics_mut()
            .record_agent_turn_finished(state);
        self.agent_turn_ledger_mut()
            .finish_turn(&turn.turn_id, state)?;
        if matches!(
            state,
            AgentTurnState::Completed | AgentTurnState::Failed | AgentTurnState::Interrupted
        ) {
            self.settle_steering_receipts(&turn.turn_id);
        }
        if state == AgentTurnState::Interrupted {
            self.retain_interrupted_agent_continuation(turn);
        }
        self.reconcile_active_turn_sleep_inhibition();
        if pane_present
            && conversation_still_owned
            && !awaiting_redirection
            && completion_attention_eligible
            && matches!(
                state,
                AgentTurnState::Completed | AgentTurnState::Failed | AgentTurnState::Interrupted
            )
        {
            let focused_pane_id = self.active_pane_id().ok().map(|id| id.to_string());
            self.presentation
                .register_completion_attention(&turn.pane_id, focused_pane_id.as_deref());
        }
        let trace = self.append_agent_trace_turn_transition(
            turn,
            turn.state,
            state,
            "finish_agent_turn_without_shell_session",
        );
        self.note_completion_optional_error(&turn.turn_id, trace);
        if state == AgentTurnState::Interrupted {
            self.persist_interrupted_agent_turn_transcript(turn, "agent turn stopped")?;
            self.retain_interrupted_agent_continuation(turn);
        }
        self.clear_terminal_agent_turn_runtime_state(&turn.turn_id)?;
        let session = if pane_present {
            // A sealed own-loop restore intentionally retained this exact old
            // slot while rebinding its parent. Release it only after required
            // terminal cleanup; arbitrary replacement conversations stay inert.
            if self.completion_provider_loop_slot_owned(turn) {
                self.agent_shell_store_mut()
                    .finish_turn(&turn.pane_id, &turn.turn_id)?;
            }
            Some(
                self.agent_shell_store_mut()
                    .ensure_session(&turn.pane_id)?
                    .clone(),
            )
        } else {
            self.retire_subagent_cleanup_pane_binding(&turn.pane_id);
            self.agent_shell_store_mut().remove_session(&turn.pane_id)
        };
        if pane_present {
            self.finish_deferred_agent_loop_restore(turn)?;
        }
        self.retry_provider_log_handoffs_for_turn(&turn.turn_id);
        if pane_present
            && matches!(
                state,
                AgentTurnState::Completed | AgentTurnState::Failed | AgentTurnState::Interrupted
            )
        {
            self.close_terminal_subagent_pane_if_pending(turn)?;
        }
        self.start_ready_after_completion_cleanup(turn)?;
        if !completion_attention_eligible {
            self.presentation
                .acknowledge_completion_attention(&turn.pane_id);
        }
        self.checkpoint_agent_session_metadata()?;
        Ok(session)
    }

    /// Retires one terminal turn's scheduler custody from any state after the
    /// existing completion gates, then finishes through its pane-binding path.
    /// Waiting, blocked and reacquiring turns still hold exclusivity claims;
    /// running-only completion would leak them after a local application error.
    ///
    /// # Parameters
    /// - `turn`: The running turn being settled.
    /// - `state`: The terminal turn state to record.
    /// - `reason`: Trace reason attached to the scheduler transition.
    pub(crate) fn complete_running_agent_turn_and_start_ready(
        &mut self,
        turn: &AgentTurnRecord,
        state: AgentTurnState,
        reason: &str,
    ) -> Result<()> {
        if self.completion_group_requires_terminal_finalize(&turn.turn_id) {
            let execution = self
                .agent_turn_executions()
                .get(&turn.turn_id)
                .cloned()
                .ok_or_else(|| {
                    // Required failure can move the original execution into
                    // archival custody. Report that refusal without restoring
                    // the backing as a live execution or retrying its effects.
                    self.completion_group_failure(&turn.turn_id)
                        .unwrap_or_else(|| {
                            MezError::invalid_state("terminal completion execution is unavailable")
                        })
                })?;
            if execution.terminal_state != state {
                return Err(MezError::invalid_state(
                    "terminal completion state differs from canonical execution",
                ));
            }
            let scope = self.begin_completion_scope(&turn.turn_id, CompletionScope::Finish);
            let result = self.finalize_completion_group(turn, &execution, reason);
            return self.end_completion_scope(scope, "terminal_finalization", true, result);
        }
        self.prepare_completion_terminal_cleanup(turn, state)?;
        if self.find_pane_descriptor(&turn.pane_id).is_none() {
            self.cleanup_removed_pane_runtime_state(&turn.pane_id)?;
            return Ok(());
        }
        if self.complete_provider_error_routed_presentation(&turn.turn_id, state)? {
            return Ok(());
        }
        match self.agent.agent_scheduler.cancel(&turn.turn_id) {
            Ok(_) => {}
            // Stop or another checked terminal owner may already have retired
            // this exact entry. No other scheduler error is a successful finish.
            Err(error) if error.kind() == mez_agent::SchedulerErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
        let trace = self.append_agent_trace_turn_event(
            &turn.pane_id,
            &turn.turn_id,
            &format!(
                "scheduler running -> {} reason={}",
                runtime_agent_turn_state_name(state),
                reason
            ),
        );
        self.note_completion_optional_error(&turn.turn_id, trace);
        if self
            .agent_shell_store()
            .get(&turn.pane_id)
            .filter(|session| session.session_id == turn.conversation_id)
            .and_then(|session| session.running_turn_id.as_deref())
            == Some(turn.turn_id.as_str())
        {
            self.finish_agent_turn(&turn.pane_id, &turn.turn_id, state)
                .map(|_| ())
        } else {
            self.finish_agent_turn_without_shell_session(turn, state)
                .map(|_| ())
        }
    }

    /// Interrupts every live turn owned by descendants fenced after a parent
    /// conversation replacement.
    ///
    /// A fence revokes inherited authority. Settling the corresponding turns
    /// before their scope declarations can be absent prevents local execution
    /// paths from treating them as root turns and broadening to pane authority.
    pub(crate) fn interrupt_fenced_subagent_descendant_turns(&mut self) -> Result<usize> {
        let turns = self
            .agent_turn_ledger()
            .turns()
            .iter()
            .filter(|turn| {
                self.subagent_descendant_is_fenced(&turn.agent_id)
                    && matches!(
                        turn.state,
                        AgentTurnState::Queued | AgentTurnState::Running | AgentTurnState::Blocked
                    )
            })
            .cloned()
            .collect::<Vec<_>>();
        let mut interrupted = 0usize;
        for turn in turns {
            let _ = self.cancel_agent_work(&turn.turn_id);
            self.cancel_live_shell_transactions_for_turn(&turn.turn_id)?;
            self.agent
                .pending_agent_provider_tasks
                .remove(&turn.turn_id);
            self.agent
                .claimed_agent_provider_tasks
                .remove(&turn.turn_id);
            self.finish_agent_turn_without_shell_session(&turn, AgentTurnState::Interrupted)?;
            interrupted = interrupted.saturating_add(1);
        }
        Ok(interrupted)
    }

    /// Starts all scheduler work that is runnable in the current runtime state.
    pub(crate) fn start_ready_agent_turns(&mut self) -> Result<usize> {
        self.start_ready_agent_turns_suppressing_status_for(None)
    }

    /// Removes scheduler and runtime ownership after work was admitted but its
    /// startup path failed before provider work could be durably queued.
    fn fail_scheduler_started_turn(&mut self, turn: &AgentTurnRecord) -> Result<()> {
        let _ = self.agent.agent_scheduler.cancel(&turn.turn_id);
        self.agent
            .pending_agent_provider_tasks
            .remove(&turn.turn_id);
        self.agent
            .claimed_agent_provider_tasks
            .remove(&turn.turn_id);
        if self
            .agent_turn_ledger()
            .turn(&turn.turn_id)
            .is_some_and(|current| {
                !matches!(
                    current.state,
                    AgentTurnState::Completed
                        | AgentTurnState::Failed
                        | AgentTurnState::Interrupted
                )
            })
        {
            let _ = self
                .agent_turn_ledger_mut()
                .finish_turn(&turn.turn_id, AgentTurnState::Failed);
        }
        let settlement_result =
            self.emit_subagent_task_result_for_state(turn, AgentTurnState::Failed);
        let _ = self
            .agent_shell_store_mut()
            .finish_turn(&turn.pane_id, &turn.turn_id);
        self.clear_terminal_agent_turn_runtime_state(&turn.turn_id)?;
        self.reconcile_active_turn_sleep_inhibition();
        settlement_result
    }

    /// Starts all scheduler work that is runnable in the current runtime
    /// state while suppressing the scheduler-start status event for a selected
    /// turn.
    ///
    /// The prompt-submission path uses this to preserve the existing
    /// model-profile-bearing status event for the newly submitted turn while
    /// still draining older runnable scheduler entries.
    pub(crate) fn start_ready_agent_turns_suppressing_status_for(
        &mut self,
        suppressed_turn_id: Option<&str>,
    ) -> Result<usize> {
        self.start_ready_agent_turns_with_blocked_fallback(suppressed_turn_id, None)
    }

    /// An already-owned local suffix can take spare capacity when the bounded
    /// queue cannot accept it and no queued candidate can use that capacity.
    pub(super) fn start_ready_agent_turns_with_blocked_fallback(
        &mut self,
        suppressed_turn_id: Option<&str>,
        mut blocked_fallback: Option<&str>,
    ) -> Result<usize> {
        if self.message_restore_pending() {
            return Ok(0);
        }
        // Scheduler admission is new work. Once the lifecycle stops accepting
        // new work, settlement may still finish an owned turn, but it must not
        // start queued turns or reacquire blocked ones. Those turns keep their
        // ledger and scheduler custody for teardown instead of being started or
        // silently cancelled here.
        if matches!(
            self.session.lifecycle_state(),
            RuntimeLifecycleState::Stopping
                | RuntimeLifecycleState::Killed
                | RuntimeLifecycleState::Failed
        ) {
            return Ok(0);
        }
        // This pump is also called after successful exact persistence ACKs.
        // The retained admission fence inhibits starts; it is not a failure of
        // the acknowledged write or grounds to terminate its shared service.
        if self.completion_admission_is_inhibited() {
            return Ok(0);
        }
        if self.completion_finalization_holds_new_work() {
            return Ok(0);
        }
        let mut started = 0usize;
        let startup_blocked_panes = self.runtime_agent_surface_blocked_panes();
        let budget_blocked_turns = self
            .agent_turn_ledger()
            .turns()
            .iter()
            .filter(|turn| {
                let id = &turn.turn_id;
                self.budget_activity_inhibits_turn(id)
                    || (self
                        .agent
                        .agent_provider_persistence_generations
                        .get(id)
                        .is_some_and(|owner| {
                            owner.budget_capacity_parked && owner.budget_reoffer_queued
                        }))
                    || (self
                        .agent
                        .agent_provider_persistence_generations
                        .get(id)
                        .is_some_and(|owner| owner.budget_capacity_parked)
                        && !self.budget_persistence_deadline_is_held(id))
            })
            .map(|turn| turn.turn_id.clone())
            .collect::<std::collections::HashSet<_>>();
        let deferred_macro_pane = self.agent.approved_macro_start_deferred_pane.clone();
        let eligible = |id: &str, pane: Option<&String>| {
            !budget_blocked_turns.contains(id)
                && (deferred_macro_pane.is_none() || pane != deferred_macro_pane.as_ref())
                && pane.is_none_or(|pane_id| !startup_blocked_panes.contains(pane_id))
        };
        loop {
            let running = self
                .agent
                .agent_scheduler
                .start_ready_where(|work| eligible(&work.turn_id, work.pane_id.as_ref()));
            let running = running.or_else(|| {
                let id = blocked_fallback.take()?;
                let scheduler = &mut self.agent.agent_scheduler;
                let eligible = scheduler
                    .blocked_turns()
                    .any(|work| work.turn_id == id && eligible(id, work.pane_id.as_ref()));
                if !eligible {
                    return None;
                }
                scheduler.resume_blocked(id).ok()
            });
            let Some(running) = running else { break };
            // Dequeuing work can free the capacity a cycle election needs.
            self.note_request_cycle_retry();
            let Some(turn) = self
                .agent_turn_ledger()
                .turns()
                .iter()
                .find(|turn| turn.turn_id == running.turn_id)
                .cloned()
            else {
                let _ = self.agent.agent_scheduler.cancel(&running.turn_id);
                return Err(MezError::invalid_state(
                    "scheduled turn is missing from runtime ledger",
                ));
            };
            if self.find_pane_descriptor(&turn.pane_id).is_none() {
                let _ = self.agent.agent_scheduler.cancel(&turn.turn_id);
                self.cleanup_removed_pane_runtime_state(&turn.pane_id)?;
                continue;
            }
            let current_conversation = self
                .agent_shell_store()
                .get(&turn.pane_id)
                .map(|session| session.session_id.as_str());
            if running.conversation_id != turn.conversation_id
                || current_conversation != Some(turn.conversation_id.as_str())
            {
                let _ = self.agent.agent_scheduler.cancel(&turn.turn_id);
                self.finish_agent_turn_without_shell_session(&turn, AgentTurnState::Interrupted)?;
                continue;
            }
            // A selected persistence waiter resumes the exact existing writer
            // offer, not the provider or approval startup path.
            if let Some(owner) = self
                .agent
                .agent_provider_persistence_generations
                .get_mut(&turn.turn_id)
                && owner.budget_capacity_parked
            {
                owner.budget_capacity_parked = false;
                owner.budget_retry_after = Some(std::time::Instant::now());
                started = started.saturating_add(1);
                continue;
            }
            // A budget waiter retains its ORIGINAL inference claim and ledger
            // liveness. Fair selection must never offer a new continuation.
            match self.reacquire_budget_provider_claim(&turn) {
                Ok(true) => {
                    started = started.saturating_add(1);
                    continue;
                }
                Ok(false) => {}
                Err(error) => {
                    self.fail_scheduler_started_turn(&turn)?;
                    return Err(error);
                }
            }
            let previous_state = turn.state;
            let startup_result = (|| -> Result<()> {
                match previous_state {
                    AgentTurnState::Queued => {
                        self.agent_turn_ledger_mut()
                            .mark_turn_running(&running.turn_id)?;
                        self.reconcile_active_turn_sleep_inhibition();
                        self.agent_shell_store_mut()
                            .start_turn(&turn.pane_id, running.turn_id.clone())?;
                    }
                    AgentTurnState::Blocked => {
                        self.agent_turn_ledger_mut()
                            .resume_blocked_turn(&running.turn_id)?;
                        self.resume_agent_turn_deadline(&running.turn_id, current_unix_millis())?;
                        self.reconcile_active_turn_sleep_inhibition();
                        match self
                            .agent_shell_store()
                            .get(&turn.pane_id)
                            .and_then(|session| session.running_turn_id.as_deref())
                        {
                            Some(active_turn_id) if active_turn_id == running.turn_id => {}
                            None => self
                                .agent_shell_store_mut()
                                .start_turn(&turn.pane_id, running.turn_id.clone())?,
                            Some(_) => {
                                return Err(MezError::invalid_state(
                                    "reacquiring parent pane is owned by another agent turn",
                                ));
                            }
                        }
                    }
                    _ => {
                        return Err(MezError::invalid_state(
                            "scheduled work must reference a queued or dependency-waiting turn",
                        ));
                    }
                }
                #[cfg(test)]
                if self.take_scheduler_start_post_admission_failure_for_tests() {
                    return Err(MezError::invalid_state(
                        "injected scheduler-start post-admission failure",
                    ));
                }
                let trace = self.append_agent_trace_turn_transition(
                    &turn,
                    previous_state,
                    AgentTurnState::Running,
                    if previous_state == AgentTurnState::Blocked {
                        "scheduler_reacquire"
                    } else {
                        "scheduler_start"
                    },
                );
                self.note_completion_optional_error(&turn.turn_id, trace);
                if previous_state == AgentTurnState::Queued {
                    self.emit_subagent_task_status(
                        &turn,
                        TaskState::Running,
                        Some(0),
                        "subagent task started",
                    )?;
                }
                if suppressed_turn_id != Some(running.turn_id.as_str()) {
                    self.append_lifecycle_event(
                    EventKind::AgentStatus,
                    format!(
                        r#"{{"pane_id":"{}","agent_prompt_turn":"{}","state":"running","scheduler_started":true}}"#,
                        json_escape(&turn.pane_id),
                        json_escape(&running.turn_id)
                    ),
                )?;
                }
                started = started.saturating_add(1);
                let resumed_decided_action = previous_state == AgentTurnState::Blocked
                    && self.resume_decided_agent_action_after_reacquisition(&running.turn_id)?;
                if resumed_decided_action {
                    self.retry_deferred_approval_policy(&running.turn_id)?;
                }
                if !resumed_decided_action
                    && !self
                        .agent
                        .retained_search_suffixes
                        .contains_key(&running.turn_id)
                    && self.admit_completion_provider_continuation(&running.turn_id)?
                {
                    let trace = self.append_agent_trace_turn_event(
                        &turn.pane_id,
                        &running.turn_id,
                        if previous_state == AgentTurnState::Blocked {
                            "provider_task queued reason=scheduler_reacquire"
                        } else {
                            "provider_task queued reason=scheduler_start"
                        },
                    );
                    self.note_completion_optional_error(&running.turn_id, trace);
                }
                Ok(())
            })();
            if let Err(error) = startup_result {
                self.fail_scheduler_started_turn(&turn)?;
                return Err(error);
            }
        }
        if started > 0 {
            self.checkpoint_agent_session_metadata()?;
        }
        Ok(started)
    }

    /// Fails queued, running, or blocked agent turns that belong to panes being
    /// closed outside the normal agent lifecycle.
    ///
    /// Shutdown paths call this before removing panes from the session model so
    /// final subagent task results can still identify the child pane, scheduled
    /// work is cancelled, pending shell transactions are interrupted, and any
    /// active subagent write scope is released.
    pub(crate) fn fail_agent_turns_for_pane_shutdown(
        &mut self,
        pane_ids: &[String],
        reason: &str,
    ) -> Result<usize> {
        self.fail_agent_turns_for_close(pane_ids, reason, PaneCloseLifecycleOrigin::Ordinary)
    }

    pub(in crate::runtime) fn fail_agent_turns_for_close(
        &mut self,
        pane_ids: &[String],
        reason: &str,
        origin: PaneCloseLifecycleOrigin,
    ) -> Result<usize> {
        self.fail_agent_turns_for_pane_shutdown_with_cause(
            pane_ids,
            reason,
            PaneShutdownCause::Requested,
            origin,
        )
    }

    /// Settles an unexpected primary-process exit before marking its pane
    /// closing, so locally owned failure evidence reaches its parent. An
    /// already-closing pane remains intentional teardown and cannot notify.
    pub(crate) fn fail_agent_turns_for_unexpected_pane_exit(
        &mut self,
        pane_ids: &[String],
    ) -> Result<usize> {
        let unexpected = pane_ids
            .iter()
            .filter(|pane| !self.pane_is_closing(pane))
            .cloned()
            .collect::<Vec<_>>();
        self.fail_agent_turns_for_pane_shutdown_with_cause(
            &unexpected,
            "pane primary process exited",
            PaneShutdownCause::UnexpectedProcessExit,
            PaneCloseLifecycleOrigin::Ordinary,
        )
    }

    /// Runs shared terminal cleanup with an explicit locally selected cause.
    /// Requested shutdown fences notifications before settlement; unexpected
    /// process exit commits owned failure first, then retires the pane.
    fn fail_agent_turns_for_pane_shutdown_with_cause(
        &mut self,
        pane_ids: &[String],
        reason: &str,
        cause: PaneShutdownCause,
        origin: PaneCloseLifecycleOrigin,
    ) -> Result<usize> {
        let pane_ids = pane_ids
            .iter()
            .map(String::as_str)
            .collect::<std::collections::BTreeSet<_>>();
        if pane_ids.is_empty() {
            return Ok(0);
        }
        let observations =
            self.begin_completion_scopes_for_panes(&pane_ids, CompletionScope::PaneRemoval);
        let result = self.fail_agent_turns_for_pane_shutdown_after_completion_capture(
            &pane_ids, reason, cause, origin,
        );
        self.end_completion_scopes(observations, "pane_shutdown", result)
    }

    /// Runs the existing shutdown algorithm under an attribution-only pin.
    /// Current turn selection, cancellation, notification and scheduling remain
    /// authoritative here; the outer observations grant no mutation authority
    /// and do not qualify replacement-safe teardown or retain retired backing.
    fn fail_agent_turns_for_pane_shutdown_after_completion_capture(
        &mut self,
        pane_ids: &std::collections::BTreeSet<&str>,
        reason: &str,
        cause: PaneShutdownCause,
        origin: PaneCloseLifecycleOrigin,
    ) -> Result<usize> {
        #[cfg(test)]
        if let Some(error) = self.take_completion_shutdown_fault_for_tests() {
            return Err(error);
        }
        for pane_id in pane_ids {
            if self.find_pane_descriptor(pane_id).is_none() {
                self.retire_subagent_cleanup_pane_binding(pane_id);
            }
            let parent_agent_id = format!("agent-{pane_id}");
            self.close_subagent_descendants_for_parent_agent_with_origin(
                &parent_agent_id,
                reason,
                origin,
            )?;
        }
        if cause == PaneShutdownCause::Requested {
            for pane_id in pane_ids {
                self.mark_pane_closing(*pane_id);
            }
        }
        let turns = self
            .agent_turn_ledger()
            .turns()
            .iter()
            .filter(|turn| {
                pane_ids.contains(turn.pane_id.as_str())
                    && matches!(
                        turn.state,
                        AgentTurnState::Queued | AgentTurnState::Running | AgentTurnState::Blocked
                    )
            })
            .cloned()
            .collect::<Vec<_>>();
        let mut failed = 0usize;
        for turn in turns {
            let _ = self.agent.agent_scheduler.cancel(&turn.turn_id);
            self.cancel_live_shell_transactions_for_turn(&turn.turn_id)?;
            let pane_present = self.find_pane_descriptor(&turn.pane_id).is_some();
            let running_in_shell = self
                .agent_shell_store()
                .get(&turn.pane_id)
                .and_then(|session| session.running_turn_id.as_deref())
                == Some(turn.turn_id.as_str());
            if pane_present && running_in_shell {
                self.finish_agent_turn_for_pane_settlement(
                    &turn.pane_id,
                    &turn.turn_id,
                    AgentTurnState::Failed,
                    origin,
                )?;
            } else {
                self.emit_subagent_task_result_for_state_with_origin(
                    &turn,
                    AgentTurnState::Failed,
                    origin,
                )?;
                self.integration
                    .runtime_metrics_mut()
                    .record_agent_turn_finished(AgentTurnState::Failed);
                self.agent_turn_ledger_mut()
                    .finish_turn(&turn.turn_id, AgentTurnState::Failed)?;
                self.reconcile_active_turn_sleep_inhibition();
                self.append_agent_trace_turn_transition(
                    &turn,
                    turn.state,
                    AgentTurnState::Failed,
                    "pane_shutdown_without_shell_session",
                )?;
                self.clear_terminal_agent_turn_runtime_state(&turn.turn_id)?;
                if !pane_present {
                    self.retire_subagent_cleanup_pane_binding(&turn.pane_id);
                    self.agent_shell_store_mut().remove_session(&turn.pane_id);
                }
            }
            self.append_close_lifecycle_event(
                EventKind::AgentStatus,
                format!(
                    r#"{{"pane_id":"{}","agent_prompt_turn":"{}","state":"failed","reason":"{}"}}"#,
                    json_escape(&turn.pane_id),
                    json_escape(&turn.turn_id),
                    json_escape(reason)
                ),
                origin,
            )?;
            failed = failed.saturating_add(1);
        }
        for pane_id in pane_ids {
            self.mark_pane_closing(*pane_id);
        }
        self.start_ready_agent_turns()?;
        Ok(failed)
    }

    /// Closes every live subagent pane descended from one parent agent.
    ///
    /// # Parameters
    /// - `parent_agent_id`: Agent id whose child delegation tree should close.
    /// - `reason`: Human-readable shutdown reason used in trace/status events.
    pub(crate) fn close_subagent_descendants_for_parent_agent(
        &mut self,
        parent_agent_id: &str,
        reason: &str,
    ) -> Result<usize> {
        self.close_subagent_descendants_for_parent_agent_with_origin(
            parent_agent_id,
            reason,
            PaneCloseLifecycleOrigin::Ordinary,
        )
    }

    pub(super) fn close_subagent_descendants_for_parent_agent_with_origin(
        &mut self,
        parent_agent_id: &str,
        reason: &str,
        origin: PaneCloseLifecycleOrigin,
    ) -> Result<usize> {
        let Some(conversation_id) = parent_agent_id
            .strip_prefix("agent-")
            .and_then(|pane| self.agent_shell_store().get(pane))
            .map(|shell| shell.session_id.clone())
        else {
            return Ok(0);
        };
        self.close_subagent_descendants_for_parent_conversation_with_origin(
            parent_agent_id,
            &conversation_id,
            reason,
            origin,
        )
    }

    /// Closes only exact live cleanup obligations for an expected current
    /// parent conversation. Late callbacks cannot adopt a replacement binding;
    /// fenced original children remain obligations of the same native owner.
    pub(crate) fn close_subagent_descendants_for_parent_conversation(
        &mut self,
        parent_agent_id: &str,
        expected_conversation_id: &str,
        reason: &str,
    ) -> Result<usize> {
        self.close_subagent_descendants_for_parent_conversation_with_origin(
            parent_agent_id,
            expected_conversation_id,
            reason,
            PaneCloseLifecycleOrigin::Ordinary,
        )
    }

    fn close_subagent_descendants_for_parent_conversation_with_origin(
        &mut self,
        parent_agent_id: &str,
        expected_conversation_id: &str,
        reason: &str,
        origin: PaneCloseLifecycleOrigin,
    ) -> Result<usize> {
        if parent_agent_id
            .strip_prefix("agent-")
            .and_then(|pane| self.agent_shell_store().get(pane))
            .is_none_or(|shell| shell.session_id != expected_conversation_id)
        {
            return Ok(0);
        }
        let descendants = self.subagent_cleanup_descendant_agent_ids(parent_agent_id, None);
        if descendants.is_empty() {
            return Ok(0);
        }
        let primary_client_id = self.session.layout_owner_client_id().cloned();
        let mut closed = 0usize;
        for agent_id in descendants {
            // A prior child's settlement may have changed a later binding.
            // Revalidate before signals, layout mutation, or missing-pane cleanup.
            if !self
                .subagent_cleanup_descendant_agent_ids(parent_agent_id, None)
                .contains(&agent_id)
            {
                continue;
            }
            let Some(pane_id) = runtime_agent_pane_id(&agent_id) else {
                self.deregister_macro_managed_subagent(&agent_id);
                self.remove_subagent_authority_state(&agent_id);
                continue;
            };
            let pane_id_string = pane_id.to_string();
            if runtime_pane_by_id(&self.session, &pane_id_string).is_ok() {
                let params = format!(
                    r#"{{"pane_id":"{}","force":true}}"#,
                    json_escape(&pane_id_string)
                );
                if let Some(primary_client_id) = &primary_client_id {
                    self.dispatch_runtime_pane_close_for_settlement_with_origin(
                        primary_client_id,
                        &params,
                        origin,
                    )?;
                } else {
                    self.close_runtime_owned_subagent_pane_for_pane_settlement(
                        &pane_id_string,
                        origin,
                    )?;
                }
                closed = closed.saturating_add(1);
                self.append_close_lifecycle_event(
                    EventKind::AgentStatus,
                    format!(
                        r#"{{"pane_id":"{}","agent_id":"{}","state":"closed","reason":"parent_agent_closed","parent_agent_id":"{}","detail":"{}"}}"#,
                        json_escape(&pane_id_string),
                        json_escape(&agent_id),
                        json_escape(parent_agent_id),
                        json_escape(reason)
                    ),
                    origin,
                )?;
            } else {
                self.cleanup_removed_pane_runtime_state_with_origin(&pane_id_string, origin)?;
            }
        }
        Ok(closed)
    }

    /// Reports structural ancestry only for the existing cycle-safety oracle.
    /// Destructive production cleanup uses exact live ownership instead.
    ///
    /// # Parameters
    /// - `lineage`: Child lineage to walk upward.
    /// - `ancestor_agent_id`: Candidate ancestor agent id.
    #[cfg(test)]
    pub(crate) fn subagent_lineage_has_ancestor(
        &self,
        lineage: &super::super::service_state::RuntimeSubagentLineage,
        ancestor_agent_id: &str,
    ) -> bool {
        let mut current_parent = lineage.parent_agent_id.as_str();
        let mut visited = std::collections::BTreeSet::new();
        while !current_parent.is_empty() {
            if !visited.insert(current_parent) {
                return false;
            }
            let Some(parent_lineage) = self.agent.subagent_lineage.get(current_parent) else {
                break;
            };
            current_parent = parent_lineage.parent_agent_id.as_str();
        }
        visited.contains(ancestor_agent_id)
    }
}
