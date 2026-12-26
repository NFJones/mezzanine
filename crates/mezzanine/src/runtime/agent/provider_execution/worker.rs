//! Provider request execution and model dispatch.

use super::super::{
    AgentId, AgentTurnExecution, AgentTurnState, MezError, Result, RuntimeSessionService,
};
#[cfg(test)]
use super::super::{
    AgentTurnLedger, HookEvent, ModelProfile, assemble_model_request,
    runtime_agent_turn_start_hook_payload, runtime_execute_auto_sizing_with_provider,
    runtime_mezzanine_error_code,
};
#[cfg(test)]
use crate::integrations::agent::actions::AgentTurnRunner;
#[cfg(test)]
use crate::integrations::agent::provider::{ModelProvider, provider_error_retry_class};

#[cfg(test)]
use super::recovery::{ProviderFailureRecoveryDecision, decide_provider_failure_recovery};

impl RuntimeSessionService {
    /// Selects runtime recovery after the lower runner has exhausted negotiation.
    /// Retry eligibility comes from the production policy; malformed repair
    /// remains owned by the canonical lower turn runner.
    #[cfg(test)]
    fn test_provider_failure_recovery_decision(
        &self,
        turn: &mez_agent::AgentTurnRecord,
        error: &MezError,
        context_attempts: u32,
        output_attempts: u32,
    ) -> ProviderFailureRecoveryDecision {
        let mut eligibility =
            self.provider_failure_recovery_eligibility(&turn.agent_id, &turn.turn_id);
        eligibility.repair_available = false;
        let policy = self.agent.provider_retry_scheduler.policy();
        eligibility.context_available = policy.should_retry(
            u64::from(context_attempts),
            mez_agent::ProviderErrorRetryClass::ContextLimit,
        );
        eligibility.output_attempt = output_attempts.saturating_add(1);
        eligibility.transport_available = policy.should_retry(
            u64::from(context_attempts),
            mez_agent::ProviderErrorRetryClass::RetryableTransport,
        );
        decide_provider_failure_recovery(error, provider_error_retry_class(error), eligibility)
    }

    /// Applies a selected transport retry for an in-process fake provider.
    /// The combined context/transport counter uses the same configured policy
    /// as the actor scheduler; fake-provider execution needs no real backoff.
    #[cfg(test)]
    fn test_retry_provider_transport_failure(
        &mut self,
        turn: &mez_agent::AgentTurnRecord,
        error: &MezError,
        retry_attempts: &mut u32,
        output_attempts: u32,
    ) -> Result<bool> {
        if self.test_provider_failure_recovery_decision(
            turn,
            error,
            *retry_attempts,
            output_attempts,
        ) != ProviderFailureRecoveryDecision::RetryTransport
        {
            return Ok(false);
        }
        *retry_attempts = retry_attempts.saturating_add(1);
        self.append_agent_trace_turn_event(
            &turn.pane_id,
            &turn.turn_id,
            &format!(
                "provider_request retrying reason=retryable_transport attempt={retry_attempts}"
            ),
        )?;
        Ok(true)
    }

    /// Completes queued context-limit compaction before a synchronous test
    /// provider retries the original turn.
    ///
    /// Production provider workers dispatch compaction asynchronously and
    /// resume through actor-owned completion events. These compatibility
    /// helpers use the supplied test provider directly, but preserve the same
    /// invariant: durable context must change before the rejected request is
    /// rebuilt and sent again.
    #[cfg(test)]
    fn complete_synchronous_context_limit_compaction<P: ModelProvider>(
        &mut self,
        turn_id: &str,
        provider: &P,
    ) -> Result<()> {
        let before = self
            .agent_turn_contexts()
            .get(turn_id)
            .map(|context| context.blocks().to_vec())
            .ok_or_else(|| MezError::invalid_state("runtime agent turn context is unavailable"))?;
        loop {
            let pane_id = self
                .agent_turn_ledger()
                .turns()
                .iter()
                .find(|turn| turn.turn_id == turn_id)
                .map(|turn| turn.pane_id.clone())
                .ok_or_else(|| {
                    MezError::invalid_state("compaction recovery turn is unavailable")
                })?;
            let task = self
                .take_pending_agent_compaction_task(&pane_id)
                .ok_or_else(|| {
                    MezError::invalid_state("context-limit recovery queued no compaction task")
                })?;
            if task.resume_turn_id.as_deref() != Some(turn_id) {
                return Err(MezError::invalid_state(
                    "context-limit compaction does not resume the rejected turn",
                ));
            }
            self.claim_agent_compaction_task_state(&pane_id, task.clone());
            let (result, _) = crate::test_support::compaction_source::execute_with_inference(
                self,
                &task,
                |request| provider.send_request(request),
            );
            match result {
                Ok(response) => {
                    self.apply_agent_compaction_completed_event(&pane_id, response)?;
                    // This synchronous test adapter substitutes for the actor's
                    // persistence lane, not for its receipt. Execute the same
                    // retained attempt and adoption reducer before retrying;
                    // the publication owner already bounds physical retries.
                    while let Some(attempt) = self.take_replay_epoch_attempt_for_tests() {
                        if attempt.work().pane() != pane_id {
                            return Err(MezError::invalid_state(
                                "synchronous compaction encountered another pane's publication",
                            ));
                        }
                        self.apply_replay_epoch_completion(attempt.execute())?;
                    }
                }
                Err(error) => {
                    self.apply_agent_compaction_failed_event(
                        &pane_id,
                        mez_agent::ProviderErrorKind::from(error.kind()).as_str(),
                        error.message(),
                        error.provider_failure_json(),
                    )?;
                    return Err(error);
                }
            }
            if !self.agent_is_compacting(&pane_id) {
                break;
            }
        }
        self.remove_pending_agent_provider_task(turn_id);
        let after = self
            .agent_turn_contexts()
            .get(turn_id)
            .map(|context| context.blocks())
            .ok_or_else(|| MezError::invalid_state("compacted turn context is unavailable"))?;
        if after == before.as_slice() {
            return Err(MezError::invalid_state(
                "context-limit compaction did not change durable context",
            ));
        }
        Ok(())
    }

    /// Applies one ordered provider streaming-say event after ownership validation.
    pub(crate) fn apply_agent_provider_streaming_say_transition(
        &mut self,
        agent_id: &AgentId,
        turn_id: &str,
        pane_id: &str,
        event: &mez_agent::StreamingSayEvent,
    ) -> crate::runtime::RuntimeTransition {
        let current = self.agent_turn_ledger().turns().iter().any(|turn| {
            turn.turn_id == turn_id
                && turn.agent_id == agent_id.as_str()
                && turn.pane_id == pane_id
                && turn.state == AgentTurnState::Running
        });
        if !current || !self.agent_provider_task_is_claimed(turn_id) {
            return crate::runtime::RuntimeTransition::default();
        }
        if !self.presentation.effective_agent_streaming_output() {
            return crate::runtime::RuntimeTransition::default();
        }
        let lineage_before = self
            .agent_shell_store()
            .get(pane_id)
            .and_then(|session| self.agent_pane_screen_lineage(pane_id, &session.session_id));
        let applied = self
            .ingest_provider_log(
                pane_id,
                turn_id,
                super::super::presentation::RuntimeProviderLogInput::Progress(event),
            )
            .is_ok();
        let lineage_after = self
            .agent_shell_store()
            .get(pane_id)
            .and_then(|session| self.agent_pane_screen_lineage(pane_id, &session.session_id));
        let render_reason = (lineage_after != lineage_before)
            .then_some(crate::runtime::RenderInvalidationReason::PaneOutput);
        self.runtime_pane_transition_with_render(pane_id, applied, render_reason)
    }

    /// Applies provider completion through the transport-neutral transition contract.
    pub(crate) async fn apply_agent_provider_completed_transition(
        &mut self,
        agent_id: &AgentId,
        turn_id: &str,
        execution: AgentTurnExecution,
    ) -> Result<crate::runtime::RuntimeTransition> {
        let pane_id = self
            .agent_turn_ledger()
            .turn(turn_id)
            .map(|turn| turn.pane_id.clone());
        let applied = self
            .apply_agent_provider_completed_event(agent_id, turn_id, execution)
            .await?;
        let render_reason = applied.then_some(crate::runtime::RenderInvalidationReason::PaneOutput);
        Ok(pane_id.map_or_else(
            || self.runtime_transition_with_render(applied, render_reason),
            |pane_id| self.runtime_pane_transition_with_render(&pane_id, applied, render_reason),
        ))
    }

    /// Applies worker-settled provider persistence through actor-owned state.
    /// Applies accepted content whose exact issued expense has already settled.
    pub(crate) async fn apply_accounted_provider_completed_transition(
        &mut self,
        agent_id: &AgentId,
        turn_id: &str,
        execution: AgentTurnExecution,
    ) -> Result<crate::runtime::RuntimeTransition> {
        let pane_id = self
            .agent_turn_ledger()
            .turn(turn_id)
            .map(|turn| turn.pane_id.clone());
        let applied = self
            .apply_accounted_provider_completed_event(agent_id, turn_id, execution)
            .await?;
        let reason = applied.then_some(crate::runtime::RenderInvalidationReason::PaneOutput);
        Ok(pane_id.map_or_else(
            || self.runtime_transition_with_render(applied, reason),
            |pane| self.runtime_pane_transition_with_render(&pane, applied, reason),
        ))
    }

    /// Applies worker-settled provider persistence through actor-owned state.
    pub(crate) async fn apply_agent_provider_persistence_settled_transition(
        &mut self,
        mut outcome: crate::runtime::RuntimeAgentProviderPersistenceOutcome,
    ) -> Result<crate::runtime::RuntimeTransition> {
        // Even a directly submitted duplicate must not clear the genuine
        // generation, cancel its deadline, or adopt an empty substitute result.
        if outcome.duplicate_delivery || outcome.withdrawn_delivery {
            return Ok(crate::runtime::RuntimeTransition::default());
        }
        // Retain genuine issued evidence before live-owner retirement can
        // reject it. This diagnostic slot cannot fence a replacement pane.
        if !self.agent.persistence_custody.observe(&outcome) {
            return Ok(crate::runtime::RuntimeTransition::default());
        }
        let turn_id = outcome.turn.turn_id.clone();
        let Some(turn) = self.accept_provider_persistence_owner(
            &turn_id,
            outcome.generation,
            Some(&outcome.turn),
        )?
        else {
            self.archive_stale_provider_persistence(&turn_id, outcome.generation);
            return Ok(crate::runtime::RuntimeTransition::default());
        };
        self.agent
            .persistence_custody
            .release(&turn_id, outcome.generation);
        let model_profile = outcome.model_profile.clone();
        let provider_id = outcome.provider_id.clone();
        if let Some(failure) = &outcome.execution_failure {
            // This is an original worker outcome, not a new failed execution.
            // Even the failing executor may have uncertain partial effects.
            // Retain exact evidence before any audit/presentation, never apply
            // the remaining Running candidates or regenerate the source.
            let source = self.capture_provider_persistence_failure_source(&turn, &outcome);
            self.retain_provider_persistence_adoption_refusal(source, &failure.error);
            return Ok(self.runtime_pane_transition_with_render(
                &turn.pane_id,
                true,
                Some(crate::runtime::RenderInvalidationReason::PaneOutput),
            ));
        }
        // The worker has already produced these results. Keep them, and the
        // source before any fallible audit/presentation/continuation, even if
        // those later stages cannot adopt the local execution. Read-only
        // fork/bookkeeping phases retain their existing failure disposition.
        let failure_source = (!outcome.memory_results.is_empty()
            || !outcome.issue_results.is_empty())
        .then(|| self.capture_provider_persistence_failure_source(&turn, &outcome));
        // Keep the phase continuation off the enclosing actor future's stack.
        // Immutable owner identity was accepted above. Dispatch deadlines are
        // mutable actor state: a captured pre-hold deadline must not shorten
        // the next original phase or its provider/shell continuation.
        outcome.turn = turn.clone();
        let applied = match Box::pin(self.apply_agent_provider_persistence_outcome(outcome)).await {
            Ok(_) => true,
            Err(error) => {
                if let Some(source) = failure_source {
                    self.retain_provider_persistence_adoption_refusal(source, &error);
                } else {
                    self.fail_agent_turn_after_provider_completion_application_error(
                        &turn,
                        &provider_id,
                        Some(&model_profile),
                        &error,
                    );
                }
                true
            }
        };
        Ok(self.runtime_pane_transition_with_render(
            &turn.pane_id,
            applied,
            Some(crate::runtime::RenderInvalidationReason::PaneOutput),
        ))
    }

    /// Retires an expired terminal history ticket and transfers the original
    /// execution to the independent checked archive path. This phase only
    /// reads history; no provider, action, or transcript write is reoffered.
    pub(crate) fn expire_reuse_terminal_persistence(
        &mut self,
        turn_id: &str,
        generation: u64,
        progress: &str,
    ) -> Result<Option<crate::runtime::RuntimeTransition>> {
        let Some(owner) = self
            .agent
            .agent_provider_persistence_generations
            .get(turn_id)
            .filter(|owner| {
                owner.generation == generation && owner.reuse_settlement_work.is_some()
            })
        else {
            return Ok(None);
        };
        let withdrawn = owner.issuance.withdraw();
        let Some(work) = owner.reuse_settlement_work.clone() else {
            return Ok(None);
        };
        let terminal_read = work
            .bookkeeping_read
            .as_ref()
            .is_some_and(|read| read.reuse_terminal);
        let retained = (!withdrawn)
            .then(|| owner.issuance.retained_terminal_read())
            .flatten()
            .filter(|_| {
                owner.issuance.independent_read_invalidated() != Some(true)
                    && work.bookkeeping_read.as_ref().is_some_and(|read| {
                        self.provider_bookkeeping_read_is_clear(&work.turn, read)
                    })
            });
        // Physical issuance and shell authority are separate. Replacement can
        // retire the old turn without permitting reuse of its unproven history.
        let unproven = (!withdrawn && retained.is_none()).then(|| {
            MezError::invalid_state(format!(
                "persistence_timeout: original reuse history could not be verified ({progress}); start a fresh conversation"
            ))
        });
        if let Some(error) = &unproven {
            self.persistence
                .quarantine_reuse_history(&work.turn.conversation_id, error.clone());
        }
        let Some(turn) =
            self.accept_provider_persistence_owner(turn_id, generation, Some(&work.turn))?
        else {
            return Ok(Some(crate::runtime::RuntimeTransition::default()));
        };
        if (withdrawn && !terminal_read) || unproven.is_some() {
            let (error, reason) = if let Some(error) = unproven {
                (error, "reuse_terminal_persistence_unproven")
            } else {
                (
                    MezError::invalid_state(format!(
                        "persistence_timeout: pending reuse action phase withdrew without issuing ({progress}); loop stopped"
                    )),
                    "reuse_persistence_withdrawn",
                )
            };
            // Report the failed settlement, not the successful execution whose
            // archive could not be verified. Do not publish this copy as history.
            self.finish_expired_reuse_persistence(
                &turn,
                generation,
                work.execution,
                reason,
                &error,
            )?;
            let _ =
                self.append_agent_status_text_to_terminal_buffer(&turn.pane_id, error.message());
            return Ok(Some(self.runtime_pane_transition_with_render(
                &turn.pane_id,
                true,
                Some(crate::runtime::RenderInvalidationReason::FullRedraw),
            )));
        }
        let disposition = if withdrawn {
            "withdrawn before claim"
        } else {
            "recovered original terminal read"
        };
        let status = format!(
            "persistence_timeout: {disposition} ({progress}); checking original transcript history"
        );
        let _ = self.append_agent_status_text_to_terminal_buffer(&turn.pane_id, &status);
        let crate::runtime::RuntimeAgentProviderPersistenceWork {
            bookkeeping_read,
            execution,
            model_profile,
            provider_id,
            actions_executed_before_persistence,
            ..
        } = *work;
        let result = bookkeeping_read
            .ok_or_else(|| {
                MezError::invalid_state("withdrawn reuse phase has no original archive source")
            })
            .and_then(|read| match retained {
                Some((history, sequence)) => self
                    .persist_runtime_agent_turn_execution_transcript_with_read(
                        &turn,
                        &execution,
                        Some((read, history, sequence)),
                    ),
                None => self.queue_withdrawn_reuse_transcript(&turn, &execution, read),
            });
        let result = result.and_then(|entries| {
            self.finish_agent_provider_execution_state(
                &turn,
                &model_profile,
                &provider_id,
                execution,
                actions_executed_before_persistence,
                entries,
                super::super::CompletionSettlementDisposition::Declined,
            )
        });
        if let Err(error) = result {
            self.fail_agent_turn_after_provider_completion_application_error(
                &turn,
                &provider_id,
                Some(&model_profile),
                &error,
            );
        }
        Ok(Some(self.runtime_pane_transition_with_render(
            &turn.pane_id,
            true,
            Some(crate::runtime::RenderInvalidationReason::FullRedraw),
        )))
    }

    /// Contains a provider-persistence worker failure to the affected turn.
    pub(crate) fn apply_agent_provider_persistence_failed_transition(
        &mut self,
        turn_id: &str,
        generation: u64,
        provider_id: &str,
        kind: &str,
        message: &str,
    ) -> Result<crate::runtime::RuntimeTransition> {
        let Some(turn) = self.accept_provider_persistence_owner(turn_id, generation, None)? else {
            return Ok(crate::runtime::RuntimeTransition::default());
        };
        // Timeout/transport failure does not prove an issued executor has no
        // later outcome. Its reserved diagnostic slot survives live retirement.
        let model_profile = self.agent.agent_turn_model_profiles.get(turn_id).cloned();
        let error = MezError::invalid_state(format!(
            "provider persistence settlement failed ({kind}): {message}"
        ));
        self.fail_agent_turn_after_provider_completion_application_error(
            &turn,
            provider_id,
            model_profile.as_ref(),
            &error,
        );
        Ok(self.runtime_pane_transition_with_render(
            &turn.pane_id,
            true,
            Some(crate::runtime::RenderInvalidationReason::FullRedraw),
        ))
    }

    /// Accepts either settlement shape using actor-captured immutable identity.
    /// A mismatched report cannot consume a current claim. An exact claim whose
    /// pane was replaced is retired and its original turn interrupted, without
    /// applying worker data or failing the replacement conversation.
    fn accept_provider_persistence_owner(
        &mut self,
        turn_id: &str,
        generation: u64,
        reported_turn: Option<&mez_agent::AgentTurnRecord>,
    ) -> Result<Option<mez_agent::AgentTurnRecord>> {
        let Some(owner) = self
            .agent
            .agent_provider_persistence_generations
            .get(turn_id)
            .cloned()
        else {
            return Ok(None);
        };
        if owner.generation != generation
            || reported_turn.is_some_and(|turn| !owner.matches_turn(turn))
        {
            return Ok(None);
        }
        self.clear_agent_provider_persistence_generation(turn_id, generation);
        let Some(current) = self.agent_turn_ledger().turn(turn_id).cloned() else {
            return Ok(None);
        };
        if !owner.matches_turn(&current) || current.state != AgentTurnState::Running {
            return Ok(None);
        }
        if self
            .agent_shell_store()
            .get(&owner.turn.pane_id)
            .is_none_or(|session| session.session_id != owner.turn.conversation_id)
        {
            let _ = self.agent.agent_scheduler.cancel(&current.turn_id);
            self.finish_agent_turn_without_shell_session(&current, AgentTurnState::Interrupted)?;
            return Ok(None);
        }
        Ok(Some(current))
    }

    /// Runs the execute agent turn with provider operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    #[cfg(test)]
    pub fn execute_agent_turn_with_provider<P: ModelProvider>(
        &mut self,
        turn_id: &str,
        provider: &P,
        mut model_profile: ModelProfile,
    ) -> Result<AgentTurnExecution> {
        self.require_live()?;
        let turn = self
            .agent_turn_ledger()
            .turns()
            .iter()
            .find(|turn| turn.turn_id == turn_id)
            .cloned()
            .ok_or_else(|| MezError::new(crate::error::MezErrorKind::NotFound, "turn not found"))?;
        if turn.state != AgentTurnState::Running {
            return Err(MezError::conflict(
                "only running runtime agent turns can execute through a provider",
            ));
        }
        if self.agent_shell_store().get(&turn.pane_id).is_none() {
            self.complete_running_agent_turn_and_start_ready(
                &turn,
                AgentTurnState::Failed,
                "provider_execution_missing_shell_session",
            )?;
            return Err(MezError::invalid_state(
                "agent shell session not found for pane",
            ));
        }
        self.agent
            .agent_turn_model_profiles
            .insert(turn_id.to_string(), model_profile.clone());
        if let Some(step_index) = self.macro_judge_step_index_for_turn(turn_id) {
            return self.execute_macro_judge_with_provider(
                provider,
                &turn,
                &model_profile,
                step_index,
            );
        }
        self.refresh_agent_turn_mcp_catalog_context(&turn)?;
        self.refresh_agent_turn_project_guidance_context(&turn)?;
        let durable = self
            .agent_turn_contexts()
            .get(turn_id)
            .cloned()
            .ok_or_else(|| MezError::invalid_state("runtime agent turn context is unavailable"))?;
        let mcp_summary = self.mcp_registry().prompt_summary();
        let (prepared_context, available_mcp_tools) =
            self.prepare_agent_turn_model_context(&turn, durable, &mcp_summary, &model_profile)?;
        let mut context = prepared_context.into_agent_context();
        let mut routing_token_usage_by_model = std::collections::BTreeMap::new();
        if let Some(auto_sizing) =
            self.runtime_auto_sizing_dispatch_for_turn(&turn, &model_profile)?
        {
            let auto_sizing_execution = match runtime_execute_auto_sizing_with_provider(
                provider,
                &auto_sizing,
                &turn,
                &context,
                self.capture_agent_session_allowed_actions_for_pane(&turn.pane_id)?,
            ) {
                Ok(execution) => execution,
                Err(error) => {
                    self.append_agent_trace_provider_error(
                        &turn,
                        provider.provider_id(),
                        &auto_sizing.router_profile,
                        &error,
                    )?;
                    self.append_provider_request_failure_audit(
                        &turn,
                        &auto_sizing.router_profile,
                        provider.provider_id(),
                        &error,
                    )?;
                    self.integration
                        .runtime_metrics_mut()
                        .record_provider_failure();
                    self.fail_agent_turn_for_provider_error(
                        &turn,
                        provider.provider_id(),
                        &auto_sizing.router_profile,
                        &error,
                    )?;
                    return Err(error);
                }
            };
            routing_token_usage_by_model = auto_sizing_execution.token_usage_by_model();
            self.record_auto_sizing_outcome(
                &turn,
                &auto_sizing_execution.selected_profile,
                auto_sizing_execution.decision.as_ref(),
                auto_sizing_execution.fallback.as_deref(),
            )?;
            model_profile = auto_sizing_execution.selected_profile;
            self.agent
                .agent_turn_model_profiles
                .insert(turn_id.to_string(), model_profile.clone());
            let durable = self
                .agent_turn_contexts()
                .get(turn_id)
                .cloned()
                .ok_or_else(|| {
                    MezError::invalid_state("runtime agent turn context is unavailable")
                })?;
            context = self
                .prepare_agent_turn_model_context(&turn, durable, &mcp_summary, &model_profile)?
                .0
                .into_agent_context();
        }
        if let Some(block) = self.run_configured_pre_action_hooks(
            HookEvent::AgentTurnStart,
            &runtime_agent_turn_start_hook_payload(&turn, &model_profile),
        )? {
            self.fail_agent_turn_for_hook_block(&turn, &model_profile, &block)?;
            return Err(MezError::forbidden(format!(
                "agent turn blocked by hook `{}`: {}",
                block.hook_id, block.message
            )));
        }
        let available_mcp_servers = available_mcp_tools
            .iter()
            .map(|tool| tool.server_id.clone())
            .collect::<std::collections::BTreeSet<_>>()
            .into_iter()
            .collect::<Vec<_>>();
        self.append_provider_request_audit(
            &turn,
            &model_profile,
            provider.provider_id(),
            "started",
        )?;
        self.append_agent_trace_turn_event(
            &turn.pane_id,
            &turn.turn_id,
            &format!(
                "provider_request started provider={} model={} context_blocks={}",
                provider.provider_id(),
                model_profile.model,
                context.blocks().len()
            ),
        )?;
        let (allowed_actions, interaction_kind) =
            self.agent_provider_request_control_for_turn(&turn)?;
        self.record_runtime_provider_request_shape_for_context(
            &model_profile,
            &turn,
            &context,
            interaction_kind.unwrap_or(mez_agent::ModelInteractionKind::ActionExecution),
        );
        if self.agent_debug_enabled(&turn.pane_id) {
            match assemble_model_request(
                &model_profile,
                provider.api_compatibility(),
                &turn,
                &context,
            ) {
                Ok(mut request) => {
                    mez_agent::apply_model_request_control(
                        &mut request,
                        allowed_actions.clone(),
                        interaction_kind,
                    );
                    mez_agent::apply_default_action_gates(
                        &mut request,
                        &available_mcp_tools,
                        self.runtime_persistent_memory_enabled(),
                        super::super::issues::runtime_issues_enabled(self),
                    );
                    self.append_agent_trace_maap_request(&turn, &request)?;
                }
                Err(error) => {
                    let error = crate::error::MezError::from(error);
                    self.append_agent_trace_turn_event(
                        &turn.pane_id,
                        &turn.turn_id,
                        &format!(
                            "maap request trace unavailable error_kind={} error={}",
                            runtime_mezzanine_error_code(error.kind()),
                            error.message()
                        ),
                    )?;
                }
            }
        }
        self.append_agent_verbose_status_text_to_terminal_buffer(
            &turn.pane_id,
            &format!(
                "agent: thinking with {} model {}",
                provider.provider_id(),
                model_profile.model
            ),
        )?;
        let subagent_scope = self.subagent_scope_declaration_for_turn(&turn);
        let path_scopes = if subagent_scope.is_some() {
            None
        } else {
            self.path_scopes_for_pane(&turn.pane_id)
        };
        let shell_classification = self.shell_classification_for_pane(&turn.pane_id);
        let permission_policy = self.permission_policy_for_turn(&turn);
        let sandbox_config = self.sandbox_config_for_pane(&turn.pane_id);
        let sandbox_first_local_prompts =
            crate::runtime::config::sandbox_applies_to_policy(&sandbox_config, &permission_policy);
        let mut provider_context = context;
        let mut context_limit_recovery_attempts = 0u32;
        let mut output_limit_recovery_attempts = 0u32;
        let mut execution = loop {
            let (allowed_actions, interaction_kind) =
                self.agent_provider_request_control_for_turn(&turn)?;
            let mut provider_ledger = AgentTurnLedger::new(false);
            let runner = AgentTurnRunner {
                provider,
                model_profile: model_profile.clone(),
                permissions: &crate::security::permissions::ProductPermissionPlanning::new(
                    &permission_policy,
                    self.session_approvals(),
                    path_scopes.as_ref(),
                )
                .with_builtin_search_revision(self.integration.builtin_search_revision())
                .with_shell_classification(shell_classification.as_str())
                .with_sandbox_first_local_prompts(sandbox_first_local_prompts)
                .with_macro_bridge_recipients(
                    self.macro_bridge_message_recipient_ids(&turn.turn_id),
                ),
                subagent_scope: subagent_scope.as_ref(),
                subagent_scope_enforcement: mez_agent::subagent_scope_enforcement(
                    sandbox_first_local_prompts,
                ),
                available_mcp_servers: available_mcp_servers.clone(),
                available_mcp_tools: &available_mcp_tools,
                memory_actions_enabled: self.runtime_persistent_memory_enabled(),
                issue_actions_enabled: super::super::issues::runtime_issues_enabled(self),
            };
            match runner.run_turn_ref_with_allowed_actions(
                &mut provider_ledger,
                turn.clone(),
                &provider_context,
                allowed_actions.clone(),
                interaction_kind,
                mez_agent::AgentTurnLimits {
                    maap_repair_attempt_limit: self.agent_maap_repair_attempt_limit(),
                    provider_retry_policy: self.provider_retry_policy(),
                    provider_retry_attempt_offset: u64::from(context_limit_recovery_attempts),
                    ..Default::default()
                },
            ) {
                Ok(execution) => break execution,
                Err(mut error) => {
                    self.record_agent_output_cutoff_usage(&turn, &error);
                    self.append_agent_trace_provider_error(
                        &turn,
                        provider.provider_id(),
                        &model_profile,
                        &error,
                    )?;
                    self.append_provider_request_failure_audit(
                        &turn,
                        &model_profile,
                        provider.provider_id(),
                        &error,
                    )?;
                    if self.test_provider_failure_recovery_decision(
                        &turn,
                        &error,
                        context_limit_recovery_attempts,
                        output_limit_recovery_attempts,
                    ) == ProviderFailureRecoveryDecision::ContextLimit
                    {
                        context_limit_recovery_attempts =
                            context_limit_recovery_attempts.saturating_add(1);
                        let agent_id = AgentId::opaque(turn.agent_id.clone()).ok_or_else(|| {
                            MezError::invalid_state("runtime agent turn agent id is invalid")
                        })?;
                        if self.recover_agent_provider_context_limit_failure_with_evidence(
                            &agent_id,
                            turn_id,
                            &mut error,
                            context_limit_recovery_attempts,
                        )? {
                            self.complete_synchronous_context_limit_compaction(turn_id, provider)?;
                            let durable = self
                                .agent_turn_contexts()
                                .get(turn_id)
                                .cloned()
                                .ok_or_else(|| {
                                    MezError::invalid_state(
                                        "runtime agent turn context is unavailable",
                                    )
                                })?;
                            provider_context = self
                                .prepare_agent_turn_model_context(
                                    &turn,
                                    durable,
                                    &mcp_summary,
                                    &model_profile,
                                )?
                                .0
                                .into_agent_context();
                            self.append_agent_trace_turn_event(
                                &turn.pane_id,
                                &turn.turn_id,
                                &format!(
                                    "provider_request retrying reason=provider_context_limit attempt={context_limit_recovery_attempts}"
                                ),
                            )?;
                            continue;
                        }
                    }
                    if matches!(
                        self.test_provider_failure_recovery_decision(
                            &turn,
                            &error,
                            context_limit_recovery_attempts,
                            output_limit_recovery_attempts,
                        ),
                        ProviderFailureRecoveryDecision::OutputLimit { .. }
                    ) {
                        output_limit_recovery_attempts =
                            output_limit_recovery_attempts.saturating_add(1);
                        let agent_id = AgentId::opaque(turn.agent_id.clone()).ok_or_else(|| {
                            MezError::invalid_state("runtime agent turn agent id is invalid")
                        })?;
                        if self.recover_agent_provider_output_limit_failure(
                            &agent_id,
                            turn_id,
                            &error,
                            output_limit_recovery_attempts,
                        )? {
                            let durable = self
                                .agent_turn_contexts()
                                .get(turn_id)
                                .cloned()
                                .ok_or_else(|| {
                                    MezError::invalid_state(
                                        "runtime agent turn context is unavailable",
                                    )
                                })?;
                            provider_context = self
                                .prepare_agent_turn_model_context(
                                    &turn,
                                    durable,
                                    &mcp_summary,
                                    &model_profile,
                                )?
                                .0
                                .into_agent_context();
                            model_profile = self
                                .agent
                                .agent_turn_model_profiles
                                .get(turn_id)
                                .cloned()
                                .ok_or_else(|| {
                                    MezError::invalid_state(
                                        "runtime agent turn model profile is unavailable",
                                    )
                                })?;
                            self.append_agent_trace_turn_event(
                                &turn.pane_id,
                                &turn.turn_id,
                                &format!(
                                    "provider_request retrying reason=provider_output_limit attempt={output_limit_recovery_attempts}"
                                ),
                            )?;
                            continue;
                        }
                    }
                    if self.test_retry_provider_transport_failure(
                        &turn,
                        &error,
                        &mut context_limit_recovery_attempts,
                        output_limit_recovery_attempts,
                    )? {
                        continue;
                    }
                    self.integration
                        .runtime_metrics_mut()
                        .record_provider_failure();
                    self.fail_agent_turn_for_provider_error(
                        &turn,
                        provider.provider_id(),
                        &model_profile,
                        &error,
                    )?;
                    return Err(error);
                }
            }
        };
        execution.routing_token_usage_by_model = routing_token_usage_by_model;
        self.apply_agent_provider_execution_with_owner(
            &turn,
            &model_profile,
            provider.provider_id(),
            mez_agent::ProviderContinuityOwner::new(
                provider.api_compatibility(),
                provider.provider_id(),
            ),
            execution,
        )
    }

    /// Runs the execute agent turn with provider async operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    #[cfg(test)]
    pub async fn execute_agent_turn_with_provider_async<P: ModelProvider>(
        &mut self,
        turn_id: &str,
        provider: &P,
        mut model_profile: ModelProfile,
    ) -> Result<AgentTurnExecution> {
        self.require_live()?;
        let turn = self
            .agent_turn_ledger()
            .turns()
            .iter()
            .find(|turn| turn.turn_id == turn_id)
            .cloned()
            .ok_or_else(|| MezError::new(crate::error::MezErrorKind::NotFound, "turn not found"))?;
        if turn.state != AgentTurnState::Running {
            return Err(MezError::conflict(
                "only running runtime agent turns can execute through a provider",
            ));
        }
        self.agent
            .agent_turn_model_profiles
            .insert(turn_id.to_string(), model_profile.clone());
        if let Some(step_index) = self.macro_judge_step_index_for_turn(turn_id) {
            return self.execute_macro_judge_with_provider(
                provider,
                &turn,
                &model_profile,
                step_index,
            );
        }
        self.refresh_agent_turn_mcp_catalog_context(&turn)?;
        self.refresh_agent_turn_project_guidance_context(&turn)?;
        let durable = self
            .agent_turn_contexts()
            .get(turn_id)
            .cloned()
            .ok_or_else(|| MezError::invalid_state("runtime agent turn context is unavailable"))?;
        let mcp_summary = self.mcp_registry().prompt_summary();
        let (prepared_context, available_mcp_tools) =
            self.prepare_agent_turn_model_context(&turn, durable, &mcp_summary, &model_profile)?;
        let mut context = prepared_context.into_agent_context();
        let mut routing_token_usage_by_model = std::collections::BTreeMap::new();
        if let Some(auto_sizing) =
            self.runtime_auto_sizing_dispatch_for_turn(&turn, &model_profile)?
        {
            let auto_sizing_execution = match runtime_execute_auto_sizing_with_provider(
                provider,
                &auto_sizing,
                &turn,
                &context,
                self.capture_agent_session_allowed_actions_for_pane(&turn.pane_id)?,
            ) {
                Ok(execution) => execution,
                Err(error) => {
                    self.append_agent_trace_provider_error(
                        &turn,
                        provider.provider_id(),
                        &auto_sizing.router_profile,
                        &error,
                    )?;
                    self.append_provider_request_failure_audit(
                        &turn,
                        &auto_sizing.router_profile,
                        provider.provider_id(),
                        &error,
                    )?;
                    self.integration
                        .runtime_metrics_mut()
                        .record_provider_failure();
                    self.fail_agent_turn_for_provider_error(
                        &turn,
                        provider.provider_id(),
                        &auto_sizing.router_profile,
                        &error,
                    )?;
                    return Err(error);
                }
            };
            routing_token_usage_by_model = auto_sizing_execution.token_usage_by_model();
            self.record_auto_sizing_outcome(
                &turn,
                &auto_sizing_execution.selected_profile,
                auto_sizing_execution.decision.as_ref(),
                auto_sizing_execution.fallback.as_deref(),
            )?;
            model_profile = auto_sizing_execution.selected_profile;
            self.agent
                .agent_turn_model_profiles
                .insert(turn_id.to_string(), model_profile.clone());
            let durable = self
                .agent_turn_contexts()
                .get(turn_id)
                .cloned()
                .ok_or_else(|| {
                    MezError::invalid_state("runtime agent turn context is unavailable")
                })?;
            context = self
                .prepare_agent_turn_model_context(&turn, durable, &mcp_summary, &model_profile)?
                .0
                .into_agent_context();
        }
        if let Some(block) = self.run_configured_pre_action_hooks(
            HookEvent::AgentTurnStart,
            &runtime_agent_turn_start_hook_payload(&turn, &model_profile),
        )? {
            self.fail_agent_turn_for_hook_block(&turn, &model_profile, &block)?;
            return Err(MezError::forbidden(format!(
                "agent turn blocked by hook `{}`: {}",
                block.hook_id, block.message
            )));
        }
        let available_mcp_servers = available_mcp_tools
            .iter()
            .map(|tool| tool.server_id.clone())
            .collect::<std::collections::BTreeSet<_>>()
            .into_iter()
            .collect::<Vec<_>>();
        self.append_provider_request_audit(
            &turn,
            &model_profile,
            provider.provider_id(),
            "started",
        )?;
        self.append_agent_trace_turn_event(
            &turn.pane_id,
            &turn.turn_id,
            &format!(
                "provider_request started provider={} model={} context_blocks={}",
                provider.provider_id(),
                model_profile.model,
                context.blocks().len()
            ),
        )?;
        let (_, interaction_kind) = self.agent_provider_request_control_for_turn(&turn)?;
        self.record_runtime_provider_request_shape_for_context(
            &model_profile,
            &turn,
            &context,
            interaction_kind.unwrap_or(mez_agent::ModelInteractionKind::ActionExecution),
        );
        let subagent_scope = self.subagent_scope_declaration_for_turn(&turn);
        let path_scopes = if subagent_scope.is_some() {
            None
        } else {
            self.path_scopes_for_pane(&turn.pane_id)
        };
        let shell_classification = self.shell_classification_for_pane(&turn.pane_id);
        let permission_policy = self.permission_policy_for_turn(&turn);
        let sandbox_config = self.sandbox_config_for_pane(&turn.pane_id);
        let sandbox_first_local_prompts =
            crate::runtime::config::sandbox_applies_to_policy(&sandbox_config, &permission_policy);
        let mut provider_context = context;
        let mut context_limit_recovery_attempts = 0u32;
        let mut output_limit_recovery_attempts = 0u32;
        let mut execution = loop {
            let (allowed_actions, interaction_kind) =
                self.agent_provider_request_control_for_turn(&turn)?;
            let mut provider_ledger = AgentTurnLedger::new(false);
            let runner = AgentTurnRunner {
                provider,
                model_profile: model_profile.clone(),
                permissions: &crate::security::permissions::ProductPermissionPlanning::new(
                    &permission_policy,
                    self.session_approvals(),
                    path_scopes.as_ref(),
                )
                .with_builtin_search_revision(self.integration.builtin_search_revision())
                .with_shell_classification(shell_classification.as_str())
                .with_sandbox_first_local_prompts(sandbox_first_local_prompts)
                .with_macro_bridge_recipients(
                    self.macro_bridge_message_recipient_ids(&turn.turn_id),
                ),
                subagent_scope: subagent_scope.as_ref(),
                subagent_scope_enforcement: mez_agent::subagent_scope_enforcement(
                    sandbox_first_local_prompts,
                ),
                available_mcp_servers: available_mcp_servers.clone(),
                available_mcp_tools: &available_mcp_tools,
                memory_actions_enabled: self.runtime_persistent_memory_enabled(),
                issue_actions_enabled: super::super::issues::runtime_issues_enabled(self),
            };
            match runner.run_turn_ref_with_allowed_actions(
                &mut provider_ledger,
                turn.clone(),
                &provider_context,
                allowed_actions.clone(),
                interaction_kind,
                mez_agent::AgentTurnLimits {
                    maap_repair_attempt_limit: self.agent_maap_repair_attempt_limit(),
                    provider_retry_policy: self.provider_retry_policy(),
                    provider_retry_attempt_offset: u64::from(context_limit_recovery_attempts),
                    ..Default::default()
                },
            ) {
                Ok(execution) => break execution,
                Err(mut error) => {
                    self.record_agent_output_cutoff_usage(&turn, &error);
                    self.append_agent_trace_provider_error(
                        &turn,
                        provider.provider_id(),
                        &model_profile,
                        &error,
                    )?;
                    self.append_provider_request_failure_audit(
                        &turn,
                        &model_profile,
                        provider.provider_id(),
                        &error,
                    )?;
                    if self.test_provider_failure_recovery_decision(
                        &turn,
                        &error,
                        context_limit_recovery_attempts,
                        output_limit_recovery_attempts,
                    ) == ProviderFailureRecoveryDecision::ContextLimit
                    {
                        context_limit_recovery_attempts =
                            context_limit_recovery_attempts.saturating_add(1);
                        let agent_id = AgentId::opaque(turn.agent_id.clone()).ok_or_else(|| {
                            MezError::invalid_state("runtime agent turn agent id is invalid")
                        })?;
                        if self.recover_agent_provider_context_limit_failure_with_evidence(
                            &agent_id,
                            turn_id,
                            &mut error,
                            context_limit_recovery_attempts,
                        )? {
                            self.complete_synchronous_context_limit_compaction(turn_id, provider)?;
                            let durable = self
                                .agent_turn_contexts()
                                .get(turn_id)
                                .cloned()
                                .ok_or_else(|| {
                                    MezError::invalid_state(
                                        "runtime agent turn context is unavailable",
                                    )
                                })?;
                            provider_context = self
                                .prepare_agent_turn_model_context(
                                    &turn,
                                    durable,
                                    &mcp_summary,
                                    &model_profile,
                                )?
                                .0
                                .into_agent_context();
                            self.append_agent_trace_turn_event(
                                &turn.pane_id,
                                &turn.turn_id,
                                &format!(
                                    "provider_request retrying reason=provider_context_limit attempt={context_limit_recovery_attempts}"
                                ),
                            )?;
                            continue;
                        }
                    }
                    if matches!(
                        self.test_provider_failure_recovery_decision(
                            &turn,
                            &error,
                            context_limit_recovery_attempts,
                            output_limit_recovery_attempts,
                        ),
                        ProviderFailureRecoveryDecision::OutputLimit { .. }
                    ) {
                        output_limit_recovery_attempts =
                            output_limit_recovery_attempts.saturating_add(1);
                        let agent_id = AgentId::opaque(turn.agent_id.clone()).ok_or_else(|| {
                            MezError::invalid_state("runtime agent turn agent id is invalid")
                        })?;
                        if self.recover_agent_provider_output_limit_failure(
                            &agent_id,
                            turn_id,
                            &error,
                            output_limit_recovery_attempts,
                        )? {
                            let durable = self
                                .agent_turn_contexts()
                                .get(turn_id)
                                .cloned()
                                .ok_or_else(|| {
                                    MezError::invalid_state(
                                        "runtime agent turn context is unavailable",
                                    )
                                })?;
                            provider_context = self
                                .prepare_agent_turn_model_context(
                                    &turn,
                                    durable,
                                    &mcp_summary,
                                    &model_profile,
                                )?
                                .0
                                .into_agent_context();
                            model_profile = self
                                .agent
                                .agent_turn_model_profiles
                                .get(turn_id)
                                .cloned()
                                .ok_or_else(|| {
                                    MezError::invalid_state(
                                        "runtime agent turn model profile is unavailable",
                                    )
                                })?;
                            self.append_agent_trace_turn_event(
                                &turn.pane_id,
                                &turn.turn_id,
                                &format!(
                                    "provider_request retrying reason=provider_output_limit attempt={output_limit_recovery_attempts}"
                                ),
                            )?;
                            continue;
                        }
                    }
                    if self.test_retry_provider_transport_failure(
                        &turn,
                        &error,
                        &mut context_limit_recovery_attempts,
                        output_limit_recovery_attempts,
                    )? {
                        continue;
                    }
                    self.integration
                        .runtime_metrics_mut()
                        .record_provider_failure();
                    self.fail_agent_turn_for_provider_error(
                        &turn,
                        provider.provider_id(),
                        &model_profile,
                        &error,
                    )?;
                    return Err(error);
                }
            }
        };
        execution.routing_token_usage_by_model = routing_token_usage_by_model;
        self.apply_agent_provider_execution_async(
            &turn,
            &model_profile,
            provider.provider_id(),
            mez_agent::ProviderContinuityOwner::new(
                provider.api_compatibility(),
                provider.provider_id(),
            ),
            execution,
            super::result_apply_async::ProviderExecutionApplyOptions {
                defer_external_actions: false,
                usage_settled: false,
            },
        )
        .await
    }
}
