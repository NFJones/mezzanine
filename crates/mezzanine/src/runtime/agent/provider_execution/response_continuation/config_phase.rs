//! Claim-only config phases use the existing serialized persistence transport.
//! Cloneable descriptors are diagnostic offers; the nonclone pass stays here.
//! The raw accounting reader runs off actor, then one synchronous config effect
//! consumes its original permit before any asynchronous suffix is entered.

use super::{ConfigContinuation, ResponseContinuation};
use crate::error::{MezError, Result};
use crate::runtime::agent::RuntimeSessionService;
use crate::runtime::{
    RuntimeAgentProviderPersistenceWork, RuntimeBudgetNativeClaim,
    RuntimeBudgetNativeClaimPreparation,
};

impl RuntimeSessionService {
    #[cfg(test)]
    pub(crate) fn inject_config_phase_fault_for_tests(&mut self, turn: &str, stage: &'static str) {
        self.agent.config_phase_fault_for_tests = Some((turn.to_owned(), stage));
    }

    #[cfg(test)]
    pub(in crate::runtime::agent) fn take_config_phase_fault_for_tests(
        &mut self,
        turn: &str,
        stage: &'static str,
    ) -> Result<()> {
        if self
            .agent
            .config_phase_fault_for_tests
            .as_ref()
            .is_some_and(|fault| fault.0 == turn && fault.1 == stage)
        {
            self.agent.config_phase_fault_for_tests = None;
            return Err(MezError::invalid_state(format!(
                "injected config {stage} failure"
            )));
        }
        Ok(())
    }

    #[cfg(test)]
    pub(crate) fn config_phase_refusal_for_tests(
        &self,
        turn: &str,
    ) -> Option<(
        mez_agent::AgentTurnExecution,
        Vec<mez_agent::ActionResult>,
        String,
    )> {
        let source = self.agent.retained_config_continuations.get(turn)?;
        let cause = self.provider_failure_cause_for_tests(turn)?;
        Some((
            source.response.execution.clone(),
            source.response.observations.results().to_vec(),
            cause.message().to_owned(),
        ))
    }

    pub(in crate::runtime::agent) fn retain_budget_config_phase(
        &mut self,
        source: ConfigContinuation,
    ) -> Result<mez_agent::AgentTurnExecution> {
        let turn = &source.response.turn;
        let id = turn.turn_id.clone();
        if self.agent.retained_config_continuations.contains_key(&id) {
            return Err(MezError::conflict("original config phase already retained"));
        }
        let config = source
            .config
            .as_ref()
            .ok_or_else(|| MezError::invalid_state("config phase has no original pass"))?;
        let execution = config.execution().clone();
        let turn = turn.clone();
        let budget_claim = config.budget_claim.clone();
        let model_profile = source.response.model_profile.clone();
        let provider_id = source.response.provider_id.clone();
        let actions_before_config = source.actions_before_config;
        let observations = source.response.observations.results().to_vec();
        // Custody precedes staging and queueing: either can fail after the
        // prior config effect has already committed. Never drop that pass.
        self.agent
            .retained_config_continuations
            .insert(id.clone(), source);
        if let Some(expected) = self.agent_turn_executions().get(&id).cloned() {
            let publication = self.publish_config_phase_execution(&turn, &expected, &execution);
            if let Err(error) = publication {
                if let Some(source) = self.agent.retained_config_continuations.remove(&id) {
                    self.retain_config_phase_error(source, &error);
                }
                return Err(error);
            }
        }
        self.agent_turn_executions_mut()
            .insert(id.clone(), execution.clone());
        let (generation, issuance) = self.mark_agent_provider_persistence_phase(&id);
        let work = RuntimeAgentProviderPersistenceWork {
            issuance,
            config_effect: true,
            #[cfg(test)]
            panic_at_effect_for_tests: None,
            budget_claim: Some(budget_claim),
            turn: turn.clone(),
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
            actions_executed_before_persistence: actions_before_config,
            settled_action_results_before_persistence: observations,
        };
        #[cfg(test)]
        let queued = self
            .take_config_phase_fault_for_tests(&id, "requeue")
            .and_then(|()| self.queue_provider_persistence_work(work));
        #[cfg(not(test))]
        let queued = self.queue_provider_persistence_work(work);
        if let Err(error) = queued {
            if let Some(source) = self.agent.retained_config_continuations.remove(&id) {
                self.retain_config_phase_error(source, &error);
            }
            return Err(error);
        }
        Ok(execution)
    }

    /// Exact original descriptor only; a caller clone cannot reconstruct the
    /// pass, substitute its cell or adopt a same-text response after Stop.
    pub(crate) fn prepare_budget_config_phase(
        &mut self,
        offered: &RuntimeAgentProviderPersistenceWork,
    ) -> RuntimeBudgetNativeClaimPreparation {
        let id = &offered.turn.turn_id;
        if self
            .agent
            .retained_config_continuations
            .get(id)
            .is_none_or(|source| self.validate_config_phase_source(source).is_err())
        {
            return RuntimeBudgetNativeClaimPreparation::Refused;
        }
        let Some(owner) = self
            .agent
            .agent_provider_persistence_generations
            .get_mut(id)
        else {
            return RuntimeBudgetNativeClaimPreparation::Refused;
        };
        if owner.budget_work.as_deref() != Some(offered) || !owner.issuance.unclaimed() {
            return RuntimeBudgetNativeClaimPreparation::Refused;
        }
        if !owner.matches_turn(&offered.turn) || owner.issuance != offered.issuance {
            return RuntimeBudgetNativeClaimPreparation::Refused;
        }
        owner.budget_reoffer_queued = false;
        owner.budget_retry_after =
            Some(std::time::Instant::now() + std::time::Duration::from_secs(1));
        let Some(source) = self.agent.retained_config_continuations.remove(id) else {
            return RuntimeBudgetNativeClaimPreparation::Refused;
        };
        let prepared = source
            .config
            .as_ref()
            .map_or(RuntimeBudgetNativeClaimPreparation::Refused, |config| {
                self.prepare_budget_config_effect_claim(config)
            });
        self.agent
            .retained_config_continuations
            .insert(id.clone(), source);
        prepared
    }

    /// No replay on errors: preserve the original mutated pass, observation
    /// prefix and cause under existing completion refusal before returning.
    pub(crate) async fn finish_budget_config_phase(
        &mut self,
        claim: RuntimeBudgetNativeClaim,
    ) -> Result<bool> {
        let id = claim.subject().0.to_owned();
        let Some(mut source) = self.agent.retained_config_continuations.remove(&id) else {
            return Ok(false);
        };
        let original_phase = self
            .agent
            .agent_provider_persistence_generations
            .get(&id)
            .is_some_and(|owner| {
                owner.matches_turn(&source.response.turn)
                    && owner.issuance.unclaimed()
                    && source.config.as_ref().is_some_and(|config| {
                        owner.budget_claim.as_ref() == Some(&config.budget_claim)
                    })
            });
        if !original_phase {
            self.agent.retained_config_continuations.insert(id, source);
            return Ok(false);
        }
        if let Err(error) = self.validate_config_phase_source(&source) {
            self.retain_config_phase_error(source, &error);
            return Err(error);
        }
        let result = if let Some(config) = &mut source.config {
            self.apply_budget_config_effect_claim(config, claim)
        } else {
            Ok(None)
        };
        // Even a returned executor error may follow result assignment. Capture
        // the actual pass, never a synthetic Failed/Running projection.
        let expected = source.response.execution.clone();
        if let Some(config) = &source.config {
            source.response.observations.observe(config.execution());
            source.response.execution = config.execution().clone();
        }
        let completed = match result {
            Ok(Some(count)) => {
                source.actions_before_config = source.actions_before_config.saturating_add(count);
                self.publish_config_phase_execution(
                    &source.response.turn,
                    &expected,
                    &source.response.execution,
                )
                .map(|()| true)
            }
            Ok(None) => Ok(false),
            Err(error) => Err(error),
        };
        match completed {
            Ok(false) => {
                self.agent.retained_config_continuations.insert(id, source);
                Ok(false)
            }
            Err(error) => {
                // Best-effort canonical publication preserves strict owner
                // checks; the retained actual pass survives a staging failure.
                let _ = self.publish_config_phase_execution(
                    &source.response.turn,
                    &expected,
                    &source.response.execution,
                );
                self.retain_config_phase_error(source, &error);
                Err(error)
            }
            Ok(true) => {
                self.clear_agent_provider_persistence_pending(&id);
                let pending = source.config.as_ref().map_or_else(
                    || Err(MezError::invalid_state("config pass disappeared")),
                    |config| config.next_budget_effect(),
                );
                match pending {
                    Err(error) => {
                        self.retain_config_phase_error(source, &error);
                        Err(error)
                    }
                    Ok(actions) if !actions.is_empty() => {
                        self.retain_budget_config_phase(source).map(|_| true)
                    }
                    Ok(_) => {
                        // Move the original response into the suffix. Only a
                        // diagnostic snapshot stays beside the nonclone pass;
                        // it is never replayed or reconstructed into authority.
                        let mut observations = Default::default();
                        super::super::super::outcome::RuntimeTerminalActionObservations::observe_results(
                            &mut observations, source.response.observations.results(),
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
                        let count = source.actions_before_config;
                        self.agent
                            .retained_config_continuations
                            .insert(id.clone(), source);
                        match Box::pin(
                            self.resume_agent_provider_execution_after_config(response, count),
                        )
                        .await
                        {
                            Ok(_) => {
                                self.agent.retained_config_continuations.remove(&id);
                                Ok(true)
                            }
                            Err(error) => {
                                if let Some(source) =
                                    self.agent.retained_config_continuations.remove(&id)
                                {
                                    self.retain_config_phase_error(source, &error);
                                }
                                Err(error)
                            }
                        }
                    }
                }
            }
        }
    }

    /// Install original custody before owner-aware refusal. The obsolete
    /// transport generation is not responsible for reporting suffix errors.
    fn retain_config_phase_error(&mut self, source: ConfigContinuation, error: &MezError) {
        let turn = source.response.turn.clone();
        let profile = source.response.model_profile.clone();
        let provider = source.response.provider_id.clone();
        if let Some(config) = &source.config {
            // The suffix may have observed additional effects before returning
            // an error. Publish only from this original config prefix; never
            // overwrite a concurrently advanced or divergent canonical source.
            let _ = self.publish_config_phase_execution(
                &turn,
                config.execution(),
                &source.response.execution,
            );
        }
        self.agent
            .retained_config_continuations
            .insert(turn.turn_id.clone(), source);
        if let Some(generation) = self.agent_provider_persistence_generation(&turn.turn_id) {
            self.retire_queued_provider_settlement(&turn.turn_id, generation);
        }
        self.clear_agent_provider_persistence_pending(&turn.turn_id);
        self.fail_agent_turn_after_provider_completion_application_error(
            &turn,
            &provider,
            Some(&profile),
            error,
        );
    }

    /// Observe actual suffix mutations for diagnostics while the nonclone pass
    /// remains retained. This never creates another executable config owner.
    pub(in crate::runtime::agent) fn observe_retained_config_suffix(
        &mut self,
        turn: &str,
        execution: &mez_agent::AgentTurnExecution,
        observations: &super::super::super::outcome::RuntimeTerminalActionObservations,
    ) {
        if let Some(source) = self.agent.retained_config_continuations.get_mut(turn) {
            // Only the executing suffix calls this, with its actual mutable
            // source. These snapshots remain diagnostic, never config permits.
            source.response.execution = execution.clone();
            source
                .response
                .observations
                .observe_results(observations.results());
            source.response.observations.observe(execution);
        }
    }

    fn validate_config_phase_source(&self, source: &ConfigContinuation) -> Result<()> {
        let turn = &source.response.turn;
        if self.agent_turn_executions().get(&turn.turn_id) != Some(&source.response.execution) {
            return Err(MezError::invalid_state(
                "config phase differs from canonical execution",
            ));
        }
        self.ensure_completion_settlement_source_current(turn, &source.response.execution)
    }

    /// Completion groups stage their own canonical transition. The no-group
    /// case still needs the same guarded projection, never an overwrite of a
    /// divergent actor source or permission inferred from matching IDs.
    fn publish_config_phase_execution(
        &mut self,
        turn: &mez_agent::AgentTurnRecord,
        expected: &mez_agent::AgentTurnExecution,
        proposed: &mez_agent::AgentTurnExecution,
    ) -> Result<()> {
        if expected.request != proposed.request
            || expected.response.raw_text != proposed.response.raw_text
            || expected.response.action_batch != proposed.response.action_batch
            || expected.action_results.len() != proposed.action_results.len()
            || expected
                .action_results
                .iter()
                .zip(&proposed.action_results)
                .any(|(old, new)| {
                    old.action_id != new.action_id
                        || old.action_type != new.action_type
                        || new.turn_id != turn.turn_id
                        || new.agent_id != turn.agent_id
                })
        {
            return Err(MezError::invalid_state(
                "config transition differs from original source",
            ));
        }
        if self.agent_turn_executions().get(&turn.turn_id) != Some(expected)
            && self.agent_turn_executions().get(&turn.turn_id) != Some(proposed)
        {
            return Err(MezError::invalid_state(
                "config phase differs from canonical execution",
            ));
        }
        self.adopt_completion_canonical_transition(turn, expected, proposed)?;
        self.agent_turn_executions_mut()
            .insert(turn.turn_id.clone(), proposed.clone());
        Ok(())
    }
}
