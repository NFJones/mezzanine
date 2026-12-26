//! Original metadata-family custody on the existing claim-only persistence
//! lane. Only the accounting observation runs off actor. A writer claim returns
//! to the same nonclone pass; no descriptor snapshot executes or grants replay.

use super::{MetadataContinuation, ResponseContinuation};
use crate::error::{MezError, Result};
use crate::runtime::agent::metadata_effects::{
    ApprovedInlineMessage, RetainedMacroJudge, RuntimeMetadataEffectExecution,
};
use crate::runtime::agent::{RuntimeSessionService, metadata_effects::RuntimeMetadataEffectFamily};
use crate::runtime::agent_state::RuntimeProviderPersistenceIssuance;
use crate::runtime::control::{
    RuntimeOrderedForkDecision, RuntimeOrderedForkWork, RuntimePreparedOrderedFork,
};
use crate::runtime::{
    BlockedAgentApprovalRef, RuntimeAgentProviderPersistenceWork, RuntimeBudgetNativeClaim,
    RuntimeBudgetNativeClaimPreparation,
};

impl RuntimeSessionService {
    /// Keep the judge's response separate from the existing macro execution.
    /// The metadata worker only orders budget admission; it never runs the judge.
    pub(in crate::runtime::agent::provider_execution) fn stage_budget_macro_judge(
        &mut self,
        turn: &mez_agent::AgentTurnRecord,
        profile: &mez_agent::ModelProfile,
        step_index: usize,
        execution: mez_agent::AgentTurnExecution,
    ) -> Result<()> {
        let id = &turn.turn_id;
        // The judge request finished, but the parent macro turn has not.
        if execution.response.action_batch.is_some()
            || !execution.action_results.is_empty()
            || execution.final_turn
            || execution.terminal_state != mez_agent::AgentTurnState::Running
        {
            return Err(MezError::conflict("invalid macro judge completion shape"));
        }
        let decision =
            self.macro_judge_decision_from_response(id, step_index, &execution.response)?;
        match decision.outcome {
            mez_agent::MacroJudgeOutcome::StopFailure
            | mez_agent::MacroJudgeOutcome::FinishSuccess => {
                // These decisions retire the original run; they start no new step.
                return self.apply_macro_judge_decision(turn, step_index, decision);
            }
            mez_agent::MacroJudgeOutcome::Continue
            | mez_agent::MacroJudgeOutcome::ContinueWithAdaptedPrompt
            | mez_agent::MacroJudgeOutcome::RetryCurrentStep => {}
        }
        if !self.persistence.provider_settlement_uses_adapter()
            || self.retained_config_continuation_owns_turn(id)
            || self.agent_provider_persistence_generation(id).is_some()
        {
            return Err(MezError::conflict("macro judge cannot take writer custody"));
        }
        let run = self
            .agent
            .macro_runs_by_parent_turn
            .get(id)
            .cloned()
            .ok_or_else(|| MezError::invalid_state("original macro run is unavailable"))?;
        let child_binding = self
            .capture_native_cleanup_binding(&run.child_agent_id)
            .ok_or_else(|| MezError::conflict("original macro worker binding is unavailable"))?;
        let provider_id = execution.response.provider.clone();
        let judge = RetainedMacroJudge {
            run,
            child_binding,
            step_index,
            decision,
            execution,
        };
        let canonical = self
            .agent_turn_executions()
            .get(id)
            .cloned()
            .ok_or_else(|| MezError::invalid_state("original macro execution is unavailable"))?;
        let metadata = Self::begin_macro_judge_effect(turn.clone(), canonical.clone(), judge);
        let mut observations =
            crate::runtime::agent::outcome::RuntimeTerminalActionObservations::default();
        observations.observe(&canonical);
        let source = MetadataContinuation {
            response: ResponseContinuation {
                turn: turn.clone(),
                model_profile: profile.clone(),
                provider_id,
                execution: canonical,
                observations,
                defer_external_actions: true,
                search_workspace: None,
            },
            actions_before_metadata: 0,
            family: RuntimeMetadataEffectFamily::InlineMessages,
            metadata,
            fork_generation: None,
        };
        self.validate_metadata_phase(&source)?;
        self.agent
            .retained_metadata_continuations
            .insert(id.clone(), source);
        self.queue_metadata_phase(id).map(|_| ())
    }

    /// A late decision cannot select a different step or a rebound child.
    pub(in crate::runtime::agent) fn validate_retained_macro_judge(
        &self,
        turn: &mez_agent::AgentTurnRecord,
        judge: &RetainedMacroJudge,
    ) -> Result<()> {
        if self.agent.macro_runs_by_parent_turn.get(&turn.turn_id) != Some(&judge.run)
            || self.macro_judge_step_index_for_turn(&turn.turn_id) != Some(judge.step_index)
            || !self.subagent_cleanup_child_is_owned_by_turn(&judge.run.child_agent_id, turn)
            || self.subagent_descendant_is_fenced(&judge.run.child_agent_id)
            || self
                .capture_native_cleanup_binding(&judge.run.child_agent_id)
                .as_ref()
                != Some(&judge.child_binding)
            || !self
                .agent
                .macro_managed_subagent_agents
                .get(&judge.run.child_agent_id)
                .is_some_and(|owner| {
                    owner.parent_turn_id == turn.turn_id && owner.parent_agent_id == turn.agent_id
                })
            || judge.execution.request.turn_id != turn.turn_id
            || judge.execution.request.agent_id != turn.agent_id
        {
            return Err(MezError::conflict(
                "macro judge differs from its original run or child",
            ));
        }
        Ok(())
    }

    /// Classify without granting authority or dispatching a child step.
    pub(in crate::runtime::agent) fn approval_uses_stored_message_route(
        &self,
        action: &mez_agent::AgentAction,
    ) -> bool {
        action.action_type() == "send_message"
            && self.stored_message_actions_enabled()
            && self.approved_message_macro_target(action).is_none()
    }

    /// Classify without granting authority or dispatching a child step.
    pub(in crate::runtime::agent) fn approved_message_macro_target(
        &self,
        action: &mez_agent::AgentAction,
    ) -> Option<String> {
        let mez_agent::AgentActionPayload::SendMessage {
            recipient,
            content_type,
            ..
        } = &action.payload
        else {
            return None;
        };
        self.macro_managed_message_target(
            recipient,
            &crate::runtime::agent::runtime_maap_message_content_type(content_type),
        )
    }

    /// Transfer the decided occurrence into the original inline writer lane.
    pub(in crate::runtime::agent) fn stage_approved_inline_message(
        &mut self,
        turn: mez_agent::AgentTurnRecord,
        execution: mez_agent::AgentTurnExecution,
        request: &mez_agent::permissions::BlockedApprovalRequest,
        reference: BlockedAgentApprovalRef,
        controller: &mez_core::ids::ClientId,
        index: usize,
    ) -> Result<Option<usize>> {
        let id = turn.turn_id.clone();
        if !self.persistence_budget_subject_is_current(&turn)
            || !self.persistence.provider_settlement_uses_adapter()
            || self.retained_config_continuation_owns_turn(&id)
            || self.agent_provider_persistence_generation(&id).is_some()
        {
            return Err(MezError::conflict(
                "approved inline send cannot take writer custody",
            ));
        }
        let model_profile = self.agent_turn_model_profile(&id).cloned().ok_or_else(|| {
            MezError::invalid_state("approved send has no retained model profile")
        })?;
        let action = reference
            .message_action
            .ok_or_else(|| MezError::conflict("original approved send is unavailable"))?;
        let macro_target = reference.message_macro_target;
        let metadata = Self::begin_approved_inline_message(
            turn.clone(),
            execution.clone(),
            ApprovedInlineMessage {
                request: request.clone(),
                occurrence: reference.occurrence,
                controller: controller.clone(),
                action,
                index,
                policy: reference.config_decision_policy.ok_or_else(|| {
                    MezError::conflict("approved send has no decision-time policy")
                })?,
                macro_target,
            },
        );
        let mut observations =
            crate::runtime::agent::outcome::RuntimeTerminalActionObservations::default();
        observations.observe(&execution);
        let source = MetadataContinuation {
            response: ResponseContinuation {
                turn,
                model_profile,
                provider_id: execution.response.provider.clone(),
                execution,
                observations,
                defer_external_actions: true,
                search_workspace: None,
            },
            actions_before_metadata: 0,
            family: RuntimeMetadataEffectFamily::InlineMessages,
            metadata,
            fork_generation: None,
        };
        self.validate_metadata_phase(&source)?;
        self.agent
            .retained_metadata_continuations
            .insert(id.clone(), source);
        self.queue_metadata_phase(&id).map(|_| Some(1))
    }

    /// The accounting grant cannot replace current approval, policy or routing.
    pub(in crate::runtime::agent) fn validate_approved_inline_message(
        &self,
        source: &RuntimeMetadataEffectExecution,
    ) -> Result<()> {
        use mez_agent::permissions::{ApprovalDecision, BlockedApprovalState};
        let Some(approval) = &source.approved_message else {
            return Ok(());
        };
        let request = &approval.request;
        let turn = &source.turn;
        let current = self.permission_policy_for_turn(turn);
        let original = &approval.policy;
        let mez_agent::AgentActionPayload::SendMessage {
            recipient,
            content_type,
            ..
        } = &approval.action.payload
        else {
            return Err(MezError::conflict("approved inline send payload changed"));
        };
        let macro_target = self.macro_managed_message_target(
            recipient,
            &crate::runtime::agent::runtime_maap_message_content_type(content_type),
        );
        if request.state != BlockedApprovalState::Approved
            || request.decision != Some(ApprovalDecision::Approve)
            || request.action_kind != "send_message"
            || request.pane_id != turn.pane_id
            || request.requesting_agent_id != turn.agent_id
            || request.decided_by_client_id.as_deref() != Some(approval.controller.as_str())
            || !self.session.is_attached_primary(&approval.controller)
            || self.blocked_approvals().get(&request.id) != Some(request)
            || !self
                .agent
                .blocked_agent_approval_refs
                .get(&request.id)
                .is_some_and(|reference| {
                    std::sync::Arc::ptr_eq(&reference.occurrence, &approval.occurrence)
                        && reference.turn_id == turn.turn_id
                        && reference.action_id == approval.action.id
                        && reference.message_action.as_ref() == Some(&approval.action)
                })
            || current.preset != original.preset
            || current.approval_policy != original.approval_policy
            || current.approval_bypass() != original.approval_bypass()
            || current.rules() != original.rules()
            || current.trusted_directories != original.trusted_directories
            || macro_target != approval.macro_target
            || (macro_target.is_none() && self.stored_message_actions_enabled())
            || source.next_budget_effect()?.is_none()
        {
            return Err(MezError::conflict(
                "approved inline send lost original authority",
            ));
        }
        Ok(())
    }

    /// Construct the close-only future outside the common spawn poll frame.
    pub(in crate::runtime::agent::provider_execution) fn resume_agent_provider_execution_at_close_claim(
        &mut self,
        response: ResponseContinuation,
        count: usize,
    ) -> std::pin::Pin<Box<impl Future<Output = Result<mez_agent::AgentTurnExecution>> + '_>> {
        Box::pin(self.resume_agent_provider_execution_at_metadata(
            response,
            count,
            RuntimeMetadataEffectFamily::CloseAgents,
        ))
    }

    pub(in crate::runtime::agent::provider_execution) async fn resume_agent_provider_execution_at_metadata(
        &mut self,
        mut response: ResponseContinuation,
        count: usize,
        family: RuntimeMetadataEffectFamily,
    ) -> Result<mez_agent::AgentTurnExecution> {
        if !family.has_evidence(&response.execution) {
            return Box::pin(self.advance_metadata_family(response, count, family)).await;
        }
        if !self.runtime_budget_assembly_enabled() {
            let expected = self.metadata_suffix_predecessor(&response.turn, &response.execution)?;
            let executed = match family {
                RuntimeMetadataEffectFamily::Skills => self.execute_running_skill_actions_for_turn(
                    &response.turn,
                    &mut response.execution,
                ),
                RuntimeMetadataEffectFamily::McpDiscovery => self
                    .execute_running_mcp_discovery_actions_for_turn(
                        &response.turn,
                        &mut response.execution,
                    ),
                RuntimeMetadataEffectFamily::AgentDiscovery => self
                    .execute_running_list_agents_actions_for_turn(
                        &response.turn,
                        &mut response.execution,
                    ),
                RuntimeMetadataEffectFamily::InlineMessages => {
                    return Err(MezError::invalid_state("inline budget assembly changed"));
                }
                RuntimeMetadataEffectFamily::SpawnAgents => {
                    return Err(MezError::invalid_state("spawn budget assembly changed"));
                }
                RuntimeMetadataEffectFamily::CloseAgents => self
                    .execute_running_close_agent_actions_for_turn(
                        &response.turn,
                        &mut response.execution,
                    ),
            };
            response.observations.observe(&response.execution);
            let executed = self.settle_metadata_suffix_step(
                &response.turn,
                expected,
                &response.execution,
                executed,
            )?;
            let count =
                count.saturating_add(if family != RuntimeMetadataEffectFamily::AgentDiscovery {
                    executed
                } else {
                    0
                });
            return Box::pin(self.advance_metadata_family(response, count, family)).await;
        }
        match self.retain_metadata_phase(response, count, family, None)? {
            (execution, None) => Ok(execution),
            (_, Some(id)) => Box::pin(self.resume_completed_metadata_phase(&id)).await,
        }
    }

    /// Install the exact pass before queueing any writer work. A checked fork
    /// read stays actor-owned and is never copied into an admission descriptor.
    fn retain_metadata_phase(
        &mut self,
        response: ResponseContinuation,
        count: usize,
        family: RuntimeMetadataEffectFamily,
        fork: Option<Box<crate::runtime::agent::metadata_effects::PreparedSpawnFork>>,
    ) -> Result<(mez_agent::AgentTurnExecution, Option<String>)> {
        let id = response.turn.turn_id.clone();
        if self.agent.retained_metadata_continuations.contains_key(&id) {
            return Err(MezError::conflict(
                "original metadata phase already retained",
            ));
        }
        let mut metadata = Self::begin_metadata_effect_execution(
            response.turn.clone(),
            response.execution.clone(),
            family,
        );
        metadata.prepared_spawn_fork = fork;
        self.agent.retained_metadata_continuations.insert(
            id.clone(),
            MetadataContinuation {
                response,
                actions_before_metadata: count,
                family,
                metadata,
                fork_generation: None,
            },
        );
        let validation = (|| {
            let source = &self.agent.retained_metadata_continuations[&id];
            if self
                .agent_turn_executions()
                .get(&id)
                .is_some_and(|current| current != &source.response.execution)
            {
                return Err(MezError::invalid_state(
                    "metadata entry differs from canonical execution",
                ));
            }
            self.ensure_completion_settlement_source_current(
                &source.response.turn,
                &source.response.execution,
            )?;
            source.metadata.next_budget_effect()
        })();
        let pending = match validation {
            Ok(pending) => pending,
            Err(error) => {
                self.refuse_metadata_phase(&id, &error);
                return Err(error);
            }
        };
        let source = &self.agent.retained_metadata_continuations[&id];
        let execution = source.response.execution.clone();
        self.agent_turn_executions_mut()
            .insert(id.clone(), execution.clone());
        if pending.is_none() {
            return Ok((execution, Some(id)));
        }
        if !self.agent.retained_metadata_continuations[&id]
            .response
            .defer_external_actions
            || !self.persistence.provider_settlement_uses_adapter()
        {
            let error = MezError::invalid_state("metadata claim transport is unavailable");
            self.refuse_metadata_phase(&id, &error);
            return Err(error);
        }
        if self.agent_turn_is_human_paused(&id) {
            let source = &self.agent.retained_metadata_continuations[&id];
            let turn = source.response.turn.clone();
            let observations = source.response.observations.results().to_vec();
            let result = self.retain_human_paused_execution(&turn, execution, &observations);
            if let Err(error) = &result {
                self.refuse_metadata_phase(&id, error);
            }
            return result.map(|execution| (execution, None));
        }
        self.queue_metadata_phase(&id)
            .map(|execution| (execution, None))
    }

    pub(in crate::runtime::agent::provider_execution) fn resume_agent_provider_execution_at_spawn_claim(
        &mut self,
        continuation: super::SpawnContinuation,
    ) -> std::pin::Pin<Box<impl Future<Output = Result<mez_agent::AgentTurnExecution>> + '_>> {
        let retained = self
            .ensure_completion_settlement_source_current(
                &continuation.response.turn,
                &continuation.response.execution,
            )
            .and_then(|()| {
                // The predecessor has published the MCP prefix. An accepted
                // fork read also grants no authority to allocate a child.
                self.agent
                    .retained_metadata_continuations
                    .remove(&continuation.response.turn.turn_id);
                self.retain_metadata_phase(
                    continuation.response,
                    continuation.actions_before_spawn,
                    RuntimeMetadataEffectFamily::SpawnAgents,
                    continuation.prepared_fork.map(Box::new),
                )
            });
        Box::pin(async move {
            match retained? {
                (execution, None) => Ok(execution),
                (_, Some(id)) => Box::pin(self.resume_completed_metadata_phase(&id)).await,
            }
        })
    }

    async fn advance_metadata_family(
        &mut self,
        response: ResponseContinuation,
        count: usize,
        family: RuntimeMetadataEffectFamily,
    ) -> Result<mez_agent::AgentTurnExecution> {
        match family {
            RuntimeMetadataEffectFamily::Skills
                if self.needs_inline_message_claims(&response.execution) =>
            {
                Box::pin(self.resume_agent_provider_execution_at_metadata(
                    response,
                    count,
                    RuntimeMetadataEffectFamily::InlineMessages,
                ))
                .await
            }
            RuntimeMetadataEffectFamily::Skills => {
                Box::pin(self.resume_agent_provider_execution_after_skills(response, count, false))
                    .await
            }
            RuntimeMetadataEffectFamily::InlineMessages => {
                Box::pin(self.resume_agent_provider_execution_after_skills(response, count, true))
                    .await
            }
            RuntimeMetadataEffectFamily::McpDiscovery => {
                Box::pin(self.resume_agent_provider_execution_at_metadata(
                    response,
                    count,
                    RuntimeMetadataEffectFamily::AgentDiscovery,
                ))
                .await
            }
            RuntimeMetadataEffectFamily::AgentDiscovery => {
                Box::pin(self.resume_agent_provider_execution_after_metadata(response, count)).await
            }
            RuntimeMetadataEffectFamily::SpawnAgents => {
                Box::pin(self.resume_agent_provider_execution_after_claimed_spawn(response, count))
                    .await
            }
            RuntimeMetadataEffectFamily::CloseAgents => {
                Box::pin(self.resume_agent_provider_execution_at_config(
                    super::ConfigContinuation {
                        response,
                        actions_before_config: count,
                        config: None,
                    },
                ))
                .await
            }
        }
    }

    fn queue_metadata_phase(&mut self, id: &str) -> Result<mez_agent::AgentTurnExecution> {
        let source = self
            .agent
            .retained_metadata_continuations
            .get(id)
            .ok_or_else(|| MezError::invalid_state("original metadata source missing"))?;
        let execution = source.response.execution.clone();
        let turn = source.response.turn.clone();
        let model_profile = source.response.model_profile.clone();
        let provider_id = source.response.provider_id.clone();
        let budget_claim = Some(source.metadata.budget_claim.clone());
        let actions_executed_before_persistence = source.actions_before_metadata;
        let settled_action_results_before_persistence =
            source.response.observations.results().to_vec();
        let fork_spawn_route = source.metadata.next_fork_spawn_route()?;
        let local_metadata_route = source.metadata.next_local_metadata_route()?;
        let (generation, issuance) = self.mark_agent_provider_persistence_phase(id);
        if let Some(route) = fork_spawn_route {
            issuance.bind_fork_spawn_route(route);
        }
        if let Some(route) = local_metadata_route {
            issuance.bind_local_metadata_route(route);
        }
        let work = RuntimeAgentProviderPersistenceWork {
            issuance,
            phase: crate::runtime::agent_state::RuntimeProviderPersistencePhase::Metadata,
            budget_claim,
            #[cfg(test)]
            panic_at_effect_for_tests: None,
            turn,
            generation,
            model_profile,
            provider_id,
            execution: execution.clone(),
            fork_read: None,
            bookkeeping_read: None,
            memory_enabled: false,
            memory_store: None,
            memory_scopes: Vec::new(),
            memory_default_ttl_days: 0,
            issues_enabled: false,
            issue_store: None,
            issue_project: String::new(),
            issue_family_started: false,
            issue_query_freshness: Default::default(),
            actions_executed_before_persistence,
            settled_action_results_before_persistence,
        };
        if let Err(error) = self.queue_provider_persistence_work(work) {
            self.refuse_metadata_phase(id, &error);
            return Err(error);
        }
        Ok(execution)
    }

    pub(crate) fn prepare_budget_metadata_phase(
        &mut self,
        offered: &RuntimeAgentProviderPersistenceWork,
    ) -> RuntimeBudgetNativeClaimPreparation {
        let id = &offered.turn.turn_id;
        if !offered.is_metadata_phase()
            || !self.persistence_budget_subject_is_current(&offered.turn)
            || self.agent_provider_failure_is_refused(id)
        {
            return RuntimeBudgetNativeClaimPreparation::Refused;
        }
        let Some(source) = self.agent.retained_metadata_continuations.get(id) else {
            return RuntimeBudgetNativeClaimPreparation::Refused;
        };
        let Some(owner) = self.agent.agent_provider_persistence_generations.get(id) else {
            return RuntimeBudgetNativeClaimPreparation::Refused;
        };
        if owner.budget_work.as_deref() != Some(offered)
            || !owner.matches_turn(&offered.turn)
            || !owner.issuance.unclaimed()
            || owner.budget_claim.as_ref() != Some(&source.metadata.budget_claim)
            || !source.metadata.budget_claim.available()
            // While parked, an old copy of the exact descriptor is not a
            // wake. Only a queued probe can consume the observation slot.
            || (owner.budget_capacity_parked && !owner.budget_reoffer_queued)
        {
            return RuntimeBudgetNativeClaimPreparation::Refused;
        }
        if let Err(error) = self.validate_metadata_phase(source) {
            self.refuse_metadata_phase(id, &error);
            return RuntimeBudgetNativeClaimPreparation::Refused;
        }
        let coalesced = owner.budget_capacity_parked && self.budget_activity_read_is_in_flight(id);
        let Some(owner) = self
            .agent
            .agent_provider_persistence_generations
            .get_mut(id)
        else {
            return RuntimeBudgetNativeClaimPreparation::Refused;
        };
        owner.budget_reoffer_queued = false;
        owner.budget_retry_after =
            Some(std::time::Instant::now() + std::time::Duration::from_secs(1));
        // No probe starts in this actor turn. Keep the original positive
        // denial or capacity wait intact; a shared observation can wake the
        // scheduler, but only a new writer query can authorize this send.
        if coalesced {
            return RuntimeBudgetNativeClaimPreparation::Refused;
        }
        owner.budget_held = false;
        let now = crate::runtime::current_unix_millis();
        let clock = if owner.budget_capacity_parked {
            // The exact nonwriting probe needs no scheduler slot, but must
            // consume the same remaining active allowance as a writer query.
            self.restart_agent_turn_active_clock(id, now)
        } else {
            self.resume_agent_turn_deadline(id, now)
        };
        if clock.is_err() {
            return RuntimeBudgetNativeClaimPreparation::Refused;
        }
        let Some(mut source) = self.agent.retained_metadata_continuations.remove(id) else {
            return RuntimeBudgetNativeClaimPreparation::Refused;
        };
        if let Some(current) = self.agent_turn_ledger().turn(id) {
            source.response.turn.deadline_at_unix_millis = current.deadline_at_unix_millis;
            source.metadata.turn.deadline_at_unix_millis = current.deadline_at_unix_millis;
        }
        let prepared = self.prepare_budget_metadata_effect_claim(&source.metadata);
        self.agent
            .retained_metadata_continuations
            .insert(id.clone(), source);
        prepared
    }

    #[cfg(test)]
    pub(crate) async fn finish_budget_inline_phase(
        &mut self,
        claim: RuntimeBudgetNativeClaim,
    ) -> Result<bool> {
        self.finish_budget_inline_phase_ordered(claim)
            .await
            .map(|(accepted, work)| {
                assert!(work.is_none(), "ordered forks require the writer transport");
                accepted
            })
    }

    /// Transfers a fresh fork offer to the writer without completing its action.
    pub(crate) async fn finish_budget_inline_phase_ordered(
        &mut self,
        claim: RuntimeBudgetNativeClaim,
    ) -> Result<(bool, Option<Box<RuntimeOrderedForkWork>>)> {
        if !claim.is_metadata_effect() {
            return Box::pin(self.finish_budget_config_phase(claim))
                .await
                .map(|accepted| (accepted, None));
        }
        let id = claim.subject().0.to_owned();
        let Some(source) = self.agent.retained_metadata_continuations.get(&id) else {
            return Ok((false, None));
        };
        if !claim.matches_metadata_source(&source.metadata) {
            return Ok((false, None));
        }
        if !self
            .agent
            .agent_provider_persistence_generations
            .get(&id)
            .is_some_and(|owner| {
                owner.matches_turn(&source.response.turn)
                    && owner.issuance.unclaimed()
                    && owner.budget_claim.as_ref() == Some(&source.metadata.budget_claim)
            })
        {
            return Ok((false, None));
        }
        if let Err(error) = self.validate_metadata_phase(source) {
            self.refuse_metadata_phase(&id, &error);
            return Err(error);
        }
        let generation = self.agent_provider_persistence_generation(&id);
        let mut source = self
            .agent
            .retained_metadata_continuations
            .remove(&id)
            .ok_or_else(|| MezError::invalid_state("original metadata phase disappeared"))?;
        let result = self.apply_budget_metadata_effect_claim(&mut source.metadata, claim);
        if let Some(work) = source.metadata.ordered_fork_work.take() {
            self.agent
                .retained_metadata_continuations
                .insert(id, source);
            return Ok((false, Some(work)));
        }
        if source.metadata.macro_judge.is_some() {
            match result {
                Ok(Some(_)) => {
                    if let Some(generation) = generation {
                        self.clear_agent_provider_persistence_generation(&id, generation);
                    }
                    return Ok((true, None));
                }
                Err(error) => {
                    // A child/join may already exist. Do not feed the pre-handoff
                    // execution into generic provider-failure settlement.
                    if let Some(generation) = generation {
                        self.retire_queued_provider_settlement(&id, generation);
                        self.clear_agent_provider_persistence_generation(&id, generation);
                    }
                    self.agent
                        .retained_metadata_continuations
                        .insert(id.clone(), source);
                    if let Some(current) = self.capture_provider_failure_source(&id) {
                        self.retain_provider_failure_refusal(
                            current,
                            &error,
                            MezError::conflict(
                                "macro judgment handoff refused; decision cannot be replayed",
                            ),
                        );
                    }
                    return Err(error);
                }
                Ok(None) => {}
            }
        }
        Box::pin(self.settle_metadata_phase_step(id, source, result))
            .await
            .map(|accepted| (accepted, None))
    }

    /// The writer retains destructive custody. An expired, retired or changed
    /// source may only discard its still-unbound pane, not advance any action.
    pub(crate) async fn finish_ordered_fork_publication(
        &mut self,
        id: String,
        issuance: RuntimeProviderPersistenceIssuance,
        child: RuntimePreparedOrderedFork,
        result: Result<()>,
        allow_adoption: bool,
    ) -> RuntimeOrderedForkDecision {
        let refusal = |service: &Self| {
            if service.ordered_fork_target_is_live(&issuance) {
                RuntimeOrderedForkDecision::Retain
            } else {
                RuntimeOrderedForkDecision::Compensate
            }
        };
        let next = self
            .agent
            .retained_metadata_continuations
            .get(&id)
            .and_then(|source| {
                let route = issuance.fork_spawn_route()?;
                let owner = self.agent.agent_provider_persistence_generations.get(&id)?;
                if !allow_adoption
                    || issuance.withdrawn()
                    || owner.issuance != issuance
                    || !owner.matches_turn(&source.response.turn)
                    || owner.budget_claim.as_ref() != Some(&source.metadata.budget_claim)
                    || !source.metadata.budget_claim.transferred()
                    || !self.persistence_budget_subject_is_current(&source.response.turn)
                    || self.agent_provider_failure_is_refused(&id)
                    || self.ensure_completion_admission_open().is_err()
                    || self.validate_metadata_phase(source).is_err()
                {
                    return None;
                }
                source
                    .metadata
                    .next_budget_effect()
                    .ok()
                    .flatten()
                    .filter(|(_, action)| action.id == route.action_id)
            });
        let Some((index, action)) = next else {
            self.discard_ordered_fork_pane(child);
            return refusal(self);
        };
        let Some(mut source) = self.agent.retained_metadata_continuations.remove(&id) else {
            self.discard_ordered_fork_pane(child);
            return refusal(self);
        };
        let spawn =
            match result.and_then(|()| self.validate_ordered_fork_adoption(&child, &issuance)) {
                Ok(()) => self.adopt_ordered_fork_pane(child),
                Err(error) => {
                    self.discard_ordered_fork_pane(child);
                    Err(error)
                }
            };
        let decision = if spawn.is_ok() {
            RuntimeOrderedForkDecision::Adopted
        } else {
            refusal(self)
        };
        let step = self
            .finish_ordered_fork_metadata_step(&mut source.metadata, index, &action, spawn)
            .map(Some);
        let _ = Box::pin(self.settle_metadata_phase_step(id, source, step)).await;
        decision
    }

    /// Common retirement and suffix scheduling for an original metadata effect.
    async fn settle_metadata_phase_step(
        &mut self,
        id: String,
        mut source: MetadataContinuation,
        result: Result<Option<usize>>,
    ) -> Result<bool> {
        source.response.execution = source.metadata.execution().clone();
        source
            .response
            .observations
            .observe(&source.response.execution);
        if let Ok(Some(count)) = &result
            && source.family != RuntimeMetadataEffectFamily::AgentDiscovery
        {
            source.actions_before_metadata = source.actions_before_metadata.saturating_add(*count);
        }
        self.agent
            .retained_metadata_continuations
            .insert(id.clone(), source);
        match result {
            Err(error) => {
                let source = &self.agent.retained_metadata_continuations[&id];
                let error = if let Some(approval) = &source.metadata.approved_message
                    && source.response.execution.action_results[approval.index].is_terminal()
                {
                    let execution = source.response.execution.clone();
                    self.retain_settled_results_after_application_error(
                        &id,
                        &execution,
                        std::slice::from_ref(&execution.action_results[approval.index]),
                        error,
                    )
                } else {
                    error
                };
                self.refuse_metadata_phase(&id, &error);
                Err(error)
            }
            Ok(None) => {
                if self.agent.retained_metadata_continuations[&id]
                    .metadata
                    .approved_message
                    .is_some()
                    && self.budget_persistence_is_numerically_held(&id)
                    && self
                        .agent
                        .agent_scheduler
                        .running_turns()
                        .any(|work| work.turn_id == id)
                {
                    self.agent.agent_scheduler.wait_running(&id)?;
                    if let Some(owner) = self
                        .agent
                        .agent_provider_persistence_generations
                        .get_mut(&id)
                    {
                        owner.budget_capacity_parked = true;
                    }
                    self.reconcile_active_turn_sleep_inhibition();
                    self.start_ready_agent_turns()?;
                }
                self.reoffer_budget_persistence_work();
                Ok(false)
            }
            Ok(Some(_)) => {
                self.clear_agent_provider_persistence_pending(&id);
                if let Some(approval) = &self.agent.retained_metadata_continuations[&id]
                    .metadata
                    .approved_message
                {
                    let index = approval.index;
                    let approval_id = approval.request.id.clone();
                    let turn = self.agent.retained_metadata_continuations[&id]
                        .response
                        .turn
                        .clone();
                    let execution = self.agent.retained_metadata_continuations[&id]
                        .response
                        .execution
                        .clone();
                    let settled = (|| {
                        let result = &execution.action_results[index];
                        if result.is_terminal() {
                            self.append_action_result_context_if_absent(&id, result)?;
                        }
                        self.finalize_settled_outbound_message_previews(
                            &turn.pane_id,
                            &id,
                            &execution,
                        )
                    })();
                    if let Err(error) = settled {
                        self.refuse_metadata_phase(&id, &error);
                        return Err(error);
                    }
                    if self.action_result_has_live_join(&id, &execution.action_results[index])
                        && execution.terminal_state == mez_agent::AgentTurnState::Running
                    {
                        // The exact live child owns this Running slot. Park the
                        // parent before starting the child, even at capacity one.
                        let parked = (|| {
                            self.flush_ordered_provider_headers(&turn.pane_id, &execution)?;
                            self.agent.agent_scheduler.wait_running(&id)?;
                            self.agent_turn_ledger_mut()
                                .finish_turn(&id, mez_agent::AgentTurnState::Blocked)?;
                            self.reconcile_active_turn_sleep_inhibition();
                            Ok(())
                        })();
                        if let Err(error) = parked {
                            self.refuse_metadata_phase(&id, &error);
                            return Err(error);
                        }
                        self.agent.retained_metadata_continuations.remove(&id);
                        // A synchronous startup failure now settles through
                        // the original child dependency, not an unissued pass.
                        self.start_ready_agent_turns()?;
                        return Ok(true);
                    }
                    let original = self.agent.retained_metadata_continuations.remove(&id);
                    return match self.finish_approved_action_execution(
                        &turn,
                        execution,
                        &approval_id,
                        index,
                    ) {
                        Ok(_) => Ok(true),
                        Err(error) => {
                            if let Some(original) = original {
                                self.agent
                                    .retained_metadata_continuations
                                    .insert(id.clone(), original);
                            }
                            self.refuse_metadata_phase(&id, &error);
                            Err(error)
                        }
                    };
                }
                let pending = self.agent.retained_metadata_continuations[&id]
                    .metadata
                    .next_budget_effect();
                match pending {
                    Err(error) => {
                        self.refuse_metadata_phase(&id, &error);
                        Err(error)
                    }
                    Ok(Some(_)) => self.queue_metadata_phase(&id).map(|_| true),
                    Ok(None) => Box::pin(self.resume_completed_metadata_phase(&id))
                        .await
                        .map(|_| true),
                }
            }
        }
    }

    /// Move the original continuation; the replacement is diagnostic only.
    /// A new family captures its own eligibility from this genuine boundary,
    /// while the final family's pass survives every fallible suffix exit.
    async fn resume_completed_metadata_phase(
        &mut self,
        id: &str,
    ) -> Result<mez_agent::AgentTurnExecution> {
        let source = self
            .agent
            .retained_metadata_continuations
            .get_mut(id)
            .ok_or_else(|| MezError::invalid_state("original metadata source disappeared"))?;
        let mut observations = Default::default();
        super::super::super::outcome::RuntimeTerminalActionObservations::observe_results(
            &mut observations,
            source.response.observations.results(),
        );
        let snapshot = ResponseContinuation {
            turn: source.response.turn.clone(),
            model_profile: source.response.model_profile.clone(),
            provider_id: source.response.provider_id.clone(),
            execution: source.response.execution.clone(),
            observations,
            defer_external_actions: source.response.defer_external_actions,
            search_workspace: source.response.search_workspace.clone(),
        };
        let response = std::mem::replace(&mut source.response, snapshot);
        let count = source.actions_before_metadata;
        let family = source.family;
        let has_successor = match family {
            RuntimeMetadataEffectFamily::Skills => {
                self.needs_inline_message_claims(&response.execution)
            }
            RuntimeMetadataEffectFamily::McpDiscovery => {
                RuntimeMetadataEffectFamily::AgentDiscovery.has_evidence(&response.execution)
            }
            _ => false,
        };
        if has_successor {
            self.agent.retained_metadata_continuations.remove(id);
        }
        match Box::pin(self.advance_metadata_family(response, count, family)).await {
            Ok(execution) => {
                if !has_successor
                    && self
                        .agent
                        .retained_metadata_continuations
                        .get(id)
                        .is_some_and(|source| {
                            source.family == family && source.fork_generation.is_none()
                        })
                {
                    self.agent.retained_metadata_continuations.remove(id);
                }
                Ok(execution)
            }
            Err(error) => {
                self.refuse_metadata_phase(id, &error);
                Err(error)
            }
        }
    }

    /// Preserve the independently validated child result while a later action
    /// owns the writer lane. Never use the callback to repair a divergent pass.
    pub(in crate::runtime::agent) fn observe_join_in_response_phase(
        &mut self,
        id: &str,
        index: usize,
        result: &mez_agent::ActionResult,
    ) {
        if let Some(mut source) = self.agent.retained_metadata_continuations.remove(id) {
            if let Some(expected) = self.agent_turn_executions().get(id)
                && expected == &source.response.execution
                && source
                    .metadata
                    .observe_joined_result(expected, index, result)
            {
                source.response.execution = source.metadata.execution().clone();
                source
                    .response
                    .observations
                    .observe(&source.response.execution);
            }
            self.agent
                .retained_metadata_continuations
                .insert(id.to_owned(), source);
        }
        if let Some(mut source) = self.agent.retained_config_continuations.remove(id) {
            if let Some(expected) = self.agent_turn_executions().get(id)
                && expected == &source.response.execution
                && let Some(config) = &mut source.config
                && config.observe_joined_result(expected, index, result)
            {
                source.response.execution = config.execution().clone();
                source
                    .response
                    .observations
                    .observe(&source.response.execution);
            }
            self.agent
                .retained_config_continuations
                .insert(id.to_owned(), source);
        }
    }

    fn validate_metadata_phase(&self, source: &MetadataContinuation) -> Result<()> {
        if source.response.execution != *source.metadata.execution()
            || self
                .agent_turn_executions()
                .get(&source.response.turn.turn_id)
                != Some(&source.response.execution)
        {
            return Err(MezError::invalid_state(
                "metadata phase differs from original canonical source",
            ));
        }
        self.ensure_completion_settlement_source_current(
            &source.response.turn,
            &source.response.execution,
        )?;
        if source
            .response
            .search_workspace
            .as_deref()
            .is_some_and(|original| {
                original != &self.search_suffix_workspace(&source.response.turn)
            })
        {
            return Err(MezError::conflict(
                "retained search suffix workspace or store destination changed before metadata effect",
            ));
        }
        if let Some(judge) = &source.metadata.macro_judge {
            self.validate_retained_macro_judge(&source.response.turn, judge)?;
        }
        self.validate_approved_inline_message(&source.metadata)
    }

    /// Data for explicit Resume after the caller proves the writer is unissued.
    /// The work descriptor identifies the owner, not its newest joined results.
    pub(in crate::runtime::agent) fn quiescent_inline_response_source(
        &self,
        work: &RuntimeAgentProviderPersistenceWork,
    ) -> Result<(mez_agent::AgentTurnExecution, Vec<mez_agent::ActionResult>)> {
        let id = &work.turn.turn_id;
        let original =
            || MezError::invalid_state("inline Resume source differs from its original owner");
        let response = if work.is_metadata_phase() {
            let source = self
                .agent
                .retained_metadata_continuations
                .get(id)
                .ok_or_else(original)?;
            if work.budget_claim.as_ref() != Some(&source.metadata.budget_claim) {
                return Err(original());
            }
            self.validate_metadata_phase(source)?;
            &source.response
        } else if work.is_config_phase() {
            let source = self
                .agent
                .retained_config_continuations
                .get(id)
                .ok_or_else(original)?;
            let config = source.config.as_ref().ok_or_else(original)?;
            if work.budget_claim.as_ref() != Some(&config.budget_claim)
                || config.execution() != &source.response.execution
            {
                return Err(original());
            }
            self.validate_config_phase_source(source)?;
            &source.response
        } else {
            return Err(original());
        };
        Ok((
            response.execution.clone(),
            response.observations.results().to_vec(),
        ))
    }

    /// Idle reconciliation only validates or retires an unissued phase. A
    /// live writer query or an uncollected result still owns its claim cell.
    pub(in crate::runtime::agent::provider_execution) fn reconcile_retained_metadata_continuations(
        &mut self,
    ) -> Result<usize> {
        let ids = self
            .agent
            .retained_metadata_continuations
            .keys()
            .cloned()
            .collect::<Vec<_>>();
        let mut retired = 0usize;
        for id in ids {
            let source = &self.agent.retained_metadata_continuations[&id];
            let original = source.response.turn.clone();
            let generation = self.agent_provider_persistence_generation(&id);
            if generation.is_some() && !self.budget_persistence_claim_is_quiescent(&id) {
                continue;
            }
            if !self.retained_config_binding_current(&original) {
                if let Some(current) = self.agent_turn_ledger().turn(&id).cloned()
                    && matches!(
                        current.state,
                        mez_agent::AgentTurnState::Running | mez_agent::AgentTurnState::Blocked
                    )
                    && current.conversation_id == original.conversation_id
                    && current.agent_id == original.agent_id
                    && current.pane_id == original.pane_id
                {
                    self.finish_agent_turn_without_shell_session(
                        &current,
                        mez_agent::AgentTurnState::Interrupted,
                    )?;
                    let _ = self.agent.agent_scheduler.cancel(&id);
                }
                if let Some(generation) = generation {
                    self.retire_queued_provider_settlement(&id, generation);
                    self.clear_agent_provider_persistence_generation(&id, generation);
                }
                self.agent.retained_metadata_continuations.remove(&id);
                retired = retired.saturating_add(1);
            } else if generation.is_some()
                && !self.agent_turn_is_human_paused(&id)
                && !self.agent_provider_failure_is_refused(&id)
                && let Err(error) = self.validate_metadata_phase(source)
            {
                self.refuse_metadata_phase(&id, &error);
                retired = retired.saturating_add(1);
            }
        }
        Ok(retired)
    }

    fn refuse_metadata_phase(&mut self, id: &str, error: &MezError) {
        let Some(source) = self.agent.retained_metadata_continuations.get(id) else {
            return;
        };
        let turn = source.response.turn.clone();
        let provider = source.response.provider_id.clone();
        let profile = source.response.model_profile.clone();
        if let Some(generation) = self.agent_provider_persistence_generation(id) {
            self.retire_queued_provider_settlement(id, generation);
        }
        self.clear_agent_provider_persistence_pending(id);
        self.fail_agent_turn_after_provider_completion_application_error(
            &turn,
            &provider,
            Some(&profile),
            error,
        );
    }
}
