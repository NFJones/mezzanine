//! Synchronous provider result application used by deterministic tests.

use super::super::RuntimeSessionService;
#[cfg(test)]
use super::super::completion::CompletionSettlementDisposition;
#[cfg(test)]
use super::super::outcome::RuntimeTerminalActionObservations;
#[cfg(test)]
use super::super::{
    AgentTurnExecution, AgentTurnRecord, AgentTurnState, EventKind, ModelProfile,
    ModelTokenUsageKey, Result, TaskState, current_unix_millis, json_escape,
    runtime_agent_execution_failure_error, runtime_agent_execution_prompt_display_lines,
    runtime_agent_turn_state_name, runtime_execution_ready_for_provider_continuation,
};

impl RuntimeSessionService {
    /// Runs the apply agent provider execution operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    #[cfg(test)]
    pub(crate) fn apply_agent_provider_execution(
        &mut self,
        turn: &AgentTurnRecord,
        model_profile: &ModelProfile,
        provider_id: &str,
        execution: AgentTurnExecution,
    ) -> Result<AgentTurnExecution> {
        self.apply_agent_provider_execution_with_owner(
            turn,
            model_profile,
            provider_id,
            None,
            execution,
        )
    }

    /// Applies a synchronous provider execution with proven native ownership.
    #[cfg(test)]
    pub(crate) fn apply_agent_provider_execution_with_owner(
        &mut self,
        turn: &AgentTurnRecord,
        model_profile: &ModelProfile,
        provider_id: &str,
        provider_owner: Option<mez_agent::ProviderContinuityOwner>,
        mut execution: AgentTurnExecution,
    ) -> Result<AgentTurnExecution> {
        if self.subagent_descendant_is_fenced(&turn.agent_id) {
            return Err(super::super::MezError::forbidden(
                "fenced subagent descendant cannot apply provider execution after parent conversation replacement",
            ));
        }
        let turn_id = turn.turn_id.as_str();
        if self
            .agent_shell_store()
            .get(&turn.pane_id)
            .is_none_or(|session| session.session_id != turn.conversation_id)
        {
            return Err(super::super::MezError::invalid_state(
                "agent provider execution conversation no longer owns pane",
            ));
        }
        let joined_coordination = self.begin_joined_coordination_response(turn, &execution)?;
        if joined_coordination || self.parent_has_pending_joined_tasks(turn_id) {
            execution.final_turn = false;
            execution.terminal_state = super::super::runtime_agent_turn_state_from_action_results(
                &execution.action_results,
                false,
            );
        }
        self.clear_observed_input_compaction_fence(&turn.turn_id);
        self.scope_provider_execution_action_ids(turn, &mut execution)?;
        if mez_agent::outcome::runtime_execution_has_apply_patch_action(&execution) {
            self.record_agent_loop_apply_patch_for_turn(turn_id);
        }
        self.append_provider_request_audit(turn, model_profile, provider_id, "succeeded")?;
        let response_action_count = execution
            .response
            .action_batch
            .as_ref()
            .map(|batch| batch.actions.len())
            .unwrap_or(0);
        self.append_agent_trace_turn_event(
            &turn.pane_id,
            &turn.turn_id,
            &format!(
                "provider_response received provider={} terminal_state={} action_count={} final={}",
                provider_id,
                runtime_agent_turn_state_name(execution.terminal_state),
                response_action_count,
                execution.final_turn
            ),
        )?;
        self.publish_runtime_agent_objective_for_response(turn, &execution);
        let token_usage_key =
            ModelTokenUsageKey::new(model_profile.provider.clone(), model_profile.model.clone());
        for (key, usage) in &execution.routing_token_usage_by_model {
            self.integration
                .runtime_metrics_mut()
                .record_provider_token_usage(*usage, *usage, key);
        }
        self.record_agent_provider_token_usage_by_model(
            &turn.pane_id,
            &execution.routing_token_usage_by_model,
        );
        self.integration
            .runtime_metrics_mut()
            .record_provider_response(
                &execution.response,
                execution.latest_response_usage,
                &token_usage_key,
            );
        self.record_agent_provider_token_usage_with_profile(
            &turn.pane_id,
            execution.response.usage,
            execution.latest_response_usage,
            Some(model_profile),
        );
        self.record_agent_provider_quota_usage(&turn.pane_id, &execution.response.quota_usage);
        self.append_agent_trace_maap_response(
            turn,
            &execution.response,
            execution.latest_response_usage,
        )?;
        self.ingest_provider_log(
            &turn.pane_id,
            &turn.turn_id,
            super::super::presentation::RuntimeProviderLogInput::Settled(&execution),
        )?;
        self.append_agent_execution_chronology_for_provider(
            turn,
            &execution,
            provider_owner.as_ref(),
        )?;
        self.record_agent_copy_output(turn, &execution);
        let mut terminal_observations = RuntimeTerminalActionObservations::default();
        terminal_observations.observe(&execution);
        if self.agent_turn_is_human_paused(turn_id) {
            return self.retain_human_paused_execution(
                turn,
                execution,
                terminal_observations.results(),
            );
        }
        let skill_actions_executed =
            self.execute_running_skill_actions_for_turn(turn, &mut execution)?;
        terminal_observations.observe(&execution);
        let message_actions_executed =
            self.execute_running_message_actions_for_turn(turn, &mut execution);
        terminal_observations.observe(&execution);
        let message_actions_executed = message_actions_executed.map_err(|error| {
            self.retain_settled_results_after_application_error(
                turn_id,
                &execution,
                terminal_observations.results(),
                error,
            )
        })?;
        let network_actions_executed = 0usize;
        let _mcp_discovery_actions_executed =
            self.execute_running_mcp_discovery_actions_for_turn(turn, &mut execution)?;
        terminal_observations.observe(&execution);
        let _list_agents_actions_executed =
            self.execute_running_list_agents_actions_for_turn(turn, &mut execution)?;
        terminal_observations.observe(&execution);
        let mcp_actions_executed =
            self.execute_running_mcp_actions_for_turn(turn, &mut execution)?;
        terminal_observations.observe(&execution);
        let spawn_actions_executed =
            self.execute_running_spawn_actions_for_turn(turn, &mut execution)?;
        terminal_observations.observe(&execution);
        // A live joined child may precede asynchronous filesystem siblings.
        // Retain its exact admitted source now so ordered publication can pass
        // its waiting slot without waiting for the child to finish first.
        self.retain_joined_parent_execution(turn, &execution)?;
        let _close_agent_actions_executed =
            self.execute_running_close_agent_actions_for_turn(turn, &mut execution)?;
        terminal_observations.observe(&execution);
        let config_actions_executed =
            self.execute_running_config_change_actions_for_turn(turn, &mut execution)?;
        terminal_observations.observe(&execution);
        let memory_actions_executed =
            self.execute_running_memory_actions_for_turn(turn, &mut execution)?;
        terminal_observations.observe(&execution);
        self.publish_skipped_issue_actions(turn, &mut execution)?;
        let _issue_actions_executed =
            self.execute_running_issue_actions_for_turn(turn, &mut execution)?;
        terminal_observations.observe(&execution);
        let shell_actions_dispatched =
            self.dispatch_running_shell_actions_to_panes(turn, &mut execution)?;
        terminal_observations.observe(&execution);
        if self.agent_provider_failure_is_refused(&turn.turn_id) {
            self.commit_settled_action_results_context(
                &turn.turn_id,
                terminal_observations.results(),
            )?;
            return Ok(execution);
        }
        let committed = if !terminal_observations.results().is_empty() {
            self.commit_settled_action_results_context(
                &turn.turn_id,
                terminal_observations.results(),
            )?
        } else {
            0
        };
        let inline_replay = self.capture_settled_inline_replay(turn, &execution, committed)?;
        self.append_agent_trace_maap_action_results(
            &turn.pane_id,
            &turn.turn_id,
            "action_results",
            &execution.action_results,
        )?;
        self.record_runtime_agent_patch_results_for_turn(turn, &execution);
        self.settle_unstarted_action_siblings(turn, &mut execution)?;
        if execution.terminal_state == AgentTurnState::Failed {
            let error = runtime_agent_execution_failure_error(&execution);
            self.append_provider_request_failure_audit(turn, model_profile, provider_id, &error)?;
        }
        if execution.terminal_state == AgentTurnState::Blocked {
            self.apply_permission_request_hooks_for_execution(turn, &mut execution)?;
        }
        self.finalize_settled_outbound_message_previews(&turn.pane_id, &turn.turn_id, &execution)
            .map_err(|error| {
                self.retain_settled_results_after_application_error(
                    turn_id,
                    &execution,
                    terminal_observations.results(),
                    error,
                )
            })?;
        self.present_agent_action_outcomes_to_terminal_buffer(&turn.pane_id, &execution)?;
        let failure_feedback = self.settle_agent_failure_feedback_for_correction(
            turn,
            &mut execution,
            "provider_execution_failed_action",
        )?;
        self.present_settled_inline_execution(turn, &execution, inline_replay.as_ref())?;
        let mut persisted_transcript_entries = 0usize;
        if failure_feedback == CompletionSettlementDisposition::Queued {
            self.agent_turn_executions_mut().remove(turn_id);
        } else if failure_feedback == CompletionSettlementDisposition::Retained {
            // A group already retains its exact original source/backing. Never
            // overwrite a newer current-map group with that retained execution.
            // The no-group coalesced destination owns the current Running
            // execution and late-bound canonical feedback instead.
            if !self.completion_owns_transcript_policy(turn_id) {
                self.agent_turn_executions_mut()
                    .insert(turn_id.to_string(), execution.clone());
            }
        } else if execution.terminal_state == AgentTurnState::Blocked {
            persisted_transcript_entries =
                self.persist_runtime_agent_turn_execution_transcript(turn, &execution)?;
            self.queue_blocked_approvals_for_execution(turn, &execution)?;
            self.agent_turn_executions_mut()
                .insert(turn_id.to_string(), execution.clone());
            let _ = self.agent.agent_scheduler.block_running(turn_id);
            self.append_agent_trace_turn_event(
                &turn.pane_id,
                turn_id,
                "scheduler running -> blocked reason=approval_required",
            )?;
            self.agent.pending_agent_provider_tasks.remove(turn_id);
            self.append_agent_trace_turn_event(
                &turn.pane_id,
                turn_id,
                "provider_task removed reason=blocked_waiting_approval",
            )?;
            self.agent_turn_ledger_mut()
                .finish_turn(turn_id, AgentTurnState::Blocked)?;
            self.reconcile_active_turn_sleep_inhibition();
            self.append_agent_trace_turn_transition(
                turn,
                turn.state,
                AgentTurnState::Blocked,
                "approval_required",
            )?;
            self.emit_subagent_task_status(
                turn,
                TaskState::Blocked,
                None,
                "subagent task blocked pending approval",
            )?;
            self.start_ready_agent_turns()?;
        } else if execution.terminal_state != AgentTurnState::Running {
            self.append_agent_trace_turn_event(
                &turn.pane_id,
                turn_id,
                &format!(
                    "provider_execution terminal_state={} reason=action_results_settled",
                    runtime_agent_turn_state_name(execution.terminal_state)
                ),
            )?;
            persisted_transcript_entries =
                self.persist_runtime_agent_turn_execution_transcript(turn, &execution)?;
            self.emit_subagent_task_result_for_execution(turn, &execution)?;
            if !self.complete_routed_presentation(turn_id, execution.terminal_state)? {
                self.complete_running_agent_turn_and_start_ready(
                    turn,
                    execution.terminal_state,
                    "provider_execution_settled",
                )?;
            }
        } else {
            let waiting_for_peer_message = execution.action_results.iter().any(|result| {
                result.action_type == "wait" && result.status == mez_agent::ActionStatus::Running
            });
            let waiting_for_joined_subagents = self
                .execution_waiting_for_live_joined_subagents(turn_id, &execution)
                || (self.parent_has_pending_joined_tasks(turn_id)
                    && runtime_execution_ready_for_provider_continuation(&execution)
                    && !self.joined_coordination_batch_continues(turn_id, &execution));
            let waiting_for_message_storage = self.message_completion_pending(turn_id);
            if waiting_for_peer_message
                || waiting_for_joined_subagents
                || waiting_for_message_storage
            {
                if waiting_for_joined_subagents {
                    self.retain_joined_parent_execution(turn, &execution)?;
                }
                self.agent_turn_executions_mut()
                    .insert(turn_id.to_string(), execution.clone());
                if self.execution_waiting_for_live_joined_subagents(turn_id, &execution) {
                    let group = super::provider_log_execution_group_id(&execution)?;
                    self.reserve_completion_group(turn_id, &group)?;
                }
                self.agent.agent_scheduler.wait_running(turn_id)?;
                self.append_agent_trace_turn_event(
                    &turn.pane_id,
                    turn_id,
                    if waiting_for_peer_message {
                        "scheduler running -> waiting reason=peer_message_wait capacity=released"
                    } else if waiting_for_message_storage {
                        "scheduler running -> waiting reason=message_storage capacity=released"
                    } else {
                        "scheduler running -> waiting reason=waiting_for_subagents capacity=released"
                    },
                )?;
                self.agent.pending_agent_provider_tasks.remove(turn_id);
                self.append_agent_trace_turn_event(
                    &turn.pane_id,
                    turn_id,
                    if waiting_for_peer_message {
                        "provider_task removed reason=peer_message_wait"
                    } else if waiting_for_message_storage {
                        "provider_task removed reason=message_storage"
                    } else {
                        "provider_task removed reason=waiting_for_subagents"
                    },
                )?;
                self.agent_turn_ledger_mut()
                    .finish_turn(turn_id, AgentTurnState::Blocked)?;
                if waiting_for_peer_message {
                    let now_ms = current_unix_millis();
                    self.park_agent_turn_deadline(turn_id, now_ms);
                    self.record_request_stall_park(turn_id, now_ms);
                }
                self.joined_coordination_response_parked(turn_id);
                self.reconcile_active_turn_sleep_inhibition();
                self.append_agent_trace_turn_transition(
                    turn,
                    turn.state,
                    AgentTurnState::Blocked,
                    if waiting_for_peer_message {
                        "peer_message_wait"
                    } else {
                        "waiting_for_subagents"
                    },
                )?;
                self.append_agent_status_text_to_terminal_buffer(
                    &turn.pane_id,
                    if waiting_for_peer_message {
                        "agent: waiting for MMP peer message"
                    } else {
                        "agent: waiting for subagents to finish"
                    },
                )?;
                if !waiting_for_peer_message {
                    self.emit_subagent_task_status(
                        turn,
                        TaskState::Blocked,
                        None,
                        "subagent task waiting for child subagents",
                    )?;
                }
                self.start_ready_agent_turns()?;
                if waiting_for_peer_message {
                    self.deliver_pending_runtime_agent_messages(current_unix_millis())?;
                }
            } else if runtime_execution_ready_for_provider_continuation(&execution)
                && !self.defer_agent_provider_for_observed_input_limit(
                    turn,
                    model_profile,
                    execution.latest_response_usage,
                    &execution.request,
                )?
            {
                if self.parent_has_pending_joined_tasks(turn_id) {
                    self.agent_turn_executions_mut()
                        .insert(turn_id.to_string(), execution.clone());
                    self.admit_completion_provider_continuation(turn_id)?;
                } else {
                    self.agent
                        .pending_agent_provider_tasks
                        .insert(turn_id.to_string());
                }
                self.append_agent_trace_turn_event(
                    &turn.pane_id,
                    turn_id,
                    "provider_task queued reason=ready_for_provider_continuation",
                )?;
            }
            if !waiting_for_peer_message && !waiting_for_joined_subagents {
                self.agent_turn_executions_mut()
                    .insert(turn_id.to_string(), execution.clone());
            }
            self.append_agent_trace_turn_event(
                &turn.pane_id,
                turn_id,
                &format!(
                    "execution stored state=running pending_shell_dispatch={} ready_for_provider_continuation={}",
                    self.execution_has_pending_shell_dispatch(turn_id, &execution),
                    runtime_execution_ready_for_provider_continuation(&execution)
                ),
            )?;
        }
        let reported_state = if failure_feedback == CompletionSettlementDisposition::Retained {
            self.agent_turn_ledger()
                .turn(turn_id)
                .filter(|current| {
                    current.agent_id == turn.agent_id
                        && current.pane_id == turn.pane_id
                        && current.conversation_id == turn.conversation_id
                        && (!self.completion_owns_transcript_policy(turn_id)
                            || self.completion_settlement_binding_current(turn_id))
                        && self
                            .agent_shell_store()
                            .get(&turn.pane_id)
                            .is_some_and(|session| {
                                session.session_id == turn.conversation_id
                                    && session.running_turn_id.as_deref() == Some(turn_id)
                            })
                })
                .ok_or_else(|| {
                    super::super::MezError::invalid_state(
                        "retained provider turn no longer owns lifecycle reporting",
                    )
                })?
                .state
        } else {
            execution.terminal_state
        };
        self.append_lifecycle_event(
            EventKind::AgentStatus,
            format!(
                r#"{{"pane_id":"{}","agent_prompt_turn":"{}","state":"{}","provider":"{}","action_results":{},"shell_actions_dispatched":{},"transcript_entries":{}}}"#,
                json_escape(&turn.pane_id),
                json_escape(turn_id),
                runtime_agent_turn_state_name(reported_state),
                json_escape(provider_id),
                execution.action_results.len(),
                shell_actions_dispatched
                    .saturating_add(mcp_actions_executed)
                    .saturating_add(skill_actions_executed)
                    .saturating_add(network_actions_executed)
                    .saturating_add(message_actions_executed)
                    .saturating_add(spawn_actions_executed)
                    .saturating_add(config_actions_executed)
                    .saturating_add(memory_actions_executed),
                persisted_transcript_entries
            ),
        )?;
        if failure_feedback != CompletionSettlementDisposition::Retained {
            self.set_agent_prompt_display_lines_if_pane_present(
                &turn.pane_id,
                runtime_agent_execution_prompt_display_lines(
                    turn_id,
                    provider_id,
                    &execution,
                    shell_actions_dispatched
                        .saturating_add(mcp_actions_executed)
                        .saturating_add(skill_actions_executed)
                        .saturating_add(network_actions_executed)
                        .saturating_add(message_actions_executed)
                        .saturating_add(spawn_actions_executed)
                        .saturating_add(config_actions_executed)
                        .saturating_add(memory_actions_executed),
                    persisted_transcript_entries,
                ),
            )?;
        }
        Ok(execution)
    }
}
