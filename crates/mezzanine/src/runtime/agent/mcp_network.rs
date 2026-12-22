//! Runtime agent MCP and network action execution helpers.
//!
//! This module owns runtime-executed external integration actions. Keeping MCP
//! and network execution together isolates approval, loop-guard, hook, audit,
//! and provider-continuation context handling from the main runtime agent
//! facade.

use super::completion::{CompletionScope, ExternalCompletionKey, ExternalCompletionPhase};
#[cfg(test)]
use super::execute_mcp_action_through_runtime;
use super::token_budget::activity::RootKey;
use super::{
    ActionResult, ActionStatus, AgentAction, AgentActionPayload, AgentTurnExecution,
    AgentTurnRecord, AgentTurnState, AuditActor, AuditRecord, BTreeMap, HookEvent,
    McpToolCallRequest, MezError, ReqwestProviderHttpTransport, Result,
    RuntimeApprovedExternalActionDispatch, RuntimeApprovedExternalActionOutcome,
    RuntimeApprovedMcpActionDispatch, RuntimeMcpActionExecutor, RuntimeSessionService,
    execute_mcp_action_through_runtime_async, execute_network_action_with_transport_async,
    json_escape, network_action_plan, runtime_action_status_name, runtime_agent_action_summary,
    runtime_agent_turn_state_from_action_results,
    runtime_execution_ready_for_provider_continuation, runtime_mcp_error_code,
    runtime_mezzanine_error_code, runtime_post_mcp_hook_payload, runtime_pre_mcp_hook_payload,
};
use mez_agent::{McpExecutionRequest, validate_mcp_execution_schema_generation};

/// Stable failure code reported when live MCP metadata no longer matches an approval.
const RUNTIME_MCP_SCHEMA_CHANGED_CODE: &str = "mcp_schema_changed";

/// Stable failure code reported when an approved MCP call bound no schema generation.
const RUNTIME_MCP_SCHEMA_UNBOUND_CODE: &str = "mcp_schema_unbound";

/// Returns the bounded failure for one MCP call whose approval bound no generation.
///
/// The reason text comes from the shared lower-crate validator so the unbound and
/// drifted reasons cannot drift apart.
fn unbound_schema_binding_failure(
    execution_request: &McpExecutionRequest,
) -> (&'static str, String) {
    let error = validate_mcp_execution_schema_generation(execution_request, None)
        .expect_err("an unbound approval never verifies");
    (RUNTIME_MCP_SCHEMA_UNBOUND_CODE, error.message().to_string())
}

/// Returns whether one settled external action result must be committed to
/// model-visible context by its deferred settlement lane.
///
/// The provider tool-result projection requires an `ActionResult` block for
/// every action in the execution group, so a deferred lane that skips this
/// commit suppresses the whole group and makes the model repeat a call it never
/// saw answered. MCP calls and both network families commit here; a future
/// deferred family must extend this predicate rather than hand-roll its own
/// commit.
fn runtime_external_action_commits_model_context(result: &ActionResult) -> bool {
    matches!(result.action_type, "mcp_call" | "web_search" | "fetch_url")
}

impl RuntimeSessionService {
    /// Retires cancelled MCP leases before their attempt ownership is cleared.
    /// A dropped connection is not Ready: rediscovery may connect explicitly new
    /// work, never replay the interrupted call. Config replacement or an already
    /// restored transport prevents an old lease from resetting the new server.
    pub(crate) fn retire_cancelled_mcp_leases_for_turn(&mut self, turn_id: &str) {
        let identities = self
            .agent
            .approved_mcp_transport_leases
            .keys()
            .filter(|(owner, _)| owner == turn_id)
            .cloned()
            .collect::<Vec<_>>();
        for identity in identities {
            let Some(configured) = self.agent.approved_mcp_transport_leases.remove(&identity)
            else {
                continue;
            };
            let still_owned = self
                .mcp_registry()
                .list_servers()
                .into_iter()
                .any(|server| {
                    server.configured == configured
                        && server.configured.enabled
                        && server.status == mez_agent::mcp::McpServerStatus::Available
                })
                && !self
                    .integration
                    .mcp_transports_mut()
                    .transports
                    .contains_key(&configured.id);
            if still_owned {
                // Enabled and registered were checked above in this actor turn.
                // If registry admission nevertheless fails, leave it fail-closed.
                let _ = self.mcp_registry_mut().retry_server(&configured.id);
            }
        }
    }

    /// Retains interruption evidence for issued effects without claiming rollback.
    /// Confirmed siblings remain intact; only currently owned running attempts
    /// become interrupted/unknown, and they must never be replayed automatically.
    pub(crate) fn retain_interrupted_worker_effects(
        &mut self,
        turn: &AgentTurnRecord,
    ) -> Result<()> {
        let Some(mut execution) = self.agent_turn_executions().get(&turn.turn_id).cloned() else {
            return Ok(());
        };
        let mut observations = Vec::new();
        for result in &mut execution.action_results {
            let identity = (turn.turn_id.clone(), result.action_id.clone());
            if result.status != ActionStatus::Running
                || self
                    .completion_current_claim_has_retained_outcome(&turn.turn_id, &result.action_id)
                || !(self
                    .agent
                    .claimed_approved_external_actions
                    .contains_key(&identity)
                    || self
                        .agent
                        .claimed_native_shell_dispatches
                        .contains_key(&identity))
            {
                continue;
            }
            let Some(action) = execution.response.action_batch.as_ref().and_then(|batch| {
                batch
                    .actions
                    .iter()
                    .find(|action| action.id == result.action_id)
            }) else {
                continue;
            };
            let mut interrupted = ActionResult::failed(
                turn,
                action,
                ActionStatus::Interrupted,
                "action_interrupted_unknown_effects",
                "Interruption requested; this issued attempt may already have performed effects. Cancellation is not rollback or proof of settlement. Do not automatically retry or replay it; inspect current state before any new mutation.",
            )?;
            interrupted.structured_content_json = Some(
                serde_json::json!({
                    "effect_certainty": "unknown", "cancellation_requested": true,
                    "settlement_confirmed": false, "automatic_replay_allowed": false,
                })
                .to_string(),
            );
            *result = interrupted.clone();
            observations.push(interrupted);
        }
        if !observations.is_empty() {
            self.agent_turn_executions_mut()
                .insert(turn.turn_id.clone(), execution);
            self.commit_settled_action_results_context(&turn.turn_id, &observations)?;
        }
        Ok(())
    }

    /// Queues immediately runnable MCP calls for worker execution.
    ///
    /// Registry lookup and approval classification remain actor-owned. The
    /// live transport is leased only when the side-effect worker claims the
    /// queued action, so provider completion never awaits a tool call.
    pub(super) fn queue_running_mcp_actions_for_turn(
        &mut self,
        turn: &AgentTurnRecord,
        execution: &mut AgentTurnExecution,
    ) -> Result<usize> {
        if execution.terminal_state != AgentTurnState::Running {
            return Ok(0);
        }
        let Some(batch) = execution.response.action_batch.clone() else {
            return Ok(0);
        };
        let permission_policy = self.permission_policy_for_turn(turn);
        let mut queued = 0usize;
        for index in 0..execution.action_results.len() {
            if execution.action_results[index].status != ActionStatus::Running
                || execution.action_results[index].action_type != "mcp_call"
            {
                continue;
            }
            let action = batch
                .actions
                .iter()
                .find(|action| action.id == execution.action_results[index].action_id)
                .cloned()
                .ok_or_else(|| {
                    MezError::invalid_state("running MCP result does not match an action")
                })?;
            let AgentActionPayload::McpCall {
                server,
                tool,
                arguments_json: _,
            } = &action.payload
            else {
                return Err(MezError::invalid_state(
                    "running MCP result has a non-MCP action payload",
                ));
            };
            let auto_allowed = permission_policy.approval_policy
                == mez_agent::ApprovalPolicy::AutoAllow
                && mez_agent::action_supports_auto_allow(
                    &action,
                    mez_agent::ActionPlanningInput::default(),
                );
            let policy_allowed = permission_policy.approval_policy.bypasses_prompts();
            let request = McpToolCallRequest {
                server_id: server.clone(),
                tool_name: tool.clone(),
                arguments_json: match &action.payload {
                    AgentActionPayload::McpCall { arguments_json, .. } => arguments_json.clone(),
                    _ => unreachable!("MCP payload was matched above"),
                },
                timeout_ms: None,
                approval_bypass: permission_policy.approval_bypass(),
            };
            let plan = match self.mcp_registry_mut().plan_tool_call(&request) {
                Ok(plan) => plan,
                Err(error) => {
                    let error = MezError::from(error);
                    execution.action_results[index] = ActionResult::failed(
                        turn,
                        &action,
                        ActionStatus::Failed,
                        runtime_mcp_error_code(&error),
                        error.message().to_string(),
                    )?;
                    continue;
                }
            };
            if plan.approval_required
                && !auto_allowed
                && !policy_allowed
                && !permission_policy.approval_bypass()
            {
                execution.action_results[index] = ActionResult::blocked(
                    turn,
                    &action,
                    vec!["approval required before executing MCP tool call".to_string()],
                    format!(
                        r#"{{"approval":{{"state":"pending","kind":"mcp_call","action_id":"{}","server":"{}","tool":"{}"}}}}"#,
                        json_escape(&action.id),
                        json_escape(server),
                        json_escape(tool)
                    ),
                );
                continue;
            }
            self.agent.pending_approved_external_actions.insert(
                (turn.turn_id.clone(), action.id.clone()),
                crate::runtime::agent_state::RuntimeApprovedExternalOffer::new(Some(
                    plan.schema_generation.clone(),
                )),
            );
            queued = queued.saturating_add(1);
        }
        execution.terminal_state = runtime_agent_turn_state_from_action_results(
            &execution.action_results,
            execution.final_turn,
        );
        Ok(queued)
    }

    /// Queues immediately runnable web actions for worker execution.
    ///
    /// Already-settled provider-worker results are still recorded in actor
    /// state, while unresolved requests are claimed by the external-action
    /// worker after this completion transition returns.
    pub(super) fn queue_running_network_actions_for_turn(
        &mut self,
        turn: &AgentTurnRecord,
        execution: &mut AgentTurnExecution,
    ) -> Result<usize> {
        let Some(batch) = execution.response.action_batch.clone() else {
            return Ok(0);
        };
        let can_queue_running_actions = execution.terminal_state == AgentTurnState::Running;
        let mut queued = 0usize;
        let mut preexecuted = 0usize;
        for result in &execution.action_results {
            if !matches!(result.action_type, "web_search" | "fetch_url") {
                continue;
            }
            let action = batch
                .actions
                .iter()
                .find(|action| action.id == result.action_id)
                .cloned()
                .ok_or_else(|| {
                    MezError::invalid_state("network result does not match an action")
                })?;
            match result.status {
                ActionStatus::Running if can_queue_running_actions => {
                    self.agent.pending_approved_external_actions.insert(
                        (turn.turn_id.clone(), action.id.clone()),
                        crate::runtime::agent_state::RuntimeApprovedExternalOffer::new(None),
                    );
                    queued = queued.saturating_add(1);
                }
                ActionStatus::Succeeded | ActionStatus::Failed => {
                    self.record_preexecuted_network_action_result(
                        turn, execution, &action, result,
                    )?;
                    self.flush_ordered_provider_headers(&turn.pane_id, execution)?;
                    preexecuted = preexecuted.saturating_add(1);
                }
                _ => {}
            }
        }
        Ok(queued.saturating_add(preexecuted))
    }

    /// Returns approved external actions that are ready for worker dispatch.
    pub(crate) fn pending_approved_external_actions(&self) -> Vec<(String, String)> {
        self.agent
            .pending_approved_external_actions
            .keys()
            .filter(|identity| {
                self.ensure_completion_required_gates_ready(&identity.0)
                    .is_ok()
                    && !self
                        .agent
                        .pending_agent_provider_persistence
                        .contains(&identity.0)
                    && !self
                        .agent
                        .claimed_approved_external_actions
                        .contains_key(*identity)
            })
            .cloned()
            .collect()
    }

    /// Reports unclaimed source custody independently of temporary readiness.
    /// Persistence barriers and another running action can temporarily block a
    /// still-owned source; cancellation/removal retires it instead.
    pub(crate) fn approved_external_action_is_unclaimed(
        &self,
        turn_id: &str,
        action_id: &str,
    ) -> bool {
        let identity = (turn_id.to_string(), action_id.to_string());
        self.agent
            .pending_approved_external_actions
            .contains_key(&identity)
            && !self
                .agent
                .claimed_approved_external_actions
                .contains_key(&identity)
    }

    /// Returns turns whose approved external work has a queued or active owner.
    pub(crate) fn approved_external_action_progress_turn_ids(&self) -> Vec<String> {
        self.agent
            .pending_approved_external_actions
            .keys()
            .chain(self.agent.claimed_approved_external_actions.keys())
            .map(|(turn_id, _)| turn_id.clone())
            .collect()
    }

    /// Reports whether a running result still has an approved external owner.
    /// Inactive sequential shell siblings are not external work and must remain
    /// eligible for the normal bounded failure-feedback path.
    pub(crate) fn execution_has_running_external_sibling(
        &self,
        turn_id: &str,
        execution: &AgentTurnExecution,
    ) -> bool {
        execution.action_results.iter().any(|result| {
            result.status == ActionStatus::Running
                && (self
                    .agent
                    .pending_approved_external_actions
                    .contains_key(&(turn_id.to_string(), result.action_id.clone()))
                    || self
                        .agent
                        .claimed_approved_external_actions
                        .contains_key(&(turn_id.to_string(), result.action_id.clone())))
        })
    }

    /// Reports whether one approved external-worker attempt still owns an action.
    pub(crate) fn approved_external_action_attempt_is_current(
        &self,
        turn_id: &str,
        action_id: &str,
        attempt: &str,
    ) -> bool {
        self.agent
            .claimed_approved_external_actions
            .get(&(turn_id.to_string(), action_id.to_string()))
            .map(String::as_str)
            == Some(attempt)
            && self
                .agent_turn_executions()
                .get(turn_id)
                .is_some_and(|execution| {
                    execution.action_results.iter().any(|result| {
                        result.action_id == action_id && result.status == ActionStatus::Running
                    })
                })
    }

    /// Applies a safe provisional projection from a currently claimed network attempt.
    pub(crate) fn apply_approved_external_action_progress(
        &mut self,
        progress: crate::runtime::RuntimeApprovedExternalActionProgress,
    ) -> Result<bool> {
        self.apply_action_presentation_progress(progress.presentation)
    }

    /// Returns the recorded approval binding for one external action.
    ///
    /// `Some(Some(generation))` is an approval bound to the tool-schema
    /// generation whose assertions validated the approved arguments,
    /// `Some(None)` is an approval that recorded no generation, and `None` means
    /// no approval record exists for this action because the call is authorized by
    /// policy in the same actor step that planned it.
    fn recorded_approved_mcp_schema_generation(
        &self,
        turn_id: &str,
        action_id: &str,
    ) -> Option<Option<String>> {
        self.agent
            .pending_approved_external_actions
            .get(&(turn_id.to_string(), action_id.to_string()))
            .map(|offer| offer.schema_generation.clone())
    }

    /// Returns the bounded failure that must settle one approved MCP call before
    /// any configured hook runs or any transport is leased.
    ///
    /// The freshly planned execution request carries the generation selected from
    /// the current schema, and that generation is compared with the generation the
    /// approval was bound to. An approval that recorded no generation, and a
    /// worker-dispatched call with no recorded approval at all
    /// (`require_recorded_binding`), is unverifiable, so the call fails closed with
    /// a bounded reason instead of dispatching unchecked. Same-step direct dispatch
    /// without an approval record has no approval window to compare against, so its
    /// freshly planned generation is authoritative.
    fn approved_mcp_schema_binding_failure(
        &self,
        turn_id: &str,
        action_id: &str,
        execution_request: &McpExecutionRequest,
        require_recorded_binding: bool,
    ) -> Option<(&'static str, String)> {
        match self.recorded_approved_mcp_schema_generation(turn_id, action_id) {
            Some(Some(bound)) => {
                validate_mcp_execution_schema_generation(execution_request, Some(bound.as_str()))
                    .err()
                    .map(|error| (RUNTIME_MCP_SCHEMA_CHANGED_CODE, error.message().to_string()))
            }
            Some(None) => Some(unbound_schema_binding_failure(execution_request)),
            None if require_recorded_binding => {
                Some(unbound_schema_binding_failure(execution_request))
            }
            None => None,
        }
    }

    /// Binds one approved MCP call to the tool-schema generation selected now.
    ///
    /// Approval re-plans the approved arguments against the currently selected
    /// tool schema, so a metadata refresh can neither invent approval nor widen
    /// the schema generation an earlier approval covered. Arguments that no
    /// longer validate record no binding, and live revalidation settles that call
    /// without dispatch.
    pub(super) fn approved_mcp_schema_generation(
        &mut self,
        server: &str,
        tool: &str,
        arguments_json: &str,
    ) -> Option<String> {
        self.mcp_registry_mut()
            .plan_tool_call(&McpToolCallRequest {
                server_id: server.to_string(),
                tool_name: tool.to_string(),
                arguments_json: arguments_json.to_string(),
                timeout_ms: None,
                approval_bypass: true,
            })
            .ok()
            .map(|plan| plan.schema_generation)
    }

    /// Reports whether an external action still belongs to a live turn execution.
    ///
    /// Joined parents release provider capacity by moving to ledger `Blocked`
    /// and scheduler `Waiting`, but queued and in-flight external actions from
    /// the same batch remain authorized until their retained running result
    /// settles. Other blocked and terminal turns do not retain that authority.
    fn approved_external_action_turn_is_current(&self, turn_id: &str, action_id: &str) -> bool {
        let turn_is_live = self.agent_turn_ledger().turns().iter().any(|turn| {
            turn.turn_id == turn_id
                && (turn.state == AgentTurnState::Running
                    || (turn.state == AgentTurnState::Blocked
                        && self
                            .agent
                            .agent_scheduler
                            .waiting_turns()
                            .any(|work| work.turn_id == turn_id)))
        });
        turn_is_live
            && self
                .agent_turn_executions()
                .get(turn_id)
                .is_some_and(|execution| {
                    execution.action_results.iter().any(|result| {
                        result.action_id == action_id && result.status == ActionStatus::Running
                    })
                })
    }

    /// Claims one approved network or MCP action for async worker execution.
    pub(crate) fn claim_approved_external_action(
        &mut self,
        turn_id: &str,
        action_id: &str,
    ) -> Result<Option<RuntimeApprovedExternalActionDispatch>> {
        if self.runtime_budget_assembly_enabled() {
            return Ok(None);
        }
        self.claim_approved_external_action_inner(turn_id, action_id, None)
    }

    /// Qualifies an explicit external claim, not discovery or issued settlement.
    /// Only a proven local refusal is ordinary unavailability.
    fn external_claim_admission_open(&self, turn: &str) -> Result<bool> {
        if self.agent_provider_failure_is_refused(turn)
            || self.external_claim_has_local_refusal(turn)
        {
            return Ok(false);
        }
        self.ensure_completion_admission_open()?;
        self.ensure_completion_required_gates_ready(turn)?;
        Ok(true)
    }

    /// Capture only the current unissued offer; do not run hooks, reserve a
    /// completion, or lease transport before native budget authorization.
    pub(in crate::runtime::agent) fn budget_external_candidate(
        &self,
        turn: &str,
        action: &str,
    ) -> Result<bool> {
        Ok(self.external_claim_admission_open(turn)?
            && !self.agent_turn_is_human_paused(turn)
            && !self.agent.pending_agent_provider_persistence.contains(turn)
            && !self
                .agent
                .claimed_approved_external_actions
                .keys()
                .any(|(owner, _)| owner == turn)
            && self
                .agent
                .pending_approved_external_actions
                .contains_key(&(turn.into(), action.into()))
            && self.approved_external_action_turn_is_current(turn, action))
    }

    /// A writer-claimed original offer may survive a later numeric crossing,
    /// never a changed approval allocation, pause, Stop or schema/owner fence.
    pub(in crate::runtime::agent) fn claim_approved_external_action_with_budget(
        &mut self,
        turn: &str,
        action: &str,
        offer: &std::sync::Weak<()>,
        claim: &crate::runtime::RuntimeBudgetEffectClaim,
        budget_root: RootKey,
    ) -> Result<Option<RuntimeApprovedExternalActionDispatch>> {
        if !claim.transferred()
            || self
                .agent
                .pending_approved_external_actions
                .get(&(turn.into(), action.into()))
                .is_none_or(|pending| {
                    pending.budget_claim.as_ref() != Some(claim)
                        || !std::sync::Weak::ptr_eq(
                            offer,
                            &std::sync::Arc::downgrade(&pending.identity),
                        )
                })
            || !self.budget_external_candidate(turn, action)?
        {
            return Ok(None);
        }
        self.claim_approved_external_action_inner(turn, action, Some(budget_root))
    }

    fn claim_approved_external_action_inner(
        &mut self,
        turn_id: &str,
        action_id: &str,
        budget_root: Option<RootKey>,
    ) -> Result<Option<RuntimeApprovedExternalActionDispatch>> {
        let budget_claimed = budget_root.is_some();
        // Already-issued settlement never calls this fence. An explicit claim
        // must not hide a shared failure behind ordinary turn unavailability.
        if !self.external_claim_admission_open(turn_id)? {
            return Ok(None);
        }
        if self.agent_turn_is_human_paused(turn_id)
            || (!budget_claimed && self.budget_activity_inhibits_turn(turn_id))
            || budget_root
                .as_ref()
                .is_some_and(|root| !self.external_budget_custody_available(root))
        {
            return Ok(None);
        }
        let identity = (turn_id.to_string(), action_id.to_string());
        if self
            .agent
            .pending_agent_provider_persistence
            .contains(turn_id)
        {
            return Ok(None);
        }
        if self
            .agent
            .claimed_approved_external_actions
            .iter()
            .any(|((claimed_turn_id, _), _)| claimed_turn_id == turn_id)
        {
            return Ok(None);
        }
        if !self
            .agent
            .pending_approved_external_actions
            .contains_key(&identity)
        {
            return Ok(None);
        }
        if !self.approved_external_action_turn_is_current(turn_id, action_id) {
            self.agent
                .pending_approved_external_actions
                .remove(&identity);
            return Ok(None);
        }
        let attempt = format!(
            "external-{}",
            self.agent.next_approved_external_action_attempt
        );
        self.agent.next_approved_external_action_attempt = self
            .agent
            .next_approved_external_action_attempt
            .saturating_add(1);
        self.reserve_external_completion(
            turn_id,
            action_id,
            &attempt,
            budget_claimed,
            budget_root,
        )?;
        if self
            .agent
            .claimed_approved_external_actions
            .insert(identity.clone(), attempt.clone())
            .is_some()
        {
            self.discard_issued_external_completion(turn_id, action_id, &attempt);
            return Ok(None);
        }
        match self.prepare_approved_external_action_dispatch(
            turn_id,
            action_id,
            &attempt,
            budget_claimed,
        ) {
            Ok(Some(mut dispatch)) => {
                dispatch.budget_custody =
                    self.bind_external_budget_custody(turn_id, action_id, &attempt);
                dispatch.arm_unenrolled_budget_http();
                Ok(Some(dispatch))
            }
            Ok(None) => {
                self.discard_issued_external_completion(turn_id, action_id, &attempt);
                self.agent
                    .claimed_approved_external_actions
                    .remove(&identity);
                Ok(None)
            }
            Err(error) => {
                self.complete_approved_external_action(RuntimeApprovedExternalActionOutcome {
                    turn_id: turn_id.to_string(),
                    action_id: action_id.to_string(),
                    attempt,
                    result: Err(error),
                    mcp_transport: None,
                })?;
                Ok(None)
            }
        }
    }

    /// Prepares immutable worker inputs while retaining turn state in the actor.
    fn prepare_approved_external_action_dispatch(
        &mut self,
        turn_id: &str,
        action_id: &str,
        attempt: &str,
        budget_claimed: bool,
    ) -> Result<Option<RuntimeApprovedExternalActionDispatch>> {
        if !self.approved_external_action_turn_is_current(turn_id, action_id) {
            self.agent
                .pending_approved_external_actions
                .remove(&(turn_id.to_string(), action_id.to_string()));
            return Ok(None);
        }
        let turn = self
            .agent_turn_ledger()
            .turns()
            .iter()
            .find(|turn| turn.turn_id == turn_id)
            .cloned();
        let Some(turn) = turn else {
            self.agent
                .pending_approved_external_actions
                .remove(&(turn_id.to_string(), action_id.to_string()));
            return Ok(None);
        };
        let execution = self.agent_turn_executions().get(turn_id).cloned();
        let Some(execution) = execution else {
            self.agent
                .pending_approved_external_actions
                .remove(&(turn_id.to_string(), action_id.to_string()));
            return Ok(None);
        };
        let action = execution
            .response
            .action_batch
            .as_ref()
            .and_then(|batch| batch.actions.iter().find(|action| action.id == action_id))
            .cloned();
        let Some(action) = action else {
            self.agent
                .pending_approved_external_actions
                .remove(&(turn_id.to_string(), action_id.to_string()));
            return Ok(None);
        };
        if !execution
            .action_results
            .iter()
            .any(|result| result.action_id == action_id && result.status == ActionStatus::Running)
        {
            self.agent
                .pending_approved_external_actions
                .remove(&(turn_id.to_string(), action_id.to_string()));
            return Ok(None);
        }

        if !self.queue_ordered_provider_header(&turn.pane_id, &execution, &action)? {
            self.append_agent_status_text_to_terminal_buffer(
                &turn.pane_id,
                &format!(
                    "agent: {}",
                    runtime_agent_action_summary(&action)
                        .unwrap_or_else(|| "external action".to_string())
                ),
            )?;
        }
        self.append_agent_trace_turn_event(
            &turn.pane_id,
            &turn.turn_id,
            &format!(
                "action {} type={} external_worker=started",
                action.id,
                action.action_type()
            ),
        )?;

        let mcp = match &action.payload {
            AgentActionPayload::McpCall {
                server,
                tool,
                arguments_json,
            } => {
                let request = McpToolCallRequest {
                    server_id: server.clone(),
                    tool_name: tool.clone(),
                    arguments_json: arguments_json.clone(),
                    timeout_ms: None,
                    approval_bypass: true,
                };
                let plan = match self.mcp_registry_mut().plan_tool_call(&request) {
                    Ok(plan) => plan,
                    Err(error) => {
                        let error = MezError::from(error);
                        let result = ActionResult::failed(
                            &turn,
                            &action,
                            ActionStatus::Failed,
                            runtime_mcp_error_code(&error),
                            error.message().to_string(),
                        )?;
                        self.complete_approved_external_action(
                            RuntimeApprovedExternalActionOutcome {
                                turn_id: turn_id.to_string(),
                                action_id: action_id.to_string(),
                                attempt: attempt.to_string(),
                                result: Ok(result),
                                mcp_transport: None,
                            },
                        )?;
                        return Ok(None);
                    }
                };
                let execution_request = McpExecutionRequest::from(&plan);
                // The current schema and the approved binding are compared before
                // any configured hook runs or any transport is leased, so a drifted
                // or unbound approval settles this unexecuted call with no hook side
                // effects and no dispatch.
                if let Some((error_code, message)) = self.approved_mcp_schema_binding_failure(
                    turn_id,
                    action_id,
                    &execution_request,
                    true,
                ) {
                    let result = ActionResult::failed(
                        &turn,
                        &action,
                        ActionStatus::Failed,
                        error_code,
                        message,
                    )?;
                    self.complete_approved_external_action(RuntimeApprovedExternalActionOutcome {
                        turn_id: turn_id.to_string(),
                        action_id: action_id.to_string(),
                        attempt: attempt.to_string(),
                        result: Ok(result),
                        mcp_transport: None,
                    })?;
                    return Ok(None);
                }
                if let Some(block) = self.admit_autonomous_pre_action_hooks(
                    HookEvent::PreMcpToolUse,
                    &runtime_pre_mcp_hook_payload(&turn, &action, server, tool, arguments_json),
                    budget_claimed,
                )? {
                    let mut result = ActionResult::failed(
                        &turn,
                        &action,
                        ActionStatus::Denied,
                        "hook_blocked",
                        block.message.clone(),
                    )?;
                    result.structured_content_json = Some(block.structured_json());
                    self.complete_approved_external_action(RuntimeApprovedExternalActionOutcome {
                        turn_id: turn_id.to_string(),
                        action_id: action_id.to_string(),
                        attempt: attempt.to_string(),
                        result: Ok(result),
                        mcp_transport: None,
                    })?;
                    return Ok(None);
                }
                let environment = std::env::vars().collect();
                let auth_store = self.auth_store().cloned();
                self.append_approved_mcp_action_audit(&turn, &action, "started")?;
                let transport = self
                    .integration
                    .mcp_transports_mut()
                    .take(server)
                    .ok_or_else(|| {
                        MezError::invalid_state(format!(
                            "MCP server `{server}` has no owned runtime transport"
                        ))
                    })?;
                Some(RuntimeApprovedMcpActionDispatch {
                    plan,
                    transport: Some(transport),
                    environment,
                    auth_store,
                })
            }
            _ if network_action_plan(&action).is_some() => {
                if let Some(result) = self.unavailable_search_profile(&turn, &action)? {
                    // The actor settles this local result before dispatch or
                    // budget custody is transferred, so no worker join is due.
                    self.complete_approved_external_action(RuntimeApprovedExternalActionOutcome {
                        turn_id: turn_id.to_string(),
                        action_id: action_id.to_string(),
                        attempt: attempt.to_string(),
                        result: Ok(result),
                        mcp_transport: None,
                    })?;
                    return Ok(None);
                }
                let plan = network_action_plan(&action).ok_or_else(|| {
                    MezError::invalid_state("approved network action has no network plan")
                })?;
                if let Some(result) =
                    self.network_action_loop_guard_failure(&turn, &action, &plan.policy_command)?
                {
                    self.complete_approved_external_action(RuntimeApprovedExternalActionOutcome {
                        turn_id: turn_id.to_string(),
                        action_id: action_id.to_string(),
                        attempt: attempt.to_string(),
                        result: Ok(result),
                        mcp_transport: None,
                    })?;
                    return Ok(None);
                }
                self.record_network_action_history(&turn.turn_id, &action, &plan.policy_command);
                None
            }
            _ => {
                return Err(MezError::invalid_state(
                    "approved external action is neither network nor MCP",
                ));
            }
        };
        let cancellation =
            crate::runtime::processes::native_cancellation::NativeActionCancellation::new();
        self.agent.approved_external_cancellations.insert(
            (turn_id.to_string(), action_id.to_string()),
            cancellation.clone(),
        );
        if let Some(mcp) = &mcp
            && let Some(server) = self
                .mcp_registry()
                .list_servers()
                .into_iter()
                .find(|server| server.configured.id == mcp.plan.server_id)
        {
            let configured = server.configured.clone();
            self.agent
                .approved_mcp_transport_leases
                .insert((turn_id.to_string(), action_id.to_string()), configured);
        }
        Ok(Some(RuntimeApprovedExternalActionDispatch {
            turn,
            action,
            attempt: attempt.to_string(),
            cancellation,
            mcp,
            budget_custody: None,
            unenrolled_http: None,
            #[cfg(test)]
            http_transport_for_tests: None,
            #[cfg(test)]
            result_handoff_gate_for_tests: None,
            #[cfg(test)]
            accepted_result_for_tests: None,
        }))
    }

    /// Applies one approved external worker result through actor-owned state.
    pub(crate) fn complete_approved_external_action(
        &mut self,
        outcome: RuntimeApprovedExternalActionOutcome,
    ) -> Result<bool> {
        if self.external_completion_requires_join(&outcome) {
            return Ok(false);
        }
        self.apply_approved_external_worker_outcome(outcome)
    }

    /// Applies ordinary or already-qualified joined evidence to live custody.
    pub(super) fn apply_approved_external_worker_outcome(
        &mut self,
        mut outcome: RuntimeApprovedExternalActionOutcome,
    ) -> Result<bool> {
        let refused = self.agent_provider_failure_is_refused(&outcome.turn_id);
        let duplicate = self.external_completion_duplicate(
            &outcome.turn_id,
            &outcome.action_id,
            &outcome.attempt,
        );
        if refused && duplicate.is_err() {
            // Required error/raw custody already belongs to this exact receipt.
            // Refusal forbids retry; repeated delivery cannot re-enter it.
            return Ok(false);
        }
        if let Some(applied) = duplicate? {
            return Ok(applied);
        }
        let identity = (outcome.turn_id.clone(), outcome.action_id.clone());
        if self
            .agent
            .claimed_approved_external_actions
            .get(&identity)
            .map(String::as_str)
            != Some(outcome.attempt.as_str())
        {
            return Ok(false);
        }
        if !refused
            && (!self
                .approved_external_action_turn_is_current(&outcome.turn_id, &outcome.action_id)
                || !self.issued_external_completion_is_current(
                    &outcome.turn_id,
                    &outcome.action_id,
                    &outcome.attempt,
                ))
        {
            let same_pending_group = self.external_completion_pending_group_is_current(
                &outcome.turn_id,
                &outcome.action_id,
                &outcome.attempt,
            );
            self.return_completed_mcp_transport(&identity, outcome.mcp_transport.take());
            self.agent.approved_external_cancellations.remove(&identity);
            self.agent.approved_mcp_transport_leases.remove(&identity);
            self.discard_issued_external_completion(
                &outcome.turn_id,
                &outcome.action_id,
                &outcome.attempt,
            );
            if same_pending_group {
                self.agent
                    .pending_approved_external_actions
                    .remove(&identity);
            }
            self.agent
                .claimed_approved_external_actions
                .remove(&identity);
            return Ok(false);
        }
        let key = self.retain_external_completion(outcome)?;
        // Raw outcome ownership is installed before either delivery record is
        // removed. No fallible operation or await occurs in this transfer.
        self.agent
            .pending_approved_external_actions
            .remove(&identity);
        self.agent
            .claimed_approved_external_actions
            .remove(&identity);
        self.agent.approved_external_cancellations.remove(&identity);
        let transport = self.take_retained_mcp_transport(&key);
        self.return_completed_mcp_transport(&identity, transport);
        self.agent.approved_mcp_transport_leases.remove(&identity);
        if refused {
            // The remote call may already have applied effects. Raw evidence
            // and its original lease survive, without projection, ACKs, hooks
            // or another provider/action dispatch from the refused turn.
            return Ok(true);
        }
        let scope = self.begin_completion_scope(&key.0, CompletionScope::Callback);
        let applied = self.apply_retained_external_completion(&key);
        if let Err(error) = &applied {
            self.fail_external_completion(&key, error);
        }
        self.end_completion_scope(scope, "external_callback", false, applied)
    }

    /// Returns only the still-owned leased configuration, not a newer connection.
    fn return_completed_mcp_transport(
        &mut self,
        identity: &(String, String),
        returned: Option<(String, crate::runtime::RuntimeMcpTransport)>,
    ) {
        let Some((server_id, transport)) = returned else {
            return;
        };
        let still_owned = self
            .agent
            .approved_mcp_transport_leases
            .get(identity)
            .is_some_and(|configured| {
                configured.id == server_id
                    && self
                        .mcp_registry()
                        .list_servers()
                        .into_iter()
                        .any(|server| {
                            server.configured == *configured
                                && server.configured.enabled
                                && server.status == mez_agent::mcp::McpServerStatus::Available
                        })
            });
        if still_owned
            && !self
                .integration
                .mcp_transports_mut()
                .transports
                .contains_key(&server_id)
        {
            self.integration
                .mcp_transports_mut()
                .insert(server_id, transport);
        }
    }

    /// Advances one newly retained outcome; required failures retain entered
    /// phase and payload without rerunning worker, audit or completed hooks.
    fn apply_retained_external_completion(&mut self, key: &ExternalCompletionKey) -> Result<bool> {
        self.external_completion_phase(key, ExternalCompletionPhase::Projection)?;
        let Some(turn) = self
            .agent_turn_ledger()
            .turns()
            .iter()
            .find(|turn| turn.turn_id == key.0)
            .cloned()
        else {
            return Err(MezError::invalid_state(
                "retained completion lost its turn owner",
            ));
        };
        let Some(mut execution) = self.agent_turn_executions().get(&key.0).cloned() else {
            return Err(MezError::invalid_state(
                "retained completion lost its execution owner",
            ));
        };
        let action = execution
            .response
            .action_batch
            .as_ref()
            .and_then(|batch| batch.actions.iter().find(|action| action.id == key.1))
            .cloned();
        let Some(action) = action else {
            return Err(MezError::invalid_state(
                "retained completion lost its action owner",
            ));
        };
        let result_index = execution
            .action_results
            .iter()
            .position(|result| result.action_id == key.1);
        let Some(result_index) = result_index else {
            return Err(MezError::invalid_state(
                "retained completion lost its result slot",
            ));
        };
        let mut result = match self.retained_external_result(key)? {
            Ok(result) => result.clone(),
            Err(error) => {
                let error_code = if matches!(&action.payload, AgentActionPayload::McpCall { .. }) {
                    runtime_mcp_error_code(error)
                } else {
                    runtime_mezzanine_error_code(error.kind())
                };
                ActionResult::failed(
                    &turn,
                    &action,
                    ActionStatus::Failed,
                    error_code,
                    error.message().to_string(),
                )?
            }
        };
        self.append_network_action_progress_guidance(&turn.turn_id, &action, &mut result);
        if result.turn_id != turn.turn_id
            || result.agent_id != turn.agent_id
            || result.action_id != action.id
            || result.action_type != action.action_type()
            || !result.is_terminal()
        {
            return Err(MezError::invalid_state(
                "external terminal result differs from admitted action owner",
            ));
        }
        execution.action_results[result_index] = result.clone();
        let mcp_tool_error = execution.action_results.iter().any(|result| {
            result.action_type == "mcp_call"
                && result
                    .structured_content_json
                    .as_deref()
                    .and_then(|content| serde_json::from_str::<serde_json::Value>(content).ok())
                    .and_then(|content| {
                        content.get("is_error").and_then(serde_json::Value::as_bool)
                    })
                    .unwrap_or(false)
        });
        if mcp_tool_error {
            execution.final_turn = false;
        }
        execution.terminal_state = runtime_agent_turn_state_from_action_results(
            &execution.action_results,
            execution.final_turn,
        );
        self.agent_turn_executions_mut()
            .insert(turn.turn_id.clone(), execution.clone());
        self.external_completion_phase(key, ExternalCompletionPhase::CanonicalRetained)?;
        self.external_completion_phase(key, ExternalCompletionPhase::ContextEntered)?;
        self.append_settled_external_action_context(&turn.turn_id, &result)?;
        self.external_completion_phase(key, ExternalCompletionPhase::ContextCommitted)?;
        // Both completion audit paths use the current writer in this actor
        // transition. A failure after entering either append is not this refusal.
        if let Some(error) = self
            .persistence
            .audit_log()
            .and_then(crate::security::audit::AuditLog::required_disabled_refusal)
        {
            self.external_completion_phase(key, ExternalCompletionPhase::AuditPolicyRefused)?;
            return Err(error);
        }
        self.external_completion_phase(key, ExternalCompletionPhase::AuditEntered)?;
        if matches!(&action.payload, AgentActionPayload::McpCall { .. }) {
            self.append_approved_mcp_action_audit(
                &turn,
                &action,
                if result.is_error {
                    "failed"
                } else {
                    "succeeded"
                },
            )?;
            self.external_completion_phase(key, ExternalCompletionPhase::AuditAccepted)?;
            let hook_payload = runtime_post_mcp_hook_payload(&turn, &action, &result);
            if self.external_completion_has_staged_budget_claim(key)? {
                // An issued transport can settle, but its admission cannot
                // authorize an independent executable post-hook.
                let diagnostic = self.diagnose_unclaimed_staged_completed_hooks(
                    HookEvent::PostMcpToolUse,
                    &hook_payload,
                );
                self.note_external_completion_diagnostic_error(key, diagnostic);
            } else {
                self.external_completion_phase(key, ExternalCompletionPhase::HooksEntered)?;
                self.run_configured_completed_hooks(HookEvent::PostMcpToolUse, &hook_payload)?;
                self.external_completion_phase(key, ExternalCompletionPhase::HooksAccepted)?;
            }
        } else {
            self.append_agent_network_action_audit(
                &turn,
                &action,
                if result.is_error {
                    "failed"
                } else {
                    "succeeded"
                },
            )?;
            self.external_completion_phase(key, ExternalCompletionPhase::AuditAccepted)?;
        }
        self.ensure_completion_required_gates_ready(&turn.turn_id)?;
        if !self.publish_retained_external_completion(key)? {
            return Ok(true);
        }
        self.continue_external_completion(key)?;
        Ok(true)
    }

    /// Runs the remaining group suffix only after optional publication has
    /// transferred. Re-read canonical state because another sibling may have
    /// settled since this receipt first retained its outcome.
    pub(super) fn continue_external_completion(
        &mut self,
        key: &ExternalCompletionKey,
    ) -> Result<bool> {
        if !self.completion_group_publication_ready(&key.0) {
            return Ok(false);
        }
        let turn = self
            .agent_turn_ledger()
            .turn(&key.0)
            .cloned()
            .ok_or_else(|| MezError::invalid_state("external continuation turn is unavailable"))?;
        let mut execution = self
            .agent_turn_executions()
            .get(&key.0)
            .cloned()
            .ok_or_else(|| {
                MezError::invalid_state("external continuation execution is unavailable")
            })?;
        let result_index = execution
            .action_results
            .iter()
            .position(|result| result.action_id == key.1)
            .ok_or_else(|| {
                MezError::invalid_state("external continuation result is unavailable")
            })?;
        if self.agent_turn_is_human_paused(&turn.turn_id) {
            let observed_result = execution.action_results[result_index].clone();
            self.retain_human_paused_execution(&turn, execution, &[observed_result])?;
            self.transfer_external_completion(key)?;
            return Ok(true);
        }
        if let Some(error) = self.external_group_required_failure(key) {
            return Err(error);
        }
        let siblings_pending = execution.action_results.iter().any(|result| {
            matches!(result.status, ActionStatus::Running | ActionStatus::Blocked)
                && !self.action_result_is_inactive_pending_shell_sibling(&turn.turn_id, result)
        });
        // Header flushing only drains outcomes queued by earlier work. The newly
        // settled deferred result must derive and install its own ordinary pane
        // outcome here, before correction or terminal cleanup releases this
        // response owner and before the execution may be removed. Aggregate
        // loop-guard summaries are published at most once by the shared
        // presenter, so cross-family settlement order cannot repeat them.
        self.present_agent_action_outcomes_to_terminal_buffer(&turn.pane_id, &execution)?;
        let failure_feedback_queued = if execution.terminal_state == AgentTurnState::Failed
            && !siblings_pending
            && execution
                .action_results
                .iter()
                .any(mez_agent::outcome::runtime_action_result_is_feedback_candidate)
        {
            self.append_runtime_agent_execution_failure_audit(&turn, &execution)?;
            match self.settle_agent_failure_feedback_for_correction(
                &turn,
                &mut execution,
                "approved_external_action_failed",
            )? {
                super::CompletionSettlementDisposition::Queued => true,
                super::CompletionSettlementDisposition::Declined => false,
                super::CompletionSettlementDisposition::Retained => return Ok(true),
            }
        } else {
            false
        };
        if failure_feedback_queued {
            self.agent_turn_executions_mut().remove(&turn.turn_id);
            self.transfer_external_completion(key)?;
            return Ok(true);
        }
        // Canonical execution/context already owns this result. Group lifecycle
        // below is distinct from per-action required-gate and publication stages.
        if siblings_pending && execution.terminal_state == AgentTurnState::Failed {
            self.agent_turn_executions_mut()
                .insert(turn.turn_id.clone(), execution);
            self.transfer_external_completion(key)?;
            return Ok(true);
        }
        let ready_for_provider_continuation =
            self.completion_provider_continuation_ready(&turn.turn_id);
        if ready_for_provider_continuation && turn.state == AgentTurnState::Running {
            self.admit_completion_provider_continuation(&turn.turn_id)?;
        }
        if matches!(
            execution.terminal_state,
            AgentTurnState::Completed | AgentTurnState::Failed | AgentTurnState::Interrupted
        ) {
            self.complete_running_agent_turn_and_start_ready(
                &turn,
                execution.terminal_state,
                "approved_external_action_settled",
            )?;
            self.transfer_external_completion(key)?;
            return Ok(true);
        }
        self.agent_turn_executions_mut()
            .insert(turn.turn_id.clone(), execution.clone());
        if self.park_joined_coordination_after_settlement(&turn.turn_id)? {
            self.transfer_external_completion(key)?;
            return Ok(true);
        }
        if ready_for_provider_continuation {
            self.resume_dependency_wait_if_ready(
                &turn.turn_id,
                "approved_external_action_result_ready",
            )?;
        } else if self.execution_has_pending_shell_dispatch(&turn.turn_id, &execution) {
            let _ = self.dispatch_stored_running_shell_actions(&turn.turn_id)?;
        }
        self.transfer_external_completion(key)?;
        Ok(true)
    }

    /// Appends one MCP call audit record while execution remains actor-owned.
    fn append_approved_mcp_action_audit(
        &mut self,
        turn: &AgentTurnRecord,
        action: &AgentAction,
        outcome: &str,
    ) -> Result<()> {
        let AgentActionPayload::McpCall {
            server,
            tool,
            arguments_json,
        } = &action.payload
        else {
            return Ok(());
        };
        let Some(audit_log) = self.persistence.audit_log_mut() else {
            return Ok(());
        };
        audit_log.append(AuditRecord::mcp_call(
            self.session.id.to_string(),
            AuditActor {
                kind: "agent".to_string(),
                id: turn.agent_id.clone(),
            },
            server,
            tool,
            format!("{}:{}", turn.turn_id, action.id),
            arguments_json,
            outcome,
        ))?;
        Ok(())
    }

    /// Runs the execute running mcp actions for turn operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    #[cfg(test)]
    pub(super) fn execute_running_mcp_actions_for_turn(
        &mut self,
        turn: &AgentTurnRecord,
        execution: &mut AgentTurnExecution,
    ) -> Result<usize> {
        if execution.terminal_state != AgentTurnState::Running {
            return Ok(0);
        }
        let Some(batch) = execution.response.action_batch.clone() else {
            return Ok(0);
        };
        let mut executed = 0usize;
        for index in 0..execution.action_results.len() {
            if execution.action_results[index].status != ActionStatus::Running
                || execution.action_results[index].action_type != "mcp_call"
            {
                continue;
            }
            let action = batch
                .actions
                .iter()
                .find(|action| action.id == execution.action_results[index].action_id)
                .cloned()
                .ok_or_else(|| {
                    MezError::invalid_state("running MCP result does not match an action")
                })?;
            if !self.queue_ordered_provider_header(&turn.pane_id, execution, &action)? {
                self.append_agent_status_text_to_terminal_buffer(
                    &turn.pane_id,
                    &format!(
                        "agent: {}",
                        runtime_agent_action_summary(&action)
                            .unwrap_or_else(|| "MCP call".to_string())
                    ),
                )?;
            }
            let permission_policy = self.permission_policy_for_turn(turn);
            let auto_allowed = permission_policy.approval_policy
                == mez_agent::ApprovalPolicy::AutoAllow
                && mez_agent::action_supports_auto_allow(
                    &action,
                    mez_agent::ActionPlanningInput::default(),
                );
            let policy_allowed = permission_policy.approval_policy.bypasses_prompts();
            execution.action_results[index] =
                self.execute_mcp_action_for_turn(turn, &action, auto_allowed || policy_allowed)?;
            self.flush_ordered_provider_headers(&turn.pane_id, execution)?;
            executed = executed.saturating_add(1);
        }
        let mcp_tool_error = execution.action_results.iter().any(|result| {
            result.action_type == "mcp_call"
                && result
                    .structured_content_json
                    .as_deref()
                    .and_then(|content| serde_json::from_str::<serde_json::Value>(content).ok())
                    .and_then(|content| {
                        content.get("is_error").and_then(serde_json::Value::as_bool)
                    })
                    .unwrap_or(false)
        });
        if mcp_tool_error {
            execution.final_turn = false;
        }
        execution.terminal_state = if mcp_tool_error {
            AgentTurnState::Running
        } else {
            runtime_agent_turn_state_from_action_results(
                &execution.action_results,
                execution.final_turn,
            )
        };
        if execution.terminal_state == AgentTurnState::Running
            && (mcp_tool_error || runtime_execution_ready_for_provider_continuation(execution))
        {
            for result in execution
                .action_results
                .iter()
                .filter(|result| result.action_type == "mcp_call")
            {
                self.append_action_result_context_if_absent(&turn.turn_id, result)?;
            }
        }
        Ok(executed)
    }

    /// Runs the execute running mcp actions for turn async operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    #[allow(
        dead_code,
        reason = "retained for direct service adapters outside the serialized actor"
    )]
    pub(super) async fn execute_running_mcp_actions_for_turn_async(
        &mut self,
        turn: &AgentTurnRecord,
        execution: &mut AgentTurnExecution,
    ) -> Result<usize> {
        if execution.terminal_state != AgentTurnState::Running {
            return Ok(0);
        }
        let Some(batch) = execution.response.action_batch.clone() else {
            return Ok(0);
        };
        let mut executed = 0usize;
        for index in 0..execution.action_results.len() {
            if execution.action_results[index].status != ActionStatus::Running
                || execution.action_results[index].action_type != "mcp_call"
            {
                continue;
            }
            let action = batch
                .actions
                .iter()
                .find(|action| action.id == execution.action_results[index].action_id)
                .cloned()
                .ok_or_else(|| {
                    MezError::invalid_state("running MCP result does not match an action")
                })?;
            if !self.queue_ordered_provider_header(&turn.pane_id, execution, &action)? {
                self.append_agent_status_text_to_terminal_buffer(
                    &turn.pane_id,
                    &format!(
                        "agent: {}",
                        runtime_agent_action_summary(&action)
                            .unwrap_or_else(|| "MCP call".to_string())
                    ),
                )?;
            }
            let permission_policy = self.permission_policy_for_turn(turn);
            let auto_allowed = permission_policy.approval_policy
                == mez_agent::ApprovalPolicy::AutoAllow
                && mez_agent::action_supports_auto_allow(
                    &action,
                    mez_agent::ActionPlanningInput::default(),
                );
            let policy_allowed = permission_policy.approval_policy.bypasses_prompts();
            execution.action_results[index] = self
                .execute_mcp_action_for_turn_async(turn, &action, auto_allowed || policy_allowed)
                .await?;
            self.flush_ordered_provider_headers(&turn.pane_id, execution)?;
            executed = executed.saturating_add(1);
        }
        let mcp_tool_error = execution.action_results.iter().any(|result| {
            result.action_type == "mcp_call"
                && result
                    .structured_content_json
                    .as_deref()
                    .and_then(|content| serde_json::from_str::<serde_json::Value>(content).ok())
                    .and_then(|content| {
                        content.get("is_error").and_then(serde_json::Value::as_bool)
                    })
                    .unwrap_or(false)
        });
        if mcp_tool_error {
            execution.final_turn = false;
        }
        execution.terminal_state = if mcp_tool_error {
            AgentTurnState::Running
        } else {
            runtime_agent_turn_state_from_action_results(
                &execution.action_results,
                execution.final_turn,
            )
        };
        if execution.terminal_state == AgentTurnState::Running
            && (mcp_tool_error || runtime_execution_ready_for_provider_continuation(execution))
        {
            for result in execution
                .action_results
                .iter()
                .filter(|result| result.action_type == "mcp_call")
            {
                self.append_action_result_context_if_absent(&turn.turn_id, result)?;
            }
        }
        Ok(executed)
    }

    #[allow(
        dead_code,
        reason = "retained for direct service adapters outside the serialized actor"
    )]
    pub(super) async fn execute_running_network_actions_for_turn_async(
        &mut self,
        turn: &AgentTurnRecord,
        execution: &mut AgentTurnExecution,
    ) -> Result<usize> {
        let Some(batch) = execution.response.action_batch.clone() else {
            return Ok(0);
        };
        let can_execute_running_actions = execution.terminal_state == AgentTurnState::Running;
        let mut executed = 0usize;
        let mut preexecuted = 0usize;
        for index in 0..execution.action_results.len() {
            if !matches!(
                execution.action_results[index].action_type,
                "web_search" | "fetch_url"
            ) {
                continue;
            }
            if execution.action_results[index].status != ActionStatus::Running {
                if matches!(
                    execution.action_results[index].status,
                    ActionStatus::Succeeded | ActionStatus::Failed
                ) {
                    let action = batch
                        .actions
                        .iter()
                        .find(|action| action.id == execution.action_results[index].action_id)
                        .cloned()
                        .ok_or_else(|| {
                            MezError::invalid_state(
                                "settled network result does not match an action",
                            )
                        })?;
                    self.record_preexecuted_network_action_result(
                        turn,
                        execution,
                        &action,
                        &execution.action_results[index],
                    )?;
                    self.flush_ordered_provider_headers(&turn.pane_id, execution)?;
                    self.append_network_action_progress_guidance(
                        &turn.turn_id,
                        &action,
                        &mut execution.action_results[index],
                    );
                    preexecuted = preexecuted.saturating_add(1);
                }
                continue;
            }
            if !can_execute_running_actions {
                continue;
            }
            let action = batch
                .actions
                .iter()
                .find(|action| action.id == execution.action_results[index].action_id)
                .cloned()
                .ok_or_else(|| {
                    MezError::invalid_state("running network result does not match an action")
                })?;
            if let Some(result) = self.unavailable_search_profile(turn, &action)? {
                execution.action_results[index] = result;
                self.flush_ordered_provider_headers(&turn.pane_id, execution)?;
                executed = executed.saturating_add(1);
                continue;
            }
            let Some(plan) = network_action_plan(&action) else {
                continue;
            };
            let request_key = plan.policy_command.clone();
            if let Some(result) =
                self.network_action_loop_guard_failure(turn, &action, &request_key)?
            {
                self.append_agent_trace_turn_event(
                    &turn.pane_id,
                    &turn.turn_id,
                    &format!(
                        "action {} {} reason=network_action_loop_guard",
                        action.id,
                        runtime_action_status_name(result.status)
                    ),
                )?;
                execution.action_results[index] = result;
                self.flush_ordered_provider_headers(&turn.pane_id, execution)?;
                continue;
            }
            if !self.queue_ordered_provider_header(&turn.pane_id, execution, &action)? {
                self.append_agent_status_text_to_terminal_buffer(
                    &turn.pane_id,
                    &format!(
                        "agent: {}",
                        runtime_agent_action_summary(&action)
                            .unwrap_or_else(|| "network action".to_string())
                    ),
                )?;
            }
            self.append_agent_trace_turn_event(
                &turn.pane_id,
                &turn.turn_id,
                &format!(
                    "action {} type={} network_executor=started",
                    action.id,
                    action.action_type()
                ),
            )?;
            let transport = ReqwestProviderHttpTransport;
            self.record_network_action_history(&turn.turn_id, &action, &request_key);
            let mut result =
                execute_network_action_with_transport_async(turn, &action, &transport).await?;
            self.append_network_action_progress_guidance(&turn.turn_id, &action, &mut result);
            if !result.is_error && self.agent_verbose_enabled(&turn.pane_id) {
                self.queue_ordered_provider_result(&turn.pane_id, execution, &action, &result)?;
            }
            let outcome = if result.is_error {
                "failed"
            } else {
                "succeeded"
            };
            self.append_agent_network_action_audit(turn, &action, outcome)?;
            self.append_agent_trace_turn_event(
                &turn.pane_id,
                &turn.turn_id,
                &format!(
                    "action {} {} reason=runtime_network_action",
                    action.id,
                    runtime_action_status_name(result.status)
                ),
            )?;
            execution.action_results[index] = result;
            self.flush_ordered_provider_headers(&turn.pane_id, execution)?;
            executed = executed.saturating_add(1);
        }
        execution.terminal_state = runtime_agent_turn_state_from_action_results(
            &execution.action_results,
            execution.final_turn,
        );
        if execution.terminal_state == AgentTurnState::Running
            && runtime_execution_ready_for_provider_continuation(execution)
        {
            for result in execution
                .action_results
                .iter()
                .filter(|result| matches!(result.action_type, "web_search" | "fetch_url"))
            {
                self.append_action_result_context_if_absent(&turn.turn_id, result)?;
            }
            self.agent
                .pending_agent_provider_tasks
                .insert(turn.turn_id.clone());
        }
        Ok(executed.saturating_add(preexecuted))
    }

    /// Commits one settled external action result to model-visible context.
    ///
    /// Deferred external lanes call this after settlement so the provider
    /// tool-result projection can emit the call's result for the whole execution
    /// group. Families that do not commit through a deferred lane are ignored,
    /// and the append itself stays idempotent.
    pub(crate) fn append_settled_external_action_context(
        &mut self,
        turn_id: &str,
        result: &ActionResult,
    ) -> Result<()> {
        if !runtime_external_action_commits_model_context(result) {
            return Ok(());
        }
        self.append_action_result_context_if_absent(turn_id, result)
    }

    /// Settles a selected profile without a binding locally, before any HTTP.
    fn unavailable_search_profile(
        &self,
        turn: &AgentTurnRecord,
        action: &AgentAction,
    ) -> Result<Option<ActionResult>> {
        if !matches!(action.payload, AgentActionPayload::WebSearch { .. })
            || self.integration.legacy_search_available()
        {
            return Ok(None);
        }
        Ok(Some(ActionResult::failed(
            turn,
            action,
            ActionStatus::Failed,
            "search_profile_unavailable",
            "The selected search profile is not executable in this build. No search was sent and no fallback was attempted.",
        )?))
    }

    /// Records presentation and audit side effects for network actions that
    /// were executed by the async provider worker before actor ingress.
    fn record_preexecuted_network_action_result(
        &mut self,
        turn: &AgentTurnRecord,
        execution: &AgentTurnExecution,
        action: &AgentAction,
        result: &ActionResult,
    ) -> Result<()> {
        let Some(plan) = network_action_plan(action) else {
            return Ok(());
        };
        if !self.queue_ordered_provider_header(&turn.pane_id, execution, action)? {
            self.append_agent_status_text_to_terminal_buffer(
                &turn.pane_id,
                &format!(
                    "agent: {}",
                    runtime_agent_action_summary(action)
                        .unwrap_or_else(|| "network action".to_string())
                ),
            )?;
        }
        self.record_network_action_history(&turn.turn_id, action, &plan.policy_command);
        if !result.is_error && self.agent_verbose_enabled(&turn.pane_id) {
            self.queue_ordered_provider_result(&turn.pane_id, execution, action, result)?;
        }
        let outcome = if result.is_error {
            "failed"
        } else {
            "succeeded"
        };
        self.append_agent_network_action_audit(turn, action, outcome)?;
        self.append_agent_trace_turn_event(
            &turn.pane_id,
            &turn.turn_id,
            &format!(
                "action {} {} reason=provider_worker_network_action",
                action.id,
                runtime_action_status_name(result.status)
            ),
        )?;
        Ok(())
    }

    /// Runs the execute mcp action for turn operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    #[cfg(test)]
    pub(super) fn execute_mcp_action_for_turn(
        &mut self,
        turn: &AgentTurnRecord,
        action: &AgentAction,
        approved: bool,
    ) -> Result<ActionResult> {
        let AgentActionPayload::McpCall {
            server,
            tool,
            arguments_json,
        } = &action.payload
        else {
            return Err(MezError::invalid_args(
                "MCP execution requires an mcp_call action",
            ));
        };
        let permission_policy = self.permission_policy_for_turn(turn);
        let request = McpToolCallRequest {
            server_id: server.clone(),
            tool_name: tool.clone(),
            arguments_json: arguments_json.clone(),
            timeout_ms: None,
            approval_bypass: permission_policy.approval_bypass(),
        };
        let plan = match self.mcp_registry_mut().plan_tool_call(&request) {
            Ok(plan) => plan,
            Err(error) => {
                let error = MezError::from(error);
                return ActionResult::failed(
                    turn,
                    action,
                    ActionStatus::Failed,
                    runtime_mcp_error_code(&error),
                    error.message().to_string(),
                )
                .map_err(Into::into);
            }
        };
        if plan.approval_required && !approved && !permission_policy.approval_bypass() {
            return Ok(ActionResult::blocked(
                turn,
                action,
                vec!["approval required before executing MCP tool call".to_string()],
                format!(
                    r#"{{"approval":{{"state":"pending","kind":"mcp_call","action_id":"{}","server":"{}","tool":"{}"}}}}"#,
                    json_escape(&action.id),
                    json_escape(server),
                    json_escape(tool)
                ),
            ));
        }
        let call_id = format!("{}:{}", turn.turn_id, action.id);
        let environment = std::env::vars().collect::<BTreeMap<_, _>>();
        let execution_request = McpExecutionRequest::from(&plan);
        // The current schema and the approved binding are compared before any
        // configured hook runs or any transport is leased, so a drifted or unbound
        // approval settles this unexecuted call with no hook side effects and no
        // dispatch.
        if let Some((error_code, message)) = self.approved_mcp_schema_binding_failure(
            &turn.turn_id,
            &action.id,
            &execution_request,
            false,
        ) {
            return ActionResult::failed(turn, action, ActionStatus::Failed, error_code, message)
                .map_err(Into::into);
        }
        if let Some(block) = self.run_configured_pre_action_hooks(
            HookEvent::PreMcpToolUse,
            &runtime_pre_mcp_hook_payload(turn, action, server, tool, arguments_json),
        )? {
            let mut result = ActionResult::failed(
                turn,
                action,
                ActionStatus::Denied,
                "hook_blocked",
                block.message.clone(),
            )?;
            result.structured_content_json = Some(block.structured_json());
            return Ok(result);
        }
        let audit_log = self.persistence.audit_log_mut();
        let (transports, auth_store) = self.integration.mcp_execution_bindings();
        let mut executor = RuntimeMcpActionExecutor {
            transports,
            audit_log,
            environment,
            auth_store,
            session_id: self.session.id.to_string(),
            actor: AuditActor {
                kind: "agent".to_string(),
                id: turn.agent_id.clone(),
            },
            call_id,
            plan: &plan,
        };
        let result = match execute_mcp_action_through_runtime(
            turn,
            action,
            &execution_request,
            &mut executor,
        ) {
            Ok(result) => result,
            Err(error) => ActionResult::failed(
                turn,
                action,
                ActionStatus::Failed,
                runtime_mcp_error_code(&error),
                error.message().to_string(),
            )?,
        };
        self.run_configured_completed_hooks(
            HookEvent::PostMcpToolUse,
            &runtime_post_mcp_hook_payload(turn, action, &result),
        )?;
        Ok(result)
    }

    /// Runs the execute mcp action for turn async operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    #[allow(
        dead_code,
        reason = "retained for direct service adapters outside the serialized actor"
    )]
    pub(super) async fn execute_mcp_action_for_turn_async(
        &mut self,
        turn: &AgentTurnRecord,
        action: &AgentAction,
        approved: bool,
    ) -> Result<ActionResult> {
        let AgentActionPayload::McpCall {
            server,
            tool,
            arguments_json,
        } = &action.payload
        else {
            return Err(MezError::invalid_args(
                "MCP execution requires an mcp_call action",
            ));
        };
        let permission_policy = self.permission_policy_for_turn(turn);
        let request = McpToolCallRequest {
            server_id: server.clone(),
            tool_name: tool.clone(),
            arguments_json: arguments_json.clone(),
            timeout_ms: None,
            approval_bypass: permission_policy.approval_bypass(),
        };
        let plan = match self.mcp_registry_mut().plan_tool_call(&request) {
            Ok(plan) => plan,
            Err(error) => {
                let error = MezError::from(error);
                return ActionResult::failed(
                    turn,
                    action,
                    ActionStatus::Failed,
                    runtime_mcp_error_code(&error),
                    error.message().to_string(),
                )
                .map_err(Into::into);
            }
        };
        if plan.approval_required && !approved && !permission_policy.approval_bypass() {
            return Ok(ActionResult::blocked(
                turn,
                action,
                vec!["approval required before executing MCP tool call".to_string()],
                format!(
                    r#"{{"approval":{{"state":"pending","kind":"mcp_call","action_id":"{}","server":"{}","tool":"{}"}}}}"#,
                    json_escape(&action.id),
                    json_escape(server),
                    json_escape(tool)
                ),
            ));
        }
        let call_id = format!("{}:{}", turn.turn_id, action.id);
        let environment = std::env::vars().collect::<BTreeMap<_, _>>();
        let execution_request = McpExecutionRequest::from(&plan);
        // The current schema and the approved binding are compared before any
        // configured hook runs or any transport is leased, so a drifted or unbound
        // approval settles this unexecuted call with no hook side effects and no
        // dispatch.
        if let Some((error_code, message)) = self.approved_mcp_schema_binding_failure(
            &turn.turn_id,
            &action.id,
            &execution_request,
            false,
        ) {
            return ActionResult::failed(turn, action, ActionStatus::Failed, error_code, message)
                .map_err(Into::into);
        }
        if let Some(block) = self.run_configured_pre_action_hooks(
            HookEvent::PreMcpToolUse,
            &runtime_pre_mcp_hook_payload(turn, action, server, tool, arguments_json),
        )? {
            let mut result = ActionResult::failed(
                turn,
                action,
                ActionStatus::Denied,
                "hook_blocked",
                block.message.clone(),
            )?;
            result.structured_content_json = Some(block.structured_json());
            return Ok(result);
        }
        let audit_log = self.persistence.audit_log_mut();
        let (transports, auth_store) = self.integration.mcp_execution_bindings();
        let mut executor = RuntimeMcpActionExecutor {
            transports,
            audit_log,
            environment,
            auth_store,
            session_id: self.session.id.to_string(),
            actor: AuditActor {
                kind: "agent".to_string(),
                id: turn.agent_id.clone(),
            },
            call_id,
            plan: &plan,
        };
        let result = match execute_mcp_action_through_runtime_async(
            turn,
            action,
            &execution_request,
            &mut executor,
        )
        .await
        {
            Ok(result) => result,
            Err(error) => ActionResult::failed(
                turn,
                action,
                ActionStatus::Failed,
                runtime_mcp_error_code(&error),
                error.message().to_string(),
            )?,
        };
        self.run_configured_completed_hooks(
            HookEvent::PostMcpToolUse,
            &runtime_post_mcp_hook_payload(turn, action, &result),
        )?;
        Ok(result)
    }
}
