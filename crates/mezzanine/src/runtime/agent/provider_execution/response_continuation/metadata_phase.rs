//! Original metadata-family custody on the existing claim-only persistence
//! lane. Only the accounting observation runs off actor. A writer claim returns
//! to the same nonclone pass; no descriptor snapshot executes or grants replay.

use super::{MetadataContinuation, ResponseContinuation};
use crate::error::{MezError, Result};
use crate::runtime::agent::{RuntimeSessionService, metadata_effects::RuntimeMetadataEffectFamily};
use crate::runtime::{
    RuntimeAgentProviderPersistenceWork, RuntimeBudgetNativeClaim,
    RuntimeBudgetNativeClaimPreparation,
};

impl RuntimeSessionService {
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
            let executed = match family {
                RuntimeMetadataEffectFamily::Skills => self
                    .execute_running_skill_actions_for_turn(
                        &response.turn,
                        &mut response.execution,
                    )?,
                RuntimeMetadataEffectFamily::McpDiscovery => self
                    .execute_running_mcp_discovery_actions_for_turn(
                        &response.turn,
                        &mut response.execution,
                    )?,
                RuntimeMetadataEffectFamily::AgentDiscovery => self
                    .execute_running_list_agents_actions_for_turn(
                        &response.turn,
                        &mut response.execution,
                    )?,
                RuntimeMetadataEffectFamily::InlineMessages => {
                    return Err(MezError::invalid_state("inline budget assembly changed"));
                }
                RuntimeMetadataEffectFamily::CloseAgents => self
                    .execute_running_close_agent_actions_for_turn(
                        &response.turn,
                        &mut response.execution,
                    )?,
            };
            response.observations.observe(&response.execution);
            let count =
                count.saturating_add(if family != RuntimeMetadataEffectFamily::AgentDiscovery {
                    executed
                } else {
                    0
                });
            return Box::pin(self.advance_metadata_family(response, count, family)).await;
        }
        let id = response.turn.turn_id.clone();
        if self.agent.retained_metadata_continuations.contains_key(&id) {
            return Err(MezError::conflict(
                "original metadata phase already retained",
            ));
        }
        let metadata = Self::begin_metadata_effect_execution(
            response.turn.clone(),
            response.execution.clone(),
            family,
        );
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
            return Box::pin(self.resume_completed_metadata_phase(&id)).await;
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
            return result;
        }
        self.queue_metadata_phase(&id)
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
        let (generation, issuance) = self.mark_agent_provider_persistence_phase(id);
        let work = RuntimeAgentProviderPersistenceWork {
            issuance,
            config_effect: false,
            metadata_effect: true,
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
        if !offered.metadata_effect
            || offered.config_effect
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
        {
            return RuntimeBudgetNativeClaimPreparation::Refused;
        }
        if let Err(error) = self.validate_metadata_phase(source) {
            self.refuse_metadata_phase(id, &error);
            return RuntimeBudgetNativeClaimPreparation::Refused;
        }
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
        owner.budget_held = false;
        if self
            .resume_agent_turn_deadline(id, crate::runtime::current_unix_millis())
            .is_err()
        {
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

    pub(crate) async fn finish_budget_inline_phase(
        &mut self,
        claim: RuntimeBudgetNativeClaim,
    ) -> Result<bool> {
        if !claim.is_metadata_effect() {
            return Box::pin(self.finish_budget_config_phase(claim)).await;
        }
        let id = claim.subject().0.to_owned();
        let Some(source) = self.agent.retained_metadata_continuations.get(&id) else {
            return Ok(false);
        };
        if !claim.matches_metadata_source(&source.metadata) {
            return Ok(false);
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
            return Ok(false);
        }
        if let Err(error) = self.validate_metadata_phase(source) {
            self.refuse_metadata_phase(&id, &error);
            return Err(error);
        }
        let mut source = self
            .agent
            .retained_metadata_continuations
            .remove(&id)
            .ok_or_else(|| MezError::invalid_state("original metadata phase disappeared"))?;
        let result = self.apply_budget_metadata_effect_claim(&mut source.metadata, claim);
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
                self.refuse_metadata_phase(&id, &error);
                Err(error)
            }
            Ok(None) => Ok(false),
            Ok(Some(_)) => {
                self.clear_agent_provider_persistence_pending(&id);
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
        )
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
