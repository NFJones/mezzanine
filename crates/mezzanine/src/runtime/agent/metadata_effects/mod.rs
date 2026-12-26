//! One original metadata-family pass, separate from response ingestion and
//! canonical replay. A pass is nonclone, preserves entry eligibility across
//! ordinary Failed results, and retires its allocation after each attempted
//! effect. It cannot grant budget, install MCP tools or recreate a continuation.
//!
//! The staged actor transports this pass through supervised observation at the
//! original response positions; disabled assembly uses legacy family drains.

use super::token_budget::activity::{RuntimeBudgetEffectClaim, RuntimeBudgetMetadataEffectPermit};
use super::{
    ActionStatus, AgentAction, AgentTurnExecution, AgentTurnRecord, AgentTurnState, MezError,
    Result, RuntimeSessionService, runtime_agent_action_summary,
    runtime_agent_turn_state_from_action_results,
};
use std::sync::Arc;

pub(in crate::runtime::agent) type PreparedSpawnFork = (
    crate::runtime::control::RuntimeSubagentForkReadWork,
    Result<crate::runtime::control::RuntimeSubagentForkSnapshot>,
);

/// Existing ordered families, not a merged batch or caller-selected tool name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RuntimeMetadataEffectFamily {
    Skills,
    InlineMessages,
    McpDiscovery,
    AgentDiscovery,
    SpawnAgents,
    CloseAgents,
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
            Self::Skills => matches!(action_type, "request_skills" | "call_skill"),
            Self::InlineMessages => action_type == "send_message",
            Self::McpDiscovery => matches!(action_type, "mcp_server_search" | "mcp_server_get"),
            Self::AgentDiscovery => action_type == "list_agents",
            Self::SpawnAgents => action_type == "spawn_agent",
            Self::CloseAgents => action_type == "close_agent",
        }
    }

    fn matches_action(self, action: &AgentAction) -> bool {
        self.matches_type(action.action_type())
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
    // A macro dispatch or joined spawn can leave its result Running while the
    // child owns its actual result. This pass never dispatches that slot again.
    dispatch_cursor: usize,
    pub(in crate::runtime::agent) prepared_spawn_fork: Option<Box<PreparedSpawnFork>>,
    pub(in crate::runtime::agent) ordered_fork_work:
        Option<Box<crate::runtime::control::RuntimeOrderedForkWork>>,
    pub(in crate::runtime::agent) approved_message: Option<Box<ApprovedInlineMessage>>,
    pub(in crate::runtime::agent) macro_judge: Option<Box<RetainedMacroJudge>>,
    failure: Option<MezError>,
    publication_failure: Option<MezError>,
    #[cfg(test)]
    faults: (bool, bool),
    pub(in crate::runtime::agent) budget_offer: Arc<()>,
    pub(in crate::runtime::agent) budget_claim: RuntimeBudgetEffectClaim,
}

/// One original approved slot, not eligibility to run the message family.
#[derive(Debug)]
pub(in crate::runtime::agent) struct ApprovedInlineMessage {
    pub request: super::BlockedApprovalRequest,
    pub occurrence: Arc<()>,
    pub controller: mez_core::ids::ClientId,
    pub action: AgentAction,
    pub index: usize,
    pub policy: super::PermissionPolicy,
    pub macro_target: Option<String>,
}

/// Original judge output and the exact run on which it was based. Neither the
/// receipt nor the previous step's canonical result grants the next effect.
#[derive(Debug)]
pub(in crate::runtime::agent) struct RetainedMacroJudge {
    pub run: mez_agent::MacroRunState,
    pub child_binding: super::cleanup_ownership::CleanupBinding,
    pub step_index: usize,
    pub decision: mez_agent::MacroJudgeDecision,
    pub execution: AgentTurnExecution,
}

/// Exact target of one metadata writer reservation; a judge decision is a
/// runtime continuation, not a provider-authored tool call.
#[derive(Debug, PartialEq, Eq)]
pub(in crate::runtime::agent) enum MetadataClaimTarget {
    Action(Box<AgentAction>),
    MacroJudge { step_index: usize },
}

impl RuntimeMetadataEffectExecution {
    pub(crate) fn execution(&self) -> &AgentTurnExecution {
        &self.execution
    }

    /// Mirror only a validated joined-result slot from the current canonical
    /// predecessor. The pending occurrence and its writer reservation do not
    /// change, even if its descriptor was captured before the child finished.
    pub(super) fn observe_joined_result(
        &mut self,
        expected: &AgentTurnExecution,
        index: usize,
        result: &mez_agent::ActionResult,
    ) -> bool {
        if !matches!(
            self.family,
            RuntimeMetadataEffectFamily::InlineMessages
                | RuntimeMetadataEffectFamily::SpawnAgents
                | RuntimeMetadataEffectFamily::CloseAgents
        ) || (self.family.matches_type(result.action_type) && index >= self.dispatch_cursor)
            || self.failure.is_some()
            || &self.execution != expected
            || !self
                .execution
                .action_results
                .get(index)
                .is_some_and(|slot| {
                    matches!(slot.action_type, "spawn_agent" | "send_message")
                        && slot.action_type == result.action_type
                        && slot.turn_id == result.turn_id
                        && slot.agent_id == result.agent_id
                        && slot.action_id == result.action_id
                        && slot.status == ActionStatus::Running
                })
        {
            return false;
        }
        self.execution.action_results[index] = result.clone();
        self.execution.final_turn = false;
        self.execution.terminal_state =
            runtime_agent_turn_state_from_action_results(&self.execution.action_results, false);
        true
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

    pub(in crate::runtime::agent) fn next_claim_target(
        &self,
    ) -> Result<Option<MetadataClaimTarget>> {
        if let Some(judge) = &self.macro_judge {
            return Ok((self.eligible && self.dispatch_cursor == 0).then_some(
                MetadataClaimTarget::MacroJudge {
                    step_index: judge.step_index,
                },
            ));
        }
        self.next_budget_effect()
            .map(|next| next.map(|(_, action)| MetadataClaimTarget::Action(Box::new(action))))
    }

    /// For routing only, describes the durable parent and fresh child of the
    /// next exact fork. The checked snapshot remains on this nonclone pass.
    pub(in crate::runtime::agent) fn next_fork_spawn_route(
        &self,
    ) -> Result<Option<crate::runtime::agent_state::RuntimeForkSpawnRoute>> {
        if self.family != RuntimeMetadataEffectFamily::SpawnAgents {
            return Ok(None);
        }
        let Some((read, Ok(_))) = self.prepared_spawn_fork.as_deref() else {
            return Ok(None);
        };
        let Some((_, action)) = self.next_budget_effect()? else {
            return Ok(None);
        };
        if !matches!(
            action.payload,
            mez_agent::AgentActionPayload::SpawnAgent {
                session_mode: Some(mez_agent::SubagentSessionMode::Fork),
                ..
            }
        ) {
            return Ok(None);
        }
        Ok(Some(crate::runtime::agent_state::RuntimeForkSpawnRoute {
            store: read.destination_store().clone(),
            source: read.storage_source().map(|(_, source)| source.to_owned()),
            child: String::from(mez_agent::ContextBlockOccurrenceId::allocate()),
            action_id: action.id,
        }))
    }

    /// Qualifies only the next lookup or an already checked fork-read failure.
    pub(in crate::runtime::agent) fn next_local_metadata_route(
        &self,
    ) -> Result<Option<crate::runtime::agent_state::RuntimeLocalMetadataRoute>> {
        use crate::runtime::agent_state::RuntimeLocalMetadataRoute as Route;
        let Some((_, action)) = self.next_budget_effect()? else {
            return Ok(None);
        };
        let route = match self.family {
            RuntimeMetadataEffectFamily::Skills
            | RuntimeMetadataEffectFamily::McpDiscovery
            | RuntimeMetadataEffectFamily::AgentDiscovery => Route::Lookup(action.id.clone()),
            RuntimeMetadataEffectFamily::SpawnAgents
                if matches!(self.prepared_spawn_fork.as_deref(), Some((_, Err(_)))) =>
            {
                Route::ForkReadRefused(action.id.clone())
            }
            _ => return Ok(None),
        };
        Ok(route.matches(&action).then_some(route))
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
        if let Some(approved) = &self.approved_message {
            if self.dispatch_cursor != 0 {
                return Ok(None);
            }
            let id = &approved.action.id;
            let unique_action =
                self.execution
                    .response
                    .action_batch
                    .as_ref()
                    .is_some_and(|batch| {
                        let mut matching = batch.actions.iter().filter(|action| &action.id == id);
                        matching.next() == Some(&approved.action) && matching.next().is_none()
                    });
            let exact_result = self
                .execution
                .action_results
                .get(approved.index)
                .is_some_and(|result| {
                    &result.action_id == id
                        && result.action_type == "send_message"
                        && result.status == ActionStatus::Blocked
                        && result.turn_id == self.turn.turn_id
                        && result.agent_id == self.turn.agent_id
                });
            if !unique_action
                || !exact_result
                || self
                    .execution
                    .action_results
                    .iter()
                    .filter(|result| &result.action_id == id)
                    .count()
                    != 1
            {
                return Err(MezError::conflict(
                    "approved inline send differs from its original slot",
                ));
            }
            return Ok(Some((approved.index, approved.action.clone())));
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
                let expected_type = action.action_type();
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
            let exact_type = action.action_type();
            if matching.next().is_some() || result.action_type != exact_type {
                return Err(MezError::invalid_state(
                    "metadata effect has ambiguous original action",
                ));
            }
            if result.status == ActionStatus::Running
                && index >= self.dispatch_cursor
                && next.is_none()
            {
                next = Some((index, action.clone()));
            }
        }
        Ok(next)
    }
}

impl RuntimeSessionService {
    /// Only local read-only discovery may finish in the original metadata
    /// phase while a search batch awaits approval. Other families retain
    /// their normal admission requirements.
    pub(super) fn local_discovery_phase_is_eligible(execution: &AgentTurnExecution) -> bool {
        execution.terminal_state == AgentTurnState::Running
            || (execution.terminal_state == AgentTurnState::Blocked
                && Self::network_batch_has_search(execution))
    }

    pub(crate) fn begin_metadata_effect_execution(
        turn: AgentTurnRecord,
        execution: AgentTurnExecution,
        family: RuntimeMetadataEffectFamily,
    ) -> RuntimeMetadataEffectExecution {
        RuntimeMetadataEffectExecution {
            turn,
            eligible: if matches!(
                family,
                RuntimeMetadataEffectFamily::McpDiscovery
                    | RuntimeMetadataEffectFamily::AgentDiscovery
            ) {
                Self::local_discovery_phase_is_eligible(&execution)
            } else {
                execution.terminal_state == AgentTurnState::Running
                    || (family == RuntimeMetadataEffectFamily::CloseAgents
                        && Self::search_local_suffix_eligible(&execution))
            },
            execution,
            family,
            dispatch_cursor: 0,
            prepared_spawn_fork: None,
            ordered_fork_work: None,
            approved_message: None,
            macro_judge: None,
            failure: None,
            publication_failure: None,
            #[cfg(test)]
            faults: (false, false),
            budget_offer: Arc::new(()),
            budget_claim: RuntimeBudgetEffectClaim::new(),
        }
    }

    pub(in crate::runtime::agent) fn begin_approved_inline_message(
        turn: AgentTurnRecord,
        execution: AgentTurnExecution,
        approval: ApprovedInlineMessage,
    ) -> RuntimeMetadataEffectExecution {
        let mut source = Self::begin_metadata_effect_execution(
            turn,
            execution,
            RuntimeMetadataEffectFamily::InlineMessages,
        );
        source.eligible = true;
        source.approved_message = Some(Box::new(approval));
        source
    }

    pub(in crate::runtime::agent) fn begin_macro_judge_effect(
        turn: AgentTurnRecord,
        execution: AgentTurnExecution,
        judge: RetainedMacroJudge,
    ) -> RuntimeMetadataEffectExecution {
        let mut source = Self::begin_metadata_effect_execution(
            turn,
            execution,
            RuntimeMetadataEffectFamily::InlineMessages,
        );
        source.eligible = true;
        source.macro_judge = Some(Box::new(judge));
        source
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
        self.execute_metadata_effect_step(source, index, &action, false, None)
    }

    /// A sealed one-use permit covers only this exact action and allocation.
    pub(in crate::runtime::agent) fn execute_admitted_metadata_effect(
        &mut self,
        source: &mut RuntimeMetadataEffectExecution,
        permit: RuntimeBudgetMetadataEffectPermit,
    ) -> Result<usize> {
        if let Some(judge) = &source.macro_judge {
            let target = MetadataClaimTarget::MacroJudge {
                step_index: judge.step_index,
            };
            if source.dispatch_cursor != 0 || !permit.allows(source, &target) {
                return Err(MezError::conflict(
                    "macro judge permit differs from original decision",
                ));
            }
            self.validate_retained_macro_judge(&source.turn, judge)?;
            // Spend before entering the reducer: an error may follow child
            // admission or cleanup, and must never re-arm the decision.
            source.dispatch_cursor = 1;
            let result = self.apply_macro_judge_decision(
                &source.turn,
                judge.step_index,
                judge.decision.clone(),
            );
            if let Err(error) = &result {
                source.refuse(error.clone());
            }
            return result.map(|()| 1);
        }
        let Some((index, action)) = source.next_budget_effect()? else {
            return Ok(0);
        };
        if !permit.allows(
            source,
            &MetadataClaimTarget::Action(Box::new(action.clone())),
        ) {
            return Err(MezError::invalid_state(
                "metadata permit differs from original source",
            ));
        }
        self.execute_metadata_effect_step(source, index, &action, true, permit.into_fork_target())
    }

    fn execute_metadata_effect_step(
        &mut self,
        source: &mut RuntimeMetadataEffectExecution,
        index: usize,
        action: &AgentAction,
        budget_claimed: bool,
        fork_target: Option<mez_transcript_store::SubagentForkTargetLease>,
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
            if source.family == RuntimeMetadataEffectFamily::InlineMessages {
                if let Some(approval) = &source.approved_message {
                    self.validate_approved_inline_message(source)?;
                    let group =
                        super::provider_execution::provider_log_execution_group_id(&expected)?;
                    self.reserve_completion_group(&source.turn.turn_id, &group)?;
                    self.queue_ordered_provider_header(&source.turn.pane_id, &expected, action)?;
                    // This exact permit is consumed even on a possibly applied error.
                    source.dispatch_cursor = index + 1;
                    let previous = std::mem::replace(
                        &mut self.agent.approved_macro_start_deferred_pane,
                        approval
                            .macro_target
                            .as_deref()
                            .and_then(|id| id.strip_prefix("agent-"))
                            .map(str::to_owned),
                    );
                    let outcome = self.execute_approved_message_action_for_turn(
                        &source.turn,
                        index,
                        action,
                        &approval.request.id,
                    );
                    self.agent.approved_macro_start_deferred_pane = previous;
                    self.agent
                        .blocked_agent_approval_refs
                        .remove(&approval.request.id);
                    let outcome = outcome?;
                    source.execution.action_results[index] = outcome.result;
                    source.execution.terminal_state = runtime_agent_turn_state_from_action_results(
                        &source.execution.action_results,
                        source.execution.final_turn,
                    );
                    return outcome.post_accept_error.map_or(Ok(1), Err);
                }
                // Stored messages issue on a different owner, after an
                // asynchronous prepare/start boundary. Never spend this permit
                // on a mere reservation for that path.
                if self.stored_message_actions_enabled() {
                    return Err(MezError::invalid_state("inline message transport changed"));
                }
                let outcome = self.execute_message_action_for_turn(&source.turn, index, action)?;
                source.dispatch_cursor = index + 1;
                source.execution.action_results[index] = outcome.result;
                source.execution.terminal_state = runtime_agent_turn_state_from_action_results(
                    &source.execution.action_results,
                    source.execution.final_turn,
                );
                return outcome.post_accept_error.map_or(Ok(1), Err);
            }
            if source.family == RuntimeMetadataEffectFamily::SpawnAgents {
                let issuance = self
                    .agent
                    .agent_provider_persistence_generations
                    .get(&source.turn.turn_id)
                    .filter(|owner| owner.issuance.fork_spawn_route().is_some())
                    .map(|owner| owner.issuance.clone());
                let step = self.execute_spawn_action_step(
                    &source.turn,
                    &mut source.execution,
                    index,
                    action,
                    budget_claimed,
                    source
                        .prepared_spawn_fork
                        .as_deref()
                        .map(|(read, snapshot)| (read, snapshot)),
                    issuance.as_ref().map(|issuance| (issuance, fork_target)),
                );
                let step = match step {
                    Ok(Some(work)) => {
                        source.ordered_fork_work = Some(work);
                        return Ok(0);
                    }
                    Ok(None) => Ok(()),
                    Err(error) => Err(error),
                };
                source.dispatch_cursor = index + 1;
                source.execution.terminal_state = runtime_agent_turn_state_from_action_results(
                    &source.execution.action_results,
                    source.execution.final_turn,
                );
                // A real child can finish as soon as the actor yields, even
                // if this step's presentation failed after allocating it.
                let joined = self.retain_joined_parent_execution(&source.turn, &source.execution);
                return step.and(joined).map(|()| 1);
            }
            if source.family == RuntimeMetadataEffectFamily::CloseAgents {
                source.execution.action_results[index] =
                    self.execute_close_agent_action_for_turn(&source.turn, action, budget_claimed)?;
                source.execution.terminal_state = runtime_agent_turn_state_from_action_results(
                    &source.execution.action_results,
                    source.execution.final_turn,
                );
                return Ok(1);
            }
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
                RuntimeMetadataEffectFamily::Skills => {
                    self.execute_budgeted_skill_step(&source.turn, action)?
                }
                RuntimeMetadataEffectFamily::McpDiscovery => {
                    self.execute_mcp_discovery_action(&source.turn, action)?
                }
                RuntimeMetadataEffectFamily::AgentDiscovery => {
                    self.execute_list_agents_action(&source.turn, action)?
                }
                RuntimeMetadataEffectFamily::InlineMessages
                | RuntimeMetadataEffectFamily::SpawnAgents
                | RuntimeMetadataEffectFamily::CloseAgents => unreachable!(),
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
        if source.ordered_fork_work.is_some() {
            return result;
        }
        self.finish_metadata_effect_step(source, expected, index, result)
    }

    /// Adopts one checked spawn result, not another dispatch of the action.
    pub(in crate::runtime::agent) fn finish_ordered_fork_metadata_step(
        &mut self,
        source: &mut RuntimeMetadataEffectExecution,
        index: usize,
        action: &AgentAction,
        spawn: Result<String>,
    ) -> Result<usize> {
        let expected = source.execution.clone();
        let outcome = spawn
            .map_err(Into::into)
            .and_then(|json| self.finish_spawn_action_for_turn(&source.turn, action, json));
        let step = self.publish_spawn_action_result(
            &source.turn,
            &mut source.execution,
            index,
            action,
            outcome,
        );
        source.dispatch_cursor = index + 1;
        source.execution.terminal_state = runtime_agent_turn_state_from_action_results(
            &source.execution.action_results,
            source.execution.final_turn,
        );
        let joined = self.retain_joined_parent_execution(&source.turn, &source.execution);
        self.finish_metadata_effect_step(source, expected, index, step.and(joined).map(|()| 1))
    }

    /// Publishes only the original metadata occurrence's state transition.
    fn finish_metadata_effect_step(
        &mut self,
        source: &mut RuntimeMetadataEffectExecution,
        expected: AgentTurnExecution,
        index: usize,
        result: Result<usize>,
    ) -> Result<usize> {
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
