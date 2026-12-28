//! Asynchronous provider result application for runtime completion events.

use super::super::completion::CompletionSettlementDisposition;
use super::super::outcome::RuntimeTerminalActionObservations;
use super::super::{
    AgentTurnExecution, AgentTurnRecord, AgentTurnState, ModelProfile, ModelTokenUsageKey, Result,
    RuntimeSessionService, TaskState, current_unix_millis, json_escape,
    runtime_agent_execution_failure_error, runtime_agent_execution_prompt_display_lines,
    runtime_agent_turn_state_from_action_results, runtime_agent_turn_state_name,
    runtime_execution_ready_for_provider_continuation,
};
use super::response_continuation::{
    ConfigContinuation, ResponseContinuation, RetainedSearchSuffix, SearchSuffixWorkspace,
    SpawnContinuation,
};
use crate::runtime::{RuntimeAgentProviderPersistenceOutcome, RuntimeAgentProviderPersistenceWork};

/// Actor completion policy, separate from provider response and execution identity.
pub(super) struct ProviderExecutionApplyOptions {
    /// External actions cross the supervised worker boundary rather than running inline.
    pub(super) defer_external_actions: bool,
    /// Exact issued-request expense was already consumed before content acceptance.
    pub(super) usage_settled: bool,
}

impl RuntimeSessionService {
    /// Drives the production actor result owner with an already planned test
    /// completion, without issuing a provider call or bypassing settlement.
    #[cfg(test)]
    pub(crate) async fn apply_agent_provider_execution_async_for_tests(
        &mut self,
        turn: &AgentTurnRecord,
        profile: &ModelProfile,
        execution: AgentTurnExecution,
    ) -> Result<AgentTurnExecution> {
        self.apply_agent_provider_execution_async(
            turn,
            profile,
            &profile.provider,
            None,
            execution,
            ProviderExecutionApplyOptions {
                defer_external_actions: true,
                usage_settled: false,
            },
        )
        .await
    }

    /// Runs the apply agent provider execution async operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    pub(super) async fn apply_agent_provider_execution_async(
        &mut self,
        turn: &AgentTurnRecord,
        model_profile: &ModelProfile,
        provider_id: &str,
        provider_owner: Option<mez_agent::ProviderContinuityOwner>,
        mut execution: AgentTurnExecution,
        options: ProviderExecutionApplyOptions,
    ) -> Result<AgentTurnExecution> {
        let ProviderExecutionApplyOptions {
            defer_external_actions,
            usage_settled,
        } = options;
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
        if !usage_settled {
            self.record_agent_provider_token_usage_by_model(
                &turn.pane_id,
                &execution.routing_token_usage_by_model,
            );
        }
        self.integration
            .runtime_metrics_mut()
            .record_provider_response(
                &execution.response,
                execution.latest_response_usage,
                &token_usage_key,
            );
        if usage_settled {
            self.record_agent_latest_context_usage(
                &turn.conversation_id,
                execution.latest_response_usage,
                Some(model_profile),
            );
        } else {
            self.record_agent_provider_token_usage_with_profile(
                &turn.pane_id,
                execution.response.usage,
                execution.latest_response_usage,
                Some(model_profile),
            );
        }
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
        let continuation = ResponseContinuation {
            turn: turn.clone(),
            model_profile: model_profile.clone(),
            provider_id: provider_id.to_owned(),
            execution,
            observations: terminal_observations,
            defer_external_actions,
            search_workspace: None,
        };
        if self.agent_turn_is_human_paused(&turn.turn_id) {
            return self.retain_human_paused_execution(
                turn,
                continuation.execution,
                continuation.observations.results(),
            );
        }
        // Avoid polling a skill-phase trampoline for ordinary action batches.
        // Boxing a future limits its stored size, not the depth of its poll chain.
        use super::super::metadata_effects::RuntimeMetadataEffectFamily;
        let family = if RuntimeMetadataEffectFamily::Skills.has_evidence(&continuation.execution) {
            RuntimeMetadataEffectFamily::Skills
        } else if self.needs_inline_message_claims(&continuation.execution) {
            RuntimeMetadataEffectFamily::InlineMessages
        } else {
            return Box::pin(self.resume_agent_provider_execution_after_skills(
                continuation,
                0,
                false,
            ))
            .await;
        };
        Box::pin(self.resume_agent_provider_execution_at_metadata(continuation, 0, family)).await
    }

    pub(super) fn needs_inline_message_claims(&self, execution: &AgentTurnExecution) -> bool {
        self.runtime_budget_assembly_enabled()
            && !self.stored_message_actions_enabled()
            && execution.terminal_state == mez_agent::AgentTurnState::Running
            && super::super::metadata_effects::RuntimeMetadataEffectFamily::InlineMessages
                .has_evidence(execution)
    }

    /// Continues after the original skill family, without re-ingesting it.
    pub(super) async fn resume_agent_provider_execution_after_skills(
        &mut self,
        continuation: ResponseContinuation,
        actions_executed: usize,
        inline_messages_claimed: bool,
    ) -> Result<AgentTurnExecution> {
        use super::super::metadata_effects::RuntimeMetadataEffectFamily;
        let ResponseContinuation {
            turn: retained_turn,
            model_profile: retained_profile,
            provider_id: retained_provider,
            mut execution,
            observations: mut terminal_observations,
            defer_external_actions,
            search_workspace,
        } = continuation;
        let turn = &retained_turn;
        let turn_id = turn.turn_id.as_str();
        if self.agent_turn_is_human_paused(turn_id) {
            return self.retain_human_paused_execution(
                turn,
                execution,
                terminal_observations.results(),
            );
        }
        let expected = self.metadata_suffix_predecessor(turn, &execution)?;
        let message_actions_executed = if inline_messages_claimed {
            self.finish_message_action_family(turn, &mut execution, true)
                .map(|()| 0)
        } else {
            self.execute_running_message_actions_for_turn(turn, &mut execution)
        };
        terminal_observations.observe(&execution);
        self.observe_retained_config_suffix(turn_id, &execution, &terminal_observations);
        let message_actions_executed =
            self.settle_metadata_suffix_step(turn, expected, &execution, message_actions_executed);
        let message_actions_executed = message_actions_executed.map_err(|error| {
            self.retain_settled_results_after_application_error(
                turn_id,
                &execution,
                terminal_observations.results(),
                error,
            )
        })?;
        let expected = self.metadata_suffix_predecessor(turn, &execution)?;
        let network_actions_executed = if defer_external_actions {
            self.queue_running_network_actions_for_turn(turn, &mut execution)
        } else {
            self.execute_running_network_actions_for_turn_async(turn, &mut execution)
                .await
        };
        terminal_observations.observe(&execution);
        self.observe_retained_config_suffix(turn_id, &execution, &terminal_observations);
        let network_actions_executed =
            self.settle_metadata_suffix_step(turn, expected, &execution, network_actions_executed)?;
        let count = actions_executed
            .saturating_add(message_actions_executed)
            .saturating_add(network_actions_executed);
        let response = ResponseContinuation {
            turn: retained_turn,
            model_profile: retained_profile,
            provider_id: retained_provider,
            execution,
            observations: terminal_observations,
            defer_external_actions,
            search_workspace,
        };
        if !RuntimeMetadataEffectFamily::McpDiscovery.has_evidence(&response.execution)
            && !RuntimeMetadataEffectFamily::AgentDiscovery.has_evidence(&response.execution)
        {
            return Box::pin(self.resume_agent_provider_execution_after_metadata(response, count))
                .await;
        }
        // A new discovery family captures a fresh nonclone pass; a completed
        // earlier owner must never replace it or consume its future grant.
        if self
            .agent
            .retained_metadata_continuations
            .get(&response.turn.turn_id)
            .is_some_and(|source| {
                matches!(
                    source.family,
                    RuntimeMetadataEffectFamily::Skills
                        | RuntimeMetadataEffectFamily::InlineMessages
                )
            })
        {
            self.agent
                .retained_metadata_continuations
                .remove(&response.turn.turn_id);
        }
        Box::pin(self.resume_agent_provider_execution_at_metadata(
            response,
            count,
            super::super::metadata_effects::RuntimeMetadataEffectFamily::McpDiscovery,
        ))
        .await
    }

    /// Consumes the original suffix after both metadata family positions.
    /// This cannot reenter accounting, chronology, skills, messages or network.
    pub(super) async fn resume_agent_provider_execution_after_metadata(
        &mut self,
        response: ResponseContinuation,
        actions_before_metadata: usize,
    ) -> Result<AgentTurnExecution> {
        let ResponseContinuation {
            turn: retained_turn,
            model_profile: retained_profile,
            provider_id: retained_provider,
            mut execution,
            observations: mut terminal_observations,
            defer_external_actions,
            search_workspace,
        } = response;
        let turn = &retained_turn;
        let model_profile = &retained_profile;
        let provider_id = retained_provider.as_str();
        let expected = self.metadata_suffix_predecessor(turn, &execution)?;
        let mcp_actions_executed = if defer_external_actions
            || (execution.terminal_state == AgentTurnState::Blocked
                && Self::network_batch_has_search(&execution))
        {
            self.queue_running_mcp_actions_for_turn(turn, &mut execution)
        } else {
            self.execute_running_mcp_actions_for_turn_async(turn, &mut execution)
                .await
        };
        terminal_observations.observe(&execution);
        self.observe_retained_config_suffix(&turn.turn_id, &execution, &terminal_observations);
        let mcp_actions_executed =
            self.settle_metadata_suffix_step(turn, expected, &execution, mcp_actions_executed)?;
        let actions_before_spawn = actions_before_metadata.saturating_add(mcp_actions_executed);
        if execution.terminal_state == AgentTurnState::Blocked
            && Self::network_batch_has_search(&execution)
            && execution.action_results.iter().any(|slot| {
                slot.status == super::super::ActionStatus::Running
                    && (matches!(
                        slot.action_type,
                        "spawn_agent"
                            | "close_agent"
                            | "memory_search"
                            | "memory_store"
                            | "issue_add"
                            | "issue_update"
                            | "issue_query"
                            | "issue_delete"
                    ) || (matches!(slot.action_type, "shell_command" | "config_change")
                        && execution.action_results.iter().any(|sibling| {
                            sibling.status == super::super::ActionStatus::Blocked
                                && sibling.action_type == "shell_command"
                        })
                        && (slot.action_type == "config_change"
                            || self.action_result_is_inactive_pending_shell_sibling(
                                &turn.turn_id,
                                slot,
                            ))))
            })
        {
            let id = turn.turn_id.clone();
            if self.agent.retained_search_suffixes.contains_key(&id) {
                return Err(super::super::MezError::conflict(
                    "original search suffix already retained",
                ));
            }
            self.agent.retained_search_suffixes.insert(
                id,
                Box::new(RetainedSearchSuffix {
                    workspace: self.search_suffix_workspace(turn),
                    source: SpawnContinuation {
                        response: ResponseContinuation {
                            turn: retained_turn.clone(),
                            model_profile: retained_profile.clone(),
                            provider_id: retained_provider.clone(),
                            execution: execution.clone(),
                            observations: terminal_observations.clone(),
                            defer_external_actions,
                            search_workspace: None,
                        },
                        actions_before_spawn,
                        prepared_fork: None,
                    },
                }),
            );
            return Box::pin(self.finalize_agent_provider_execution_after_persistence(
                turn,
                model_profile,
                provider_id,
                execution,
                terminal_observations,
                actions_before_spawn,
            ))
            .await;
        }
        Box::pin(
            self.resume_agent_provider_execution_at_spawn(SpawnContinuation {
                response: ResponseContinuation {
                    turn: retained_turn,
                    model_profile: retained_profile,
                    provider_id: retained_provider,
                    execution,
                    observations: terminal_observations,
                    defer_external_actions,
                    search_workspace,
                },
                actions_before_spawn,
                prepared_fork: None,
            }),
        )
        .await
    }

    /// Resumes the original spawn phase, deferring durable fork history to
    /// its read-only worker before any child allocation.
    async fn resume_agent_provider_execution_at_spawn(
        &mut self,
        mut continuation: SpawnContinuation,
    ) -> Result<AgentTurnExecution> {
        let response = &continuation.response;
        let turn = &response.turn;
        if self.agent_turn_is_human_paused(&turn.turn_id) {
            let response = continuation.response;
            return self.retain_human_paused_execution(
                &response.turn,
                response.execution,
                response.observations.results(),
            );
        }
        if response
            .search_workspace
            .as_deref()
            .is_some_and(|original| original != &self.search_suffix_workspace(turn))
        {
            return Err(super::super::MezError::conflict(
                "retained search suffix workspace or store destination changed before spawn phase",
            ));
        }
        let execution = &response.execution;
        let needs_fork = continuation.prepared_fork.is_none()
            && execution.terminal_state == AgentTurnState::Running
            && execution
                .response
                .action_batch
                .as_ref()
                .is_some_and(|batch| {
                    batch.actions.iter().any(|action| {
                        matches!(
                            action.payload,
                            super::super::AgentActionPayload::SpawnAgent {
                                session_mode: Some(mez_agent::SubagentSessionMode::Fork),
                                ..
                            }
                        ) && execution.action_results.iter().any(|result| {
                            result.action_id == action.id
                                && result.status == super::super::ActionStatus::Running
                        })
                    })
                });
        if response.defer_external_actions
            && self.persistence.provider_settlement_uses_adapter()
            && needs_fork
            && let Some(read) = self.prepare_subagent_fork_read_work(&turn.agent_id)?
        {
            let generation = self.queue_provider_settlement_phase(
                turn,
                &response.model_profile,
                &response.provider_id,
                execution,
                &response.observations,
                continuation.actions_before_spawn,
                Some(crate::runtime::agent_state::RuntimeProviderForkRead {
                    read,
                    search_workspace: response.search_workspace.clone(),
                }),
                None,
            )?;
            if let Some(source) = self
                .agent
                .retained_metadata_continuations
                .get_mut(&turn.turn_id)
            {
                source.fork_generation = Some(generation);
            }
            return Ok(continuation.response.execution);
        }
        if self.runtime_budget_assembly_enabled()
            && continuation.response.execution.terminal_state == AgentTurnState::Running
            && super::super::metadata_effects::RuntimeMetadataEffectFamily::SpawnAgents
                .has_evidence(&continuation.response.execution)
        {
            return self
                .resume_agent_provider_execution_at_spawn_claim(continuation)
                .await;
        }
        let (count, claim_close) = self.apply_spawn_and_prepare_close(&mut continuation)?;
        if claim_close {
            return self
                .resume_agent_provider_execution_at_close_claim(continuation.response, count)
                .await;
        }
        Box::pin(
            self.resume_agent_provider_execution_at_config(ConfigContinuation {
                response: continuation.response,
                actions_before_config: count,
                config: None,
            }),
        )
        .await
    }

    /// Run the synchronous prefix without storing its execution snapshots in
    /// the async poll frame. Only the original continuation crosses the yield.
    fn apply_spawn_and_prepare_close(
        &mut self,
        continuation: &mut SpawnContinuation,
    ) -> Result<(usize, bool)> {
        let response = &mut continuation.response;
        let turn = &response.turn;
        let turn_id = turn.turn_id.as_str();
        let execution = &mut response.execution;
        let observations = &mut response.observations;
        use super::super::metadata_effects::RuntimeMetadataEffectFamily;
        let claim_close = self.runtime_budget_assembly_enabled()
            && (execution.terminal_state == AgentTurnState::Running
                || self.search_local_suffix_owns_capacity(turn, execution))
            && RuntimeMetadataEffectFamily::CloseAgents.has_evidence(execution);
        if claim_close {
            // A stored send can own the canonical prefix before the first
            // metadata pass exists. A missing group-owned source is also an
            // integrity failure and must be rejected before spawning.
            self.ensure_completion_settlement_source_current(turn, execution)?;
        }
        let expected =
            if claim_close && let Some(current) = self.agent_turn_executions().get(turn_id) {
                if current != execution {
                    return Err(super::super::MezError::invalid_state(
                        "spawn before close differs from canonical execution",
                    ));
                }
                Some(execution.clone())
            } else {
                self.metadata_suffix_predecessor(turn, execution)?
            };
        let spawn_actions_executed = self.execute_running_spawn_actions_for_turn_with_fork(
            turn,
            execution,
            continuation
                .prepared_fork
                .as_ref()
                .map(|(read, snapshot)| (read, snapshot)),
        );
        observations.observe(execution);
        self.observe_retained_config_suffix(turn_id, execution, observations);
        let spawn_actions_executed =
            self.settle_metadata_suffix_step(turn, expected, execution, spawn_actions_executed)?;
        let count = continuation
            .actions_before_spawn
            .saturating_add(spawn_actions_executed);
        self.apply_post_spawn_suffix(response, count, claim_close)
    }

    pub(super) async fn resume_agent_provider_execution_after_claimed_spawn(
        &mut self,
        mut response: ResponseContinuation,
        count: usize,
    ) -> Result<AgentTurnExecution> {
        let claim_close = self.finish_claimed_spawn_prefix(&mut response, count)?;
        let (count, claim_close) = claim_close;
        if claim_close {
            return self
                .resume_agent_provider_execution_at_close_claim(response, count)
                .await;
        }
        Box::pin(
            self.resume_agent_provider_execution_at_config(ConfigContinuation {
                response,
                actions_before_config: count,
                config: None,
            }),
        )
        .await
    }

    fn finish_claimed_spawn_prefix(
        &mut self,
        response: &mut ResponseContinuation,
        count: usize,
    ) -> Result<(usize, bool)> {
        let turn = &response.turn;
        let execution = &mut response.execution;
        let expected = self.metadata_suffix_predecessor(turn, execution)?;
        let result = self.finish_spawn_action_family(turn, execution);
        response.observations.observe(execution);
        self.observe_retained_config_suffix(&turn.turn_id, execution, &response.observations);
        self.settle_metadata_suffix_step(turn, expected, execution, result.map(|()| 0))?;
        let claim_close = super::super::metadata_effects::RuntimeMetadataEffectFamily::CloseAgents
            .has_evidence(execution);
        self.apply_post_spawn_suffix(response, count, claim_close)
    }

    fn apply_post_spawn_suffix(
        &mut self,
        response: &mut ResponseContinuation,
        count: usize,
        claim_close: bool,
    ) -> Result<(usize, bool)> {
        let turn = &response.turn;
        let turn_id = turn.turn_id.as_str();
        let execution = &mut response.execution;
        let observations = &mut response.observations;
        // Capture the actual joined source before later asynchronous siblings
        // settle; its waiting result must not block their ordered publication.
        self.retain_joined_parent_execution(turn, execution)?;
        let expected = self.metadata_suffix_predecessor(turn, execution)?;
        if claim_close
            && (execution.terminal_state == AgentTurnState::Running
                || self.search_local_suffix_owns_capacity(turn, execution))
        {
            // The preceding family (including one retained across a fork read)
            // has published its settled prefix. Only the new close pass owns
            // the next action; it must not inherit the earlier writer grant.
            self.agent.retained_metadata_continuations.remove(turn_id);
            return Ok((count, true));
        }
        let close_agent_actions_executed =
            self.execute_running_close_agent_actions_for_turn(turn, execution);
        observations.observe(execution);
        self.observe_retained_config_suffix(turn_id, execution, observations);
        let close_agent_actions_executed = self.settle_metadata_suffix_step(
            turn,
            expected,
            execution,
            close_agent_actions_executed,
        )?;
        Ok((count.saturating_add(close_agent_actions_executed), false))
    }

    /// Capture the exact predecessor before a post-metadata executor mutates
    /// it. A newer or foreign canonical execution is not an adoption witness.
    pub(super) fn metadata_suffix_predecessor(
        &self,
        turn: &AgentTurnRecord,
        execution: &AgentTurnExecution,
    ) -> Result<Option<AgentTurnExecution>> {
        if !self
            .agent
            .retained_metadata_continuations
            .contains_key(&turn.turn_id)
            && !self.completion_owns_transcript_policy(&turn.turn_id)
        {
            return Ok(None);
        }
        if self.agent_turn_executions().get(&turn.turn_id) != Some(execution) {
            return Err(super::super::MezError::invalid_state(
                "metadata suffix differs from canonical execution",
            ));
        }
        self.ensure_completion_settlement_source_current(turn, execution)?;
        Ok(Some(execution.clone()))
    }

    /// Retain the actual partial result even on an executor error. Publication
    /// still requires the captured predecessor; its failure is not a reason to
    /// replace the earlier executor error or to repeat the action.
    pub(super) fn settle_metadata_suffix_step(
        &mut self,
        turn: &AgentTurnRecord,
        expected: Option<AgentTurnExecution>,
        execution: &AgentTurnExecution,
        executed: Result<usize>,
    ) -> Result<usize> {
        let publication = match expected {
            Some(expected) if &expected != execution => {
                self.publish_config_phase_execution(turn, &expected, execution)
            }
            _ => Ok(()),
        };
        let executed = executed?;
        publication?;
        Ok(executed)
    }

    /// Reports exact retained progress, not permission to dispatch its suffix.
    pub(crate) fn retained_config_continuation_turn_ids(&self) -> impl Iterator<Item = &String> {
        self.agent
            .retained_config_continuations
            .keys()
            .chain(self.agent.retained_metadata_continuations.keys())
            .chain(self.agent.retained_search_suffixes.keys())
    }

    pub(crate) fn retained_config_continuation_owns_turn(&self, turn_id: &str) -> bool {
        self.agent
            .retained_config_continuations
            .contains_key(turn_id)
            || self.agent.retained_search_suffixes.contains_key(turn_id)
            || self
                .agent
                .retained_metadata_continuations
                .contains_key(turn_id)
    }

    /// Withdraw only the parked phase for this response, after canonical
    /// failure settlement proves that its remaining slots will not run.
    pub(in crate::runtime::agent) fn retire_failed_search_suffix(
        &mut self,
        execution: &AgentTurnExecution,
    ) -> Result<()> {
        if self.retained_search_suffix_matches(execution)? {
            self.agent
                .retained_search_suffixes
                .remove(&execution.request.turn_id);
        }
        Ok(())
    }

    pub(in crate::runtime::agent) fn retained_search_suffix_matches(
        &self,
        execution: &AgentTurnExecution,
    ) -> Result<bool> {
        let Some(source) = self
            .agent
            .retained_search_suffixes
            .get(&execution.request.turn_id)
        else {
            return Ok(false);
        };
        let original = &source.source.response.execution;
        Ok(original.request == execution.request
            && original.response.action_batch == execution.response.action_batch
            && super::provider_log_execution_group_id(original)?
                == super::provider_log_execution_group_id(execution)?)
    }

    pub(super) fn search_suffix_workspace(&self, turn: &AgentTurnRecord) -> SearchSuffixWorkspace {
        let config_root = self.integration.config_root().map(ToOwned::to_owned);
        let issue_database = config_root
            .as_ref()
            .map(|root| super::super::issues::runtime_issue_database_path(self, root));
        let issue_project = config_root
            .as_ref()
            .map(|root| super::super::issues::issue_action_project(self, turn, root));
        SearchSuffixWorkspace {
            directory: self.agent_effective_working_directory(&turn.pane_id),
            config_root,
            issue_database,
            issue_project,
            memory_scopes: self.memory_action_search_scopes(turn),
        }
    }

    /// Only the local families this suffix originally parked may precede an
    /// exact dependent pane prompt. Keep its slot Blocked throughout.
    pub(in crate::runtime::agent) fn search_local_suffix_eligible(
        execution: &AgentTurnExecution,
    ) -> bool {
        use super::super::ActionStatus;
        execution.terminal_state == AgentTurnState::Blocked
            && Self::network_batch_has_search(execution)
            && execution
                .action_results
                .iter()
                .all(|slot| match slot.status {
                    ActionStatus::Blocked => slot.action_type == "shell_command",
                    ActionStatus::Running => matches!(
                        slot.action_type,
                        "close_agent"
                            | "memory_search"
                            | "memory_store"
                            | "issue_add"
                            | "issue_update"
                            | "issue_query"
                            | "issue_delete"
                    ),
                    _ => slot.is_terminal() && !slot.is_error,
                })
    }

    /// Local dispatch may advance only after the original prompt was recorded
    /// and the exact blocked turn reacquired its scheduler slot.
    pub(in crate::runtime::agent) fn search_local_suffix_owns_capacity(
        &self,
        turn: &AgentTurnRecord,
        execution: &AgentTurnExecution,
    ) -> bool {
        Self::search_local_suffix_eligible(execution)
            && !self.search_batch_has_independent_prompt(&turn.turn_id, execution)
            && self.agent.agent_scheduler.running_turns().any(|work| {
                work.turn_id == turn.turn_id
                    && work.agent_id == turn.agent_id
                    && work.conversation_id == turn.conversation_id
            })
    }

    /// The parked suffix can precede dependent pane approval, but cannot
    /// consume a prompt, issue external work, or start a new provider request.
    fn retained_search_suffix_ready(&self, turn_id: &str, source: &RetainedSearchSuffix) -> bool {
        let original = &source.source.response.turn;
        self.agent_turn_ledger().turn(turn_id).is_some_and(|turn| {
            matches!(
                turn.state,
                AgentTurnState::Running | AgentTurnState::Blocked
            ) && turn.agent_id == original.agent_id
                && turn.pane_id == original.pane_id
                && turn.conversation_id == original.conversation_id
                && self
                    .agent_shell_store()
                    .get(&turn.pane_id)
                    .is_some_and(|session| {
                        session.session_id == turn.conversation_id
                            && session.running_turn_id.as_deref() == Some(turn_id)
                    })
        }) && (self
            .agent
            .agent_scheduler
            .running_turns()
            .any(|work| work.turn_id == turn_id)
            || self
                .agent
                .agent_scheduler
                .blocked_turns()
                .any(|work| work.turn_id == turn_id))
            && self.session.layout_owner_client_id().is_some()
            && !self.agent_turn_is_human_paused(turn_id)
            && !self.agent_provider_failure_is_refused(turn_id)
            && !self
                .agent
                .pending_agent_provider_persistence
                .contains(turn_id)
            && self.search_suffix_publication_ready(turn_id)
            && self
                .agent_turn_executions()
                .get(turn_id)
                .is_some_and(|execution| {
                    (execution.terminal_state == AgentTurnState::Running
                        && execution.action_results.iter().all(|slot| {
                            slot.status != super::super::ActionStatus::Blocked
                                && (!matches!(
                                    slot.action_type,
                                    "web_search" | "fetch_url" | "mcp_call"
                                ) || slot.is_terminal())
                        }))
                        || ((Self::search_local_suffix_eligible(execution)
                            || self.parked_search_effect_conflicts_with_pane(execution))
                            && execution
                                .action_results
                                .iter()
                                .filter(|slot| slot.status == super::super::ActionStatus::Blocked)
                                .all(|slot| {
                                    self.has_original_pending_search_pane_prompt(
                                        original, execution, slot,
                                    )
                                }))
                })
    }

    /// A joined child or another pane command can need the very capacity or
    /// writer that the dependent approval is waiting for. Refuse only work
    /// that has not issued and is still owned by the original parked response.
    fn parked_search_effect_conflicts_with_pane(&self, execution: &AgentTurnExecution) -> bool {
        execution.terminal_state == AgentTurnState::Blocked
            && execution.action_results.iter().any(|slot| {
                slot.status == super::super::ActionStatus::Blocked
                    && slot.action_type == "shell_command"
            })
            && execution
                .action_results
                .iter()
                .any(|slot| self.parked_search_conflicting_action(execution, slot))
            && execution.action_results.iter().all(|slot| {
                !matches!(slot.action_type, "web_search" | "fetch_url" | "mcp_call")
                    || slot.is_terminal()
            })
    }

    fn parked_search_conflicting_action(
        &self,
        execution: &AgentTurnExecution,
        slot: &super::super::ActionResult,
    ) -> bool {
        slot.status == super::super::ActionStatus::Running
            // The matching parked response is still before spawn and config;
            // neither slot can have obtained its effect claim from this pass.
            && (matches!(slot.action_type, "spawn_agent" | "config_change")
                || self.action_result_is_inactive_pending_shell_sibling(
                    &execution.request.turn_id,
                    slot,
                ))
    }

    fn reject_parked_search_conflicting_actions(
        &mut self,
        mut original: SpawnContinuation,
    ) -> Result<SpawnContinuation> {
        use super::super::{ActionResult, ActionStatus, MezError};
        let response = &mut original.response;
        let before = response.execution.clone();
        let batch =
            before.response.action_batch.as_ref().ok_or_else(|| {
                MezError::invalid_state("parked search suffix has no action batch")
            })?;
        for slot in &mut response.execution.action_results {
            if self.parked_search_conflicting_action(&before, slot) {
                let action = batch
                    .actions
                    .iter()
                    .find(|action| {
                        action.id == slot.action_id && action.action_type() == slot.action_type
                    })
                    .ok_or_else(|| {
                        MezError::invalid_state("parked search sibling lost its original action")
                    })?;
                let (code, message) = match slot.action_type {
                    "spawn_agent" => (
                        "invalid_params",
                        "submit spawn_agent separately from a search batch awaiting pane approval",
                    ),
                    "config_change" => (
                        "invalid_params",
                        "submit config_change separately from a search batch awaiting pane approval",
                    ),
                    _ => (
                        "search_pane_sibling_not_started",
                        "submit shell work separately from a search batch awaiting a dependent pane approval",
                    ),
                };
                *slot = ActionResult::failed(
                    &response.turn,
                    action,
                    ActionStatus::Failed,
                    code,
                    message,
                )?;
            }
        }
        self.adopt_completion_canonical_transition(&response.turn, &before, &response.execution)?;
        response.observations.observe(&response.execution);
        Ok(original)
    }

    pub(crate) fn retained_search_suffix_recovery_needed(&self) -> bool {
        self.agent
            .retained_search_suffixes
            .iter()
            .any(|(id, source)| self.retained_search_suffix_ready(id, source))
    }

    /// Detached owners need no poll until attachment; stale binding/ledger
    /// owners still need retirement. Human Pause never supplies resume authority.
    pub(crate) fn retained_config_continuation_recovery_needed(&self) -> bool {
        self.retained_search_suffix_recovery_needed()
            || self
                .agent
                .retained_metadata_continuations
                .values()
                .any(|source| {
                    let turn = &source.response.turn;
                    (self
                        .agent_provider_persistence_generation(&turn.turn_id)
                        .is_none()
                        || self.budget_persistence_claim_is_quiescent(&turn.turn_id))
                        && !self.retained_config_binding_current(turn)
                })
            || self
                .agent
                .retained_config_continuations
                .iter()
                .any(|(id, source)| {
                    !self.retained_config_binding_current(&source.response.turn)
                        || (self.session.layout_owner_client_id().is_some()
                            && !self.agent_turn_is_human_paused(id)
                            && !self.agent_provider_failure_is_refused(id))
                })
    }

    pub(super) fn retained_config_binding_current(&self, original: &AgentTurnRecord) -> bool {
        self.agent_turn_ledger()
            .turn(&original.turn_id)
            .is_some_and(|current| {
                (current.state == AgentTurnState::Running
                    || (current.state == AgentTurnState::Blocked
                        && (self.agent_turn_is_human_paused(&original.turn_id)
                            || self.agent_provider_failure_is_refused(&original.turn_id))))
                    && current.agent_id == original.agent_id
                    && current.pane_id == original.pane_id
                    && current.conversation_id == original.conversation_id
            })
            && self
                .agent_shell_store()
                .get(&original.pane_id)
                .is_some_and(|session| session.session_id == original.conversation_id)
    }

    /// Positive unissued custody for explicit human supersession. The caller
    /// publishes the original prefix before withdrawing this owner.
    pub(in crate::runtime::agent) fn retained_config_continuation_source(
        &self,
        turn_id: &str,
    ) -> Option<(AgentTurnExecution, Vec<super::super::ActionResult>)> {
        let response = if let Some(source) = self.agent.retained_config_continuations.get(turn_id) {
            &source.response
        } else {
            &self
                .agent
                .retained_metadata_continuations
                .get(turn_id)?
                .response
        };
        Some((
            response.execution.clone(),
            response.observations.results().to_vec(),
        ))
    }

    /// Injects one cleanup failure while retaining the original source.
    #[cfg(test)]
    pub(crate) fn fail_retained_config_cleanup_for_tests(&mut self, turn_id: &str) {
        self.agent.retained_config_cleanup_failure_for_tests = Some(turn_id.to_owned());
    }

    /// Reattachment consumes the original suffix once through authoritative
    /// async actor reconciliation. Cache divergence refuses dispatch; binding
    /// loss interrupts only the original turn, never its replacement pane.
    pub(crate) async fn resume_retained_config_continuations(&mut self) -> Result<usize> {
        let metadata_retired = self.reconcile_retained_metadata_continuations()?;
        let search_ids = self
            .agent
            .retained_search_suffixes
            .keys()
            .cloned()
            .collect::<Vec<_>>();
        let mut resumed = metadata_retired;
        for id in search_ids {
            let Some(source) = self.agent.retained_search_suffixes.get(&id) else {
                continue;
            };
            if !self.retained_search_suffix_ready(&id, source) {
                continue;
            }
            let current = self.agent_turn_executions()[&id].clone();
            let original = source.source.response.turn.clone();
            let profile = source.source.response.model_profile.clone();
            let provider = source.source.response.provider_id.clone();
            let validation = self
                .ensure_completion_settlement_source_current(&original, &current)
                .and_then(|()| {
                    if !self.retained_search_suffix_matches(&current)? {
                        return Err(super::super::MezError::conflict(
                            "retained search suffix differs from the original response",
                        ));
                    }
                    Ok(())
                });
            if validation.is_ok()
                && self
                    .agent
                    .agent_scheduler
                    .blocked_turns()
                    .any(|work| work.turn_id == id)
            {
                match self.agent.agent_scheduler.requeue_blocked(&id) {
                    Ok(_) => self.start_ready_agent_turns()?,
                    Err(error)
                        if error.kind() == mez_agent::scheduler::SchedulerErrorKind::QueueFull =>
                    {
                        self.start_ready_agent_turns_with_blocked_fallback(None, Some(&id))?
                    }
                    Err(error) => return Err(error.into()),
                };
                if !self
                    .agent
                    .agent_scheduler
                    .running_turns()
                    .any(|work| work.turn_id == id)
                {
                    continue;
                }
            }
            let Some(parked) = self.agent.retained_search_suffixes.remove(&id) else {
                continue;
            };
            let RetainedSearchSuffix {
                mut source,
                workspace,
            } = *parked;
            let result = match validation {
                Ok(()) if self.search_suffix_workspace(&original) != workspace => {
                    Err(super::super::MezError::conflict(
                        "retained search suffix workspace or store destination changed",
                    ))
                }
                Ok(()) => {
                    source.response.observations.observe(&current);
                    source.response.execution = current;
                    source.response.search_workspace = Some(Box::new(workspace));
                    if let Some(turn) = self.agent_turn_ledger().turn(&id) {
                        source.response.turn = turn.clone();
                    }
                    if self.parked_search_effect_conflicts_with_pane(&source.response.execution) {
                        match self.reject_parked_search_conflicting_actions(source) {
                            Ok(source) => {
                                let response = source.response;
                                Box::pin(self.finalize_agent_provider_execution_after_persistence(
                                    &response.turn,
                                    &response.model_profile,
                                    &response.provider_id,
                                    response.execution,
                                    response.observations,
                                    source.actions_before_spawn,
                                ))
                                .await
                            }
                            Err(error) => Err(error),
                        }
                    } else {
                        Box::pin(self.resume_agent_provider_execution_at_spawn(source)).await
                    }
                }
                Err(error) => Err(error),
            };
            if let Err(error) = result {
                self.fail_agent_turn_after_provider_completion_application_error(
                    &original,
                    &provider,
                    Some(&profile),
                    &error,
                );
            }
            resumed = resumed.saturating_add(1);
        }
        let ids = self
            .agent
            .retained_config_continuations
            .keys()
            .cloned()
            .collect::<Vec<_>>();
        for id in ids {
            let source = &self.agent.retained_config_continuations[&id];
            let original = source.response.turn.clone();
            let generation = self.agent_provider_persistence_generation(&id);
            if generation.is_some() && !self.budget_persistence_claim_is_quiescent(&id) {
                continue;
            }
            if !self.retained_config_binding_current(&original) {
                if let Some(current) = self.agent_turn_ledger().turn(&id).cloned()
                    && matches!(
                        current.state,
                        AgentTurnState::Running | AgentTurnState::Blocked
                    )
                    && current.conversation_id == original.conversation_id
                    && current.agent_id == original.agent_id
                    && current.pane_id == original.pane_id
                {
                    #[cfg(test)]
                    if self
                        .agent
                        .retained_config_cleanup_failure_for_tests
                        .as_deref()
                        == Some(id.as_str())
                    {
                        self.agent.retained_config_cleanup_failure_for_tests = None;
                        return Err(super::super::MezError::invalid_state(
                            "injected retained config cleanup failure",
                        ));
                    }
                    let _ = self.agent.agent_scheduler.cancel(&id);
                    self.finish_agent_turn_without_shell_session(
                        &current,
                        AgentTurnState::Interrupted,
                    )?;
                }
                if let Some(generation) = generation {
                    self.retire_queued_provider_settlement(&id, generation);
                    self.clear_agent_provider_persistence_generation(&id, generation);
                }
                self.agent.retained_config_continuations.remove(&id);
                resumed = resumed.saturating_add(1);
                continue;
            }
            if self.session.layout_owner_client_id().is_none()
                || self.agent_turn_is_human_paused(&id)
                || self.agent_provider_failure_is_refused(&id)
            {
                continue;
            }
            let validation = if self.agent_turn_ledger().turn(&id).is_some_and(|current| {
                current.deadline_at_unix_millis > 0
                    && current_unix_millis() >= current.deadline_at_unix_millis
                    // A collected original denial parks the ledger timestamp
                    // until fresh observation restores the excluded interval.
                    // Keep canonical validation below active during that hold.
                    && !self.budget_persistence_is_numerically_held(&id)
            }) {
                Err(super::super::MezError::invalid_state(
                    "retained config suffix exceeded its original turn deadline",
                ))
            } else if self.agent_turn_executions().get(&id) != Some(&source.response.execution) {
                Err(super::super::MezError::invalid_state(
                    "retained config suffix differs from canonical execution",
                ))
            } else {
                self.ensure_completion_settlement_source_current(
                    &original,
                    &source.response.execution,
                )
            }
            .and_then(|()| self.validate_config_phase_approval(source))
            .and_then(|()| {
                if generation.is_none()
                    && source
                        .config
                        .as_ref()
                        .is_some_and(|config| config.approval.is_some())
                {
                    return Err(super::super::MezError::invalid_state(
                        "approved config lost its original persistence phase",
                    ));
                }
                Ok(())
            });
            if let Err(error) = validation {
                if let Some(source) = self.agent.retained_config_continuations.remove(&id) {
                    self.retain_config_phase_error(source, &error);
                }
                continue;
            }
            if generation.is_some() {
                continue;
            }
            // Actor serialization makes the checked remove exclusive. The
            // original is moved, never reconstructed from canonical projections.
            let Some(mut source) = self.agent.retained_config_continuations.remove(&id) else {
                continue;
            };
            if let Some(current) = self.agent_turn_ledger().turn(&id) {
                source.response.turn.deadline_at_unix_millis = current.deadline_at_unix_millis;
            }
            let profile = source.response.model_profile.clone();
            let provider = source.response.provider_id.clone();
            if let Err(error) =
                Box::pin(self.resume_agent_provider_execution_at_config(source)).await
            {
                self.fail_agent_turn_after_provider_completion_application_error(
                    &original,
                    &provider,
                    Some(&profile),
                    &error,
                );
            }
            resumed = resumed.saturating_add(1);
        }
        Ok(resumed)
    }

    /// Consumes only the config/persistence/shell suffix. Detached custody is
    /// installed before any of those effects; earlier families never reenter.
    pub(super) async fn resume_agent_provider_execution_at_config(
        &mut self,
        continuation: ConfigContinuation,
    ) -> Result<AgentTurnExecution> {
        if self.runtime_budget_assembly_enabled()
            && continuation.config.as_ref().map_or(
                continuation.response.execution.terminal_state == AgentTurnState::Running,
                |config| config.family_is_eligible(),
            )
            && continuation
                .response
                .execution
                .action_results
                .iter()
                .any(|result| {
                    result.action_type == "config_change"
                        && result.status == super::super::ActionStatus::Running
                })
        {
            return Box::pin(self.enter_budget_config_continuation(continuation)).await;
        }
        let turn_id = &continuation.response.turn.turn_id;
        if self.session.layout_owner_client_id().is_none()
            && continuation.response.execution.terminal_state == AgentTurnState::Running
            && continuation
                .response
                .execution
                .action_results
                .iter()
                .any(|result| {
                    result.action_type == "config_change"
                        && result.status == super::super::ActionStatus::Running
                })
        {
            if self
                .agent
                .retained_config_continuations
                .contains_key(turn_id)
            {
                return Err(super::super::MezError::conflict(
                    "original config suffix is already retained",
                ));
            }
            let execution = continuation.response.execution.clone();
            if let Some(expected) = self.agent_turn_executions().get(turn_id).cloned() {
                self.adopt_completion_canonical_transition(
                    &continuation.response.turn,
                    &expected,
                    &execution,
                )?;
            }
            self.agent_turn_executions_mut()
                .insert(turn_id.clone(), execution.clone());
            self.agent
                .retained_config_continuations
                .insert(turn_id.clone(), continuation);
            return Ok(execution);
        }
        let ConfigContinuation {
            response:
                ResponseContinuation {
                    turn: retained_turn,
                    model_profile: retained_profile,
                    provider_id: retained_provider,
                    mut execution,
                    observations: mut terminal_observations,
                    defer_external_actions,
                    search_workspace,
                },
            actions_before_config,
            config,
        } = continuation;
        let turn = &retained_turn;
        let turn_id = turn.turn_id.as_str();
        if self.agent_turn_is_human_paused(turn_id) {
            return self.retain_human_paused_execution(
                turn,
                execution,
                terminal_observations.results(),
            );
        }
        let mut config =
            config.unwrap_or_else(|| Self::begin_config_effect_execution(turn.clone(), execution));
        if self.runtime_budget_assembly_enabled() && !config.next_budget_effect()?.is_empty() {
            return self.retain_budget_config_phase(ConfigContinuation {
                response: ResponseContinuation {
                    turn: retained_turn,
                    model_profile: retained_profile,
                    provider_id: retained_provider,
                    execution: config.execution().clone(),
                    observations: terminal_observations,
                    defer_external_actions,
                    search_workspace,
                },
                actions_before_config,
                config: Some(config),
            });
        }
        // Disabled assembly preserves the legacy synchronous family drain.
        let mut config_actions_executed = 0usize;
        loop {
            let executed = self.execute_next_config_effect(&mut config)?;
            terminal_observations.observe(config.execution());
            config_actions_executed = config_actions_executed.saturating_add(executed);
            if executed == 0 {
                break;
            }
        }
        execution = config.into_execution();
        self.resume_agent_provider_execution_after_config(
            ResponseContinuation {
                turn: retained_turn,
                model_profile: retained_profile,
                provider_id: retained_provider,
                execution,
                observations: terminal_observations,
                defer_external_actions,
                search_workspace,
            },
            actions_before_config.saturating_add(config_actions_executed),
        )
        .await
    }

    /// The original config pass remains with its caller until this fallible
    /// suffix transfers to another owner or completes. Never rebuild that pass.
    pub(super) async fn resume_agent_provider_execution_after_config(
        &mut self,
        response: ResponseContinuation,
        actions_executed_before_persistence: usize,
    ) -> Result<AgentTurnExecution> {
        let ResponseContinuation {
            turn: retained_turn,
            model_profile: retained_profile,
            provider_id: retained_provider,
            mut execution,
            observations: mut terminal_observations,
            defer_external_actions,
            search_workspace,
        } = response;
        let turn = &retained_turn;
        let turn_id = turn.turn_id.as_str();
        let model_profile = &retained_profile;
        let provider_id = retained_provider.as_str();
        #[cfg(test)]
        self.take_config_phase_fault_for_tests(turn_id, "suffix")?;
        let persistence_actions_pending = (execution.terminal_state == AgentTurnState::Running
            || self.search_local_suffix_owns_capacity(turn, &execution))
            && super::persistence::persistence_action_pending(&execution, false);
        if persistence_actions_pending
            && search_workspace
                .as_deref()
                .is_some_and(|original| original != &self.search_suffix_workspace(turn))
        {
            return Err(super::super::MezError::conflict(
                "retained search suffix workspace or store destination changed before persistence",
            ));
        }
        if defer_external_actions
            && self.persistence.provider_settlement_uses_adapter()
            && persistence_actions_pending
        {
            let config_root = self.integration.config_root().map(ToOwned::to_owned);
            let memory_store = config_root.as_ref().map(|root| {
                crate::storage::memory::PersistentMemoryStore::under_config_root(root.clone())
            });
            let issue_store = config_root.as_ref().map(|root| {
                crate::storage::issues::IssueStore::from_database_path(
                    super::super::issues::runtime_issue_database_path(self, root),
                )
            });
            let issue_project = config_root
                .as_ref()
                .map(|root| super::super::issues::issue_action_project(self, turn, root))
                .unwrap_or_default();
            let (generation, issuance) = self.mark_agent_provider_persistence_phase(turn_id);
            let work = RuntimeAgentProviderPersistenceWork {
                phase: crate::runtime::agent_state::RuntimeProviderPersistencePhase::Worker,
                issuance,
                #[cfg(test)]
                panic_at_effect_for_tests: None,
                budget_claim: None,
                turn: turn.clone(),
                generation,
                model_profile: model_profile.clone(),
                provider_id: provider_id.to_string(),
                execution: execution.clone(),
                fork_read: None,
                bookkeeping_read: None,
                memory_enabled: self.runtime_persistent_memory_enabled(),
                memory_store,
                memory_scopes: self.memory_action_search_scopes(turn),
                memory_default_ttl_days: self.runtime_memory_default_ttl_days(),
                issues_enabled: super::super::issues::runtime_issues_enabled(self),
                issue_store,
                issue_project,
                issue_family_started: false,
                issue_query_freshness: self
                    .agent
                    .agent_turn_issue_query_freshness
                    .get(turn_id)
                    .cloned()
                    .unwrap_or_default(),
                actions_executed_before_persistence,
                settled_action_results_before_persistence: terminal_observations.results().to_vec(),
            };
            #[cfg(test)]
            self.take_config_phase_fault_for_tests(turn_id, "persistence")?;
            self.queue_provider_persistence_work(work)?;
            self.append_agent_trace_turn_event(
                &turn.pane_id,
                turn_id,
                "provider persistence queued reason=memory_or_issue_actions",
            )?;
            return Ok(execution);
        }
        let expected = self.metadata_suffix_predecessor(turn, &execution)?;
        let memory_result = self.execute_running_memory_actions_for_turn(turn, &mut execution);
        terminal_observations.observe(&execution);
        self.observe_retained_config_suffix(turn_id, &execution, &terminal_observations);
        let memory_actions_executed =
            self.settle_metadata_suffix_step(turn, expected, &execution, memory_result)?;
        self.publish_skipped_issue_actions(turn, &mut execution)?;
        let expected = self.metadata_suffix_predecessor(turn, &execution)?;
        let issue_result = self.execute_running_issue_actions_for_turn(turn, &mut execution);
        terminal_observations.observe(&execution);
        self.observe_retained_config_suffix(turn_id, &execution, &terminal_observations);
        let _issue_actions_executed =
            self.settle_metadata_suffix_step(turn, expected, &execution, issue_result)?;
        self.finalize_agent_provider_execution_after_persistence(
            turn,
            model_profile,
            provider_id,
            execution,
            terminal_observations,
            actions_executed_before_persistence.saturating_add(memory_actions_executed),
        )
        .await
    }

    /// Queues a fork-only phase under the existing persistence generation lease.
    #[allow(clippy::too_many_arguments)]
    fn queue_provider_settlement_phase(
        &mut self,
        turn: &AgentTurnRecord,
        model_profile: &ModelProfile,
        provider_id: &str,
        execution: &AgentTurnExecution,
        observations: &RuntimeTerminalActionObservations,
        actions_before_spawn: usize,
        fork_read: Option<crate::runtime::agent_state::RuntimeProviderForkRead>,
        bookkeeping_read: Option<crate::runtime::RuntimeBookkeepingTranscriptReadWork>,
    ) -> Result<u64> {
        let (generation, issuance) = self.mark_agent_provider_persistence_phase(&turn.turn_id);
        let work = RuntimeAgentProviderPersistenceWork {
            phase: crate::runtime::agent_state::RuntimeProviderPersistencePhase::Worker,
            issuance,
            #[cfg(test)]
            panic_at_effect_for_tests: None,
            budget_claim: None,
            turn: turn.clone(),
            generation,
            model_profile: model_profile.clone(),
            provider_id: provider_id.to_string(),
            execution: execution.clone(),
            fork_read,
            bookkeeping_read,
            memory_enabled: false,
            memory_store: None,
            memory_scopes: Vec::new(),
            memory_default_ttl_days: 0,
            issues_enabled: false,
            issue_store: None,
            issue_project: String::new(),
            issue_family_started: false,
            issue_query_freshness: Default::default(),
            actions_executed_before_persistence: actions_before_spawn,
            settled_action_results_before_persistence: observations.results().to_vec(),
        };
        self.queue_provider_persistence_work(work)?;
        Ok(generation)
    }

    /// Applies checked fork history or settled memory/issue results at their family boundary.
    pub(super) async fn apply_agent_provider_persistence_outcome(
        &mut self,
        outcome: RuntimeAgentProviderPersistenceOutcome,
    ) -> Result<AgentTurnExecution> {
        let RuntimeAgentProviderPersistenceOutcome {
            issuance: _,
            duplicate_delivery: _,
            withdrawn_delivery: _,
            execution_failure: _,
            context,
            turn,
            generation,
            model_profile,
            provider_id,
            mut execution,
            fork_read,
            fork_snapshot,
            bookkeeping_read,
            bookkeeping_history,
            memory_results,
            issue_results,
            issue_query_freshness,
            issue_records_changed,
            actions_executed_before_persistence,
            settled_action_results_before_persistence,
        } = outcome;
        if let Some(read) = bookkeeping_read {
            let (history, sequence) = bookkeeping_history.ok_or_else(|| {
                super::super::MezError::invalid_state("bookkeeping outcome has no checked history")
            })?;
            let entries = self.persist_runtime_agent_turn_execution_transcript_with_read(
                &turn,
                &execution,
                Some((read, history, sequence)),
            )?;
            return self.finish_agent_provider_execution_state(
                &turn,
                &model_profile,
                &provider_id,
                execution,
                actions_executed_before_persistence,
                entries,
                // Only declined terminal work may enter bookkeeping. Retained
                // group/archive duties are owned by their separate settlement.
                CompletionSettlementDisposition::Declined,
            );
        }
        let batch = execution.response.action_batch.clone().ok_or_else(|| {
            super::super::MezError::invalid_state(
                "provider persistence outcome has no action batch",
            )
        })?;
        let mut terminal_observations = RuntimeTerminalActionObservations::default();
        terminal_observations.observe_results(&settled_action_results_before_persistence);
        if let Some(crate::runtime::agent_state::RuntimeProviderForkRead {
            read,
            search_workspace,
        }) = fork_read
        {
            let id = turn.turn_id.clone();
            let metadata_owner = self.agent.retained_metadata_continuations.get(&id);
            if metadata_owner.is_some_and(|source| {
                source.fork_generation != Some(generation) || source.response.execution != execution
            }) {
                return Err(super::super::MezError::invalid_state(
                    "fork outcome differs from retained metadata suffix",
                ));
            }
            let snapshot = fork_snapshot
                .ok_or_else(|| {
                    super::super::MezError::invalid_state(
                        "fork settlement outcome has no checked snapshot",
                    )
                })?
                .map_err(super::super::MezError::invalid_state);
            #[cfg(test)]
            if self
                .take_config_phase_fault_for_tests(&id, "fork_canonical_loss")
                .is_err()
            {
                // Simulate loss of the live row, not retirement of its group.
                assert_eq!(
                    self.agent_turn_executions_mut().remove(&id),
                    Some(execution.clone())
                );
            }
            let result = Box::pin(self.resume_agent_provider_execution_at_spawn(
                SpawnContinuation {
                    response: ResponseContinuation {
                        turn,
                        model_profile,
                        provider_id,
                        execution,
                        observations: terminal_observations,
                        defer_external_actions: true,
                        search_workspace,
                    },
                    actions_before_spawn: actions_executed_before_persistence,
                    prepared_fork: Some((read, snapshot)),
                },
            ))
            .await;
            if result.is_ok()
                && self
                    .agent
                    .retained_metadata_continuations
                    .get(&id)
                    .is_some_and(|source| source.fork_generation == Some(generation))
            {
                self.agent.retained_metadata_continuations.remove(&id);
            }
            return result;
        }
        let expected = execution.clone();
        let memory_actions_executed = memory_results.len();
        for (index, result) in memory_results {
            let pending = execution.action_results.get(index).ok_or_else(|| {
                super::super::MezError::invalid_state(
                    "provider memory result index is outside execution results",
                )
            })?;
            let action = batch
                .actions
                .iter()
                .find(|action| action.id == pending.action_id)
                .cloned()
                .ok_or_else(|| {
                    super::super::MezError::invalid_state(
                        "provider memory result does not match an action",
                    )
                })?;
            if !self.queue_ordered_provider_header(&turn.pane_id, &execution, &action)? {
                self.append_agent_status_text_to_terminal_buffer(
                    &turn.pane_id,
                    &format!(
                        "agent: {}",
                        super::super::runtime_agent_action_summary(&action)
                            .unwrap_or_else(|| "memory action".to_string())
                    ),
                )?;
            }
            let audit_outcome = format!("{:?}", result.status).to_ascii_lowercase();
            self.append_agent_memory_action_audit(&turn, &action, &audit_outcome)?;
            execution.action_results[index] = result;
            self.flush_ordered_provider_headers(&turn.pane_id, &execution)?;
        }
        execution.terminal_state = runtime_agent_turn_state_from_action_results(
            &execution.action_results,
            execution.final_turn,
        );
        terminal_observations.observe(&execution);
        if execution.terminal_state == AgentTurnState::Running
            || Self::search_local_suffix_eligible(&execution)
            || context
                .as_ref()
                .is_some_and(|context| context.issue_family_started)
        {
            for (index, result) in issue_results {
                let pending = execution.action_results.get(index).ok_or_else(|| {
                    super::super::MezError::invalid_state(
                        "provider issue result index is outside execution results",
                    )
                })?;
                let action = batch
                    .actions
                    .iter()
                    .find(|action| action.id == pending.action_id)
                    .cloned()
                    .ok_or_else(|| {
                        super::super::MezError::invalid_state(
                            "provider issue result does not match an action",
                        )
                    })?;
                if !self.queue_ordered_provider_header(&turn.pane_id, &execution, &action)? {
                    self.append_agent_status_text_to_terminal_buffer(
                        &turn.pane_id,
                        &format!(
                            "agent: {}",
                            super::super::runtime_agent_action_summary(&action)
                                .unwrap_or_else(|| "issue action".to_string())
                        ),
                    )?;
                }
                execution.action_results[index] = result;
                self.flush_ordered_provider_headers(&turn.pane_id, &execution)?;
            }
            execution.terminal_state = runtime_agent_turn_state_from_action_results(
                &execution.action_results,
                execution.final_turn,
            );
        }
        terminal_observations.observe(&execution);
        self.agent
            .agent_turn_issue_query_freshness
            .remove(&turn.turn_id);
        if !issue_query_freshness.is_empty() {
            self.agent
                .agent_turn_issue_query_freshness
                .insert(turn.turn_id.clone(), issue_query_freshness.clone());
        }
        if issue_records_changed {
            self.invalidate_agent_prompt_selector_extra_candidates();
        }
        // The final phase also advances the original canonical source before
        // fallible failure feedback or continuation inspects it.
        self.adopt_completion_canonical_transition(&turn, &expected, &execution)?;
        if let Some(context) = context
            && super::persistence::persistence_action_pending(
                &execution,
                context.issue_family_started,
            )
        {
            // Publish the exact result before offering its next original
            // sibling. Never reenter spawn/close/config or recapture stores,
            // project/scopes/freshness from newer live configuration.
            self.agent_turn_executions_mut()
                .insert(turn.turn_id.clone(), execution.clone());
            if self.agent_turn_is_human_paused(&turn.turn_id) {
                // Explicit Resume supersedes unissued candidates under the
                // existing pause contract; do not offer another original phase.
                return self.retain_human_paused_execution(
                    &turn,
                    execution,
                    terminal_observations.results(),
                );
            }
            let (generation, issuance) = self.mark_agent_provider_persistence_phase(&turn.turn_id);
            let work = RuntimeAgentProviderPersistenceWork {
                phase: crate::runtime::agent_state::RuntimeProviderPersistencePhase::Worker,
                issuance,
                #[cfg(test)]
                panic_at_effect_for_tests: None,
                budget_claim: None,
                turn: turn.clone(),
                generation,
                model_profile,
                provider_id,
                execution: execution.clone(),
                fork_read: None,
                bookkeeping_read: None,
                memory_enabled: context.memory_enabled,
                memory_store: context.memory_store,
                memory_scopes: context.memory_scopes,
                memory_default_ttl_days: context.memory_default_ttl_days,
                issues_enabled: context.issues_enabled,
                issue_store: context.issue_store,
                issue_project: context.issue_project,
                issue_family_started: context.issue_family_started,
                issue_query_freshness,
                actions_executed_before_persistence: actions_executed_before_persistence
                    .saturating_add(memory_actions_executed),
                settled_action_results_before_persistence: terminal_observations.results().to_vec(),
            };
            self.queue_provider_persistence_work(work)?;
            return Ok(execution);
        }
        self.finalize_agent_provider_execution_after_persistence(
            &turn,
            &model_profile,
            &provider_id,
            execution,
            terminal_observations,
            actions_executed_before_persistence.saturating_add(memory_actions_executed),
        )
        .await
    }

    /// Completes actor-owned action families after memory and issue settlement.
    async fn finalize_agent_provider_execution_after_persistence(
        &mut self,
        turn: &AgentTurnRecord,
        model_profile: &ModelProfile,
        provider_id: &str,
        mut execution: AgentTurnExecution,
        mut terminal_observations: RuntimeTerminalActionObservations,
        actions_executed_before_shell: usize,
    ) -> Result<AgentTurnExecution> {
        if self.agent_turn_is_human_paused(&turn.turn_id) {
            return self.retain_human_paused_execution(
                turn,
                execution,
                terminal_observations.results(),
            );
        }
        let shell_result = self.dispatch_running_shell_actions_to_panes(turn, &mut execution);
        terminal_observations.observe(&execution);
        self.observe_retained_config_suffix(&turn.turn_id, &execution, &terminal_observations);
        let shell_actions_dispatched = shell_result?;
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
        if execution.terminal_state == AgentTurnState::Blocked {
            let hooks = self.apply_permission_request_hooks_for_execution(turn, &mut execution);
            let last_prompt_denied = hooks.as_ref().is_ok_and(|count| *count > 0)
                && execution.terminal_state == AgentTurnState::Failed;
            terminal_observations.observe(&execution);
            self.observe_retained_config_suffix(&turn.turn_id, &execution, &terminal_observations);
            if hooks? > 0 {
                self.commit_settled_action_results_context(
                    &turn.turn_id,
                    terminal_observations.results(),
                )?;
                if last_prompt_denied {
                    // No approval callback will release these original slots.
                    self.offer_unissued_network_siblings(turn, &execution);
                }
            }
        }
        let siblings = self.settle_unstarted_action_siblings(turn, &mut execution);
        self.observe_retained_config_suffix(&turn.turn_id, &execution, &terminal_observations);
        siblings?;
        let has_pending_pane = execution.terminal_state == AgentTurnState::Blocked
            && execution.action_results.iter().any(|slot| {
                slot.status == super::super::ActionStatus::Blocked
                    && self.has_original_pending_search_pane_prompt(turn, &execution, slot)
            });
        let before_skips = has_pending_pane.then(|| execution.clone());
        if (execution.terminal_state == AgentTurnState::Failed || has_pending_pane)
            && !self
                .settle_failed_search_skipped_slots(turn, &mut execution)?
                .is_empty()
        {
            if let Some(before) = before_skips {
                self.adopt_completion_canonical_transition(turn, &before, &execution)?;
            }
            terminal_observations.observe(&execution);
            self.observe_retained_config_suffix(&turn.turn_id, &execution, &terminal_observations);
        }
        if execution.terminal_state == AgentTurnState::Failed
            && self.execution_has_running_external_sibling(&turn.turn_id, &execution)
        {
            execution.terminal_state = AgentTurnState::Running;
        }
        if execution.terminal_state == AgentTurnState::Failed {
            let error = runtime_agent_execution_failure_error(&execution);
            self.append_provider_request_failure_audit(turn, model_profile, provider_id, &error)?;
        }
        self.finalize_settled_outbound_message_previews(&turn.pane_id, &turn.turn_id, &execution)
            .map_err(|error| {
                self.retain_settled_results_after_application_error(
                    &turn.turn_id,
                    &execution,
                    terminal_observations.results(),
                    error,
                )
            })?;
        self.present_agent_action_outcomes_to_terminal_buffer(&turn.pane_id, &execution)?;
        let feedback = self.settle_agent_failure_feedback_for_correction(
            turn,
            &mut execution,
            "provider_execution_failed_action",
        );
        self.observe_retained_config_suffix(&turn.turn_id, &execution, &terminal_observations);
        let failure_feedback = feedback?;
        self.present_settled_inline_execution(turn, &execution, inline_replay.as_ref())?;
        let actions_executed =
            shell_actions_dispatched.saturating_add(actions_executed_before_shell);
        let needs_bookkeeping = failure_feedback == CompletionSettlementDisposition::Declined
            && execution.terminal_state != AgentTurnState::Running;
        if needs_bookkeeping
            && self.persistence.provider_settlement_uses_adapter()
            && self.agent_shell_store().get(&turn.pane_id).is_some()
            && !self.agent_turn_transcript_is_ephemeral(turn)
            && let Some(store) = self.agent_turn_transcript_store(&turn.turn_id)
        {
            let mut read = self.capture_bookkeeping_transcript_read(store, turn)?;
            read.reuse_terminal = self.reuse_loop_owns_bookkeeping(turn)
                && matches!(
                    execution.terminal_state,
                    AgentTurnState::Completed | AgentTurnState::Failed
                );
            self.queue_provider_settlement_phase(
                turn,
                model_profile,
                provider_id,
                &execution,
                &terminal_observations,
                actions_executed,
                None,
                Some(read),
            )?;
            return Ok(execution);
        }
        let persisted_transcript_entries = if needs_bookkeeping {
            self.persist_runtime_agent_turn_execution_transcript(turn, &execution)?
        } else {
            0
        };
        self.finish_agent_provider_execution_state(
            turn,
            model_profile,
            provider_id,
            execution,
            actions_executed,
            persisted_transcript_entries,
            failure_feedback,
        )
    }

    /// Settles scheduler and terminal state only after bookkeeping history is accepted.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn finish_agent_provider_execution_state(
        &mut self,
        turn: &AgentTurnRecord,
        model_profile: &ModelProfile,
        provider_id: &str,
        execution: AgentTurnExecution,
        actions_executed: usize,
        persisted_transcript_entries: usize,
        failure_feedback: CompletionSettlementDisposition,
    ) -> Result<AgentTurnExecution> {
        let turn_id = turn.turn_id.as_str();
        if failure_feedback == CompletionSettlementDisposition::Queued {
            self.agent_turn_executions_mut().remove(turn_id);
        } else if failure_feedback == CompletionSettlementDisposition::Retained {
            // Group/backing custody belongs to the exact original settlement,
            // which may differ from the newer current execution-map group.
            // Only no-group coalescence stores the current Running execution.
            if !self.completion_owns_transcript_policy(turn_id) {
                self.agent_turn_executions_mut()
                    .insert(turn_id.to_string(), execution.clone());
            }
        } else if execution.terminal_state == AgentTurnState::Blocked {
            self.queue_blocked_approvals_for_execution(turn, &execution)?;
            self.offer_unissued_network_siblings(turn, &execution);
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
                if self.parent_has_pending_joined_tasks(turn_id)
                    || self.completion_owns_transcript_policy(turn_id)
                {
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
        self.append_provider_outcome_status(
            turn_id,
            reported_state,
            format!(
                r#"{{"pane_id":"{}","agent_prompt_turn":"{}","state":"{}","provider":"{}","action_results":{},"shell_actions_dispatched":{},"transcript_entries":{}}}"#,
                json_escape(&turn.pane_id),
                json_escape(turn_id),
                runtime_agent_turn_state_name(reported_state),
                json_escape(provider_id),
                execution.action_results.len(),
                actions_executed,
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
                    actions_executed,
                    persisted_transcript_entries,
                ),
            )?;
        }
        Ok(execution)
    }
}
