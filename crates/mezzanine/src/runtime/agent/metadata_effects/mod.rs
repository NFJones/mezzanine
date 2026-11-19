//! One original metadata-family pass, separate from response ingestion and
//! canonical replay. A pass is nonclone, preserves entry eligibility across
//! ordinary Failed results, and retires its allocation after each attempted
//! effect. It cannot grant budget, install MCP tools or recreate a continuation.
//!
//! The explicit writer-claim port is staged. Legacy family drains remain at
//! their existing response positions until an actor-owned continuation carries
//! this pass through supervised observation; production assembly stays off.

use super::token_budget::activity::{RuntimeBudgetEffectClaim, RuntimeBudgetMetadataEffectPermit};
use super::{
    ActionStatus, AgentAction, AgentActionPayload, AgentTurnExecution, AgentTurnRecord,
    AgentTurnState, MezError, Result, RuntimeSessionService, runtime_agent_action_summary,
    runtime_agent_turn_state_from_action_results,
};
use std::sync::Arc;

/// Existing ordered families, not a merged batch or caller-selected tool name.
#[derive(Debug, Clone, Copy)]
pub(crate) enum RuntimeMetadataEffectFamily {
    McpDiscovery,
    AgentDiscovery,
}

impl RuntimeMetadataEffectFamily {
    /// Evidence presence only, not validity or dispatch permission. Inspect both
    /// sides so missing/mislabeled rows cannot bypass admission validation.
    pub(in crate::runtime::agent) fn has_evidence(self, execution: &AgentTurnExecution) -> bool {
        execution
            .action_results
            .iter()
            .any(|result| self.matches_type(result.action_type))
            || execution
                .response
                .action_batch
                .as_ref()
                .is_some_and(|batch| {
                    batch
                        .actions
                        .iter()
                        .any(|action| self.matches_action(action))
                })
    }

    fn matches_type(self, action_type: &str) -> bool {
        match self {
            Self::McpDiscovery => matches!(action_type, "mcp_server_search" | "mcp_server_get"),
            Self::AgentDiscovery => action_type == "list_agents",
        }
    }

    fn matches_action(self, action: &AgentAction) -> bool {
        match self {
            Self::McpDiscovery => matches!(
                action.payload,
                AgentActionPayload::McpServerSearch { .. }
                    | AgentActionPayload::McpServerGet { .. }
            ),
            Self::AgentDiscovery => matches!(action.payload, AgentActionPayload::ListAgents { .. }),
        }
    }
}

/// Exact original execution at one family position. Public access is immutable;
/// matching action/turn text cannot replace its live allocation or claim cell.
#[derive(Debug)]
pub(crate) struct RuntimeMetadataEffectExecution {
    pub(in crate::runtime::agent) turn: AgentTurnRecord,
    execution: AgentTurnExecution,
    family: RuntimeMetadataEffectFamily,
    eligible: bool,
    failure: Option<MezError>,
    publication_failure: Option<MezError>,
    #[cfg(test)]
    faults: (bool, bool),
    pub(in crate::runtime::agent) budget_offer: Arc<()>,
    pub(in crate::runtime::agent) budget_claim: RuntimeBudgetEffectClaim,
}

impl RuntimeMetadataEffectExecution {
    pub(crate) fn execution(&self) -> &AgentTurnExecution {
        &self.execution
    }

    pub(crate) fn into_execution(self) -> AgentTurnExecution {
        self.execution
    }

    /// First local cause and any separately failed publication stay with the
    /// actual mutated pass; neither error permits replay of an uncertain step.
    pub(crate) fn failures(&self) -> (Option<&MezError>, Option<&MezError>) {
        (self.failure.as_ref(), self.publication_failure.as_ref())
    }

    fn refuse(&mut self, error: MezError) -> MezError {
        self.eligible = false;
        self.failure.get_or_insert_with(|| error.clone());
        error
    }

    #[cfg(test)]
    pub(crate) fn fail_metadata_for_tests(&mut self, after_result: bool, publication: bool) {
        self.faults = (after_result, publication);
    }

    /// Validate the complete remaining family before selecting its first effect.
    /// A malformed later sibling must not permit an earlier one to run first.
    pub(in crate::runtime::agent) fn next_budget_effect(
        &self,
    ) -> Result<Option<(usize, AgentAction)>> {
        if !self.eligible {
            return Ok(None);
        }
        if self.execution.request.turn_id != self.turn.turn_id
            || self.execution.request.agent_id != self.turn.agent_id
        {
            return Err(MezError::invalid_state(
                "metadata request differs from original turn",
            ));
        }
        // Inspect the batch as well as Running results: a missing or relabeled
        // later result must not hide a family action behind an earlier effect.
        if let Some(batch) = &self.execution.response.action_batch {
            for action in batch
                .actions
                .iter()
                .filter(|action| self.family.matches_action(action))
            {
                let mut results = self
                    .execution
                    .action_results
                    .iter()
                    .filter(|result| result.action_id == action.id);
                let Some(result) = results.next() else {
                    return Err(MezError::invalid_state(
                        "metadata action has no original result",
                    ));
                };
                let expected_type = match action.payload {
                    AgentActionPayload::McpServerSearch { .. } => "mcp_server_search",
                    AgentActionPayload::McpServerGet { .. } => "mcp_server_get",
                    AgentActionPayload::ListAgents { .. } => "list_agents",
                    _ => unreachable!("family action was selected by its payload"),
                };
                if results.next().is_some()
                    || result.turn_id != self.turn.turn_id
                    || result.agent_id != self.turn.agent_id
                    || result.action_type != expected_type
                    || batch
                        .actions
                        .iter()
                        .filter(|other| other.id == action.id)
                        .count()
                        != 1
                {
                    return Err(MezError::invalid_state(
                        "metadata action has ambiguous original result",
                    ));
                }
            }
        }
        let mut next = None;
        for (index, result) in self.execution.action_results.iter().enumerate() {
            if !self.family.matches_type(result.action_type) {
                continue;
            }
            if result.turn_id != self.turn.turn_id
                || result.agent_id != self.turn.agent_id
                || self
                    .execution
                    .action_results
                    .iter()
                    .filter(|r| r.action_id == result.action_id)
                    .count()
                    != 1
            {
                return Err(MezError::invalid_state(
                    "metadata effect has ambiguous result ownership",
                ));
            }
            let batch = self
                .execution
                .response
                .action_batch
                .as_ref()
                .ok_or_else(|| MezError::invalid_state("metadata effect has no original batch"))?;
            let mut matching = batch
                .actions
                .iter()
                .filter(|action| action.id == result.action_id);
            let action = matching
                .next()
                .filter(|action| self.family.matches_action(action))
                .ok_or_else(|| MezError::invalid_state("metadata effect has no original action"))?;
            let exact_type = match action.payload {
                AgentActionPayload::McpServerSearch { .. } => "mcp_server_search",
                AgentActionPayload::McpServerGet { .. } => "mcp_server_get",
                AgentActionPayload::ListAgents { .. } => "list_agents",
                _ => {
                    return Err(MezError::invalid_state(
                        "metadata effect payload is not metadata",
                    ));
                }
            };
            if matching.next().is_some() || result.action_type != exact_type {
                return Err(MezError::invalid_state(
                    "metadata effect has ambiguous original action",
                ));
            }
            if result.status == ActionStatus::Running && next.is_none() {
                next = Some((index, action.clone()));
            }
        }
        Ok(next)
    }
}

impl RuntimeSessionService {
    pub(crate) fn begin_metadata_effect_execution(
        turn: AgentTurnRecord,
        execution: AgentTurnExecution,
        family: RuntimeMetadataEffectFamily,
    ) -> RuntimeMetadataEffectExecution {
        RuntimeMetadataEffectExecution {
            turn,
            eligible: execution.terminal_state == AgentTurnState::Running,
            execution,
            family,
            failure: None,
            publication_failure: None,
            #[cfg(test)]
            faults: (false, false),
            budget_offer: Arc::new(()),
            budget_claim: RuntimeBudgetEffectClaim::new(),
        }
    }

    /// Disabled-assembly service port. Missing admission does not consume the
    /// pass or rewrite its Running results into a synthetic failure.
    pub(crate) fn execute_next_metadata_effect(
        &mut self,
        source: &mut RuntimeMetadataEffectExecution,
    ) -> Result<usize> {
        let next = match source.next_budget_effect() {
            Ok(next) => next,
            Err(error) => return Err(source.refuse(error)),
        };
        let Some((index, action)) = next else {
            return Ok(0);
        };
        if self.runtime_budget_assembly_enabled() {
            return Err(MezError::invalid_state(
                "metadata effect requires its original writer permit",
            ));
        }
        self.execute_metadata_effect_step(source, index, &action)
    }

    /// A sealed one-use permit covers only this exact action and allocation.
    pub(in crate::runtime::agent) fn execute_admitted_metadata_effect(
        &mut self,
        source: &mut RuntimeMetadataEffectExecution,
        permit: RuntimeBudgetMetadataEffectPermit,
    ) -> Result<usize> {
        let Some((index, action)) = source.next_budget_effect()? else {
            return Ok(0);
        };
        if !permit.allows(source, &action) {
            return Err(MezError::invalid_state(
                "metadata permit differs from original source",
            ));
        }
        self.execute_metadata_effect_step(source, index, &action)
    }

    fn execute_metadata_effect_step(
        &mut self,
        source: &mut RuntimeMetadataEffectExecution,
        index: usize,
        action: &AgentAction,
    ) -> Result<usize> {
        let expected = source.execution.clone();
        if self
            .agent_turn_executions()
            .get(&source.turn.turn_id)
            .is_some_and(|current| current != &expected)
        {
            return Err(source.refuse(MezError::invalid_state(
                "metadata pass differs from canonical execution",
            )));
        }
        if let Err(error) =
            self.ensure_completion_settlement_source_current(&source.turn, &expected)
        {
            return Err(source.refuse(error));
        }
        let result: Result<usize> = (|| {
            if !self.queue_ordered_provider_header(
                &source.turn.pane_id,
                &source.execution,
                action,
            )? {
                self.append_agent_status_text_to_terminal_buffer(
                    &source.turn.pane_id,
                    &format!(
                        "agent: {}",
                        runtime_agent_action_summary(action)
                            .unwrap_or_else(|| "metadata discovery".into())
                    ),
                )?;
            }
            source.execution.action_results[index] = match source.family {
                RuntimeMetadataEffectFamily::McpDiscovery => {
                    self.execute_mcp_discovery_action(&source.turn, action)?
                }
                RuntimeMetadataEffectFamily::AgentDiscovery => {
                    self.execute_list_agents_action(&source.turn, action)?
                }
            };
            source.execution.terminal_state = runtime_agent_turn_state_from_action_results(
                &source.execution.action_results,
                source.execution.final_turn,
            );
            #[cfg(test)]
            if source.faults.0 {
                return Err(MezError::invalid_state(
                    "injected metadata post-result failure",
                ));
            }
            self.flush_ordered_provider_headers(&source.turn.pane_id, &source.execution)?;
            Ok(1)
        })();
        // Even an error can follow result assignment. Retire this allocation
        // before publication, preserving actual source/evidence with the caller.
        source.budget_offer = Arc::new(());
        source.budget_claim = RuntimeBudgetEffectClaim::new();
        let publication: Result<()> = (|| {
            #[cfg(test)]
            if source.faults.1 {
                return Err(MezError::invalid_state(
                    "injected metadata publication failure",
                ));
            }
            let mut permitted = expected.clone();
            permitted.action_results[index] = source.execution.action_results[index].clone();
            permitted.terminal_state = source.execution.terminal_state;
            if permitted != source.execution {
                return Err(MezError::invalid_state(
                    "metadata transition changed original source",
                ));
            }
            if let Some(current) = self.agent_turn_executions().get(&source.turn.turn_id) {
                if current != &expected && current != &source.execution {
                    return Err(MezError::invalid_state(
                        "metadata publication differs from canonical execution",
                    ));
                }
                self.adopt_completion_canonical_transition(
                    &source.turn,
                    &expected,
                    &source.execution,
                )?;
                self.agent_turn_executions_mut()
                    .insert(source.turn.turn_id.clone(), source.execution.clone());
            }
            Ok(())
        })();
        if let Err(error) = &result {
            source.refuse(error.clone());
        }
        if let Err(error) = &publication {
            source.publication_failure = Some(error.clone());
            source.refuse(error.clone());
        }
        result.and_then(|count| publication.map(|()| count))
    }
}
