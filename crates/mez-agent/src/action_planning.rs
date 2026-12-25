//! Provider-independent initial action-result planning.
//!
//! This module converts one validated MAAP action plus product-supplied policy
//! facts into its initial canonical `ActionResult`. Product adapters retain
//! command classification, local semantic lowering, subagent scope inspection,
//! MCP registry lookup, and concrete execution. The lower planner owns approval
//! transitions, auto-allow metadata, pending-runtime envelopes, and terminal
//! complete/abort results.

use std::error::Error;
use std::fmt;

use crate::network_action::network_action_structured_content_from_plan;
use crate::{
    ActionResult, ActionStatus, AgentAction, AgentActionPayload, AgentContext, AgentTurnExecution,
    AgentTurnResultIdentity, AgentTurnState, ApprovalPolicy, LocalActionPlan, MaapBatch,
    MemoryActionBudget, ModelRequest, ModelResponse, ModelTokenUsage, NetworkActionPlan,
    PermissionEvaluation, RuleDecision, SayStatus, message_payload_digest, message_payload_preview,
    shell_read_observations_for_command, turn_state_from_action_results,
};

const APPROVAL_BROWSER_GUIDANCE: &str =
    "Use /show-approvals to review requests that remain pending.";

/// Product-supplied facts needed to plan one validated action result.
#[derive(Debug, Clone, Copy)]
pub struct ActionPlanningInput<'a> {
    /// Lowered local execution plan, when this is a shell-backed action.
    pub local_plan: Option<&'a LocalActionPlan>,
    /// Product permission decision for the local plan.
    pub local_rule_decision: Option<RuleDecision>,
    /// Structured permission evaluation for the local plan.
    pub local_permission_evaluation: Option<&'a PermissionEvaluation>,
    /// Lowered network execution plan, when this is a network action.
    pub network_plan: Option<&'a NetworkActionPlan>,
    /// Product permission decision for the network plan.
    pub network_rule_decision: Option<RuleDecision>,
    /// Structured permission evaluation for the network plan.
    pub network_permission_evaluation: Option<&'a PermissionEvaluation>,
    /// Active prompt handling policy.
    pub approval_policy: ApprovalPolicy,
    /// Whether fresh approval prompts are bypassed by product policy.
    pub approval_bypass: bool,
    /// Whether the selected MCP tool requires approval.
    pub mcp_approval_required: bool,
    /// Product-computed advisory subagent scope risk for a local action.
    ///
    /// This fact may require approval, but it is not an execution-time
    /// confinement boundary. Concrete scope enforcement belongs to the active
    /// sandbox backend.
    pub subagent_scope_risk: Option<&'a str>,
    /// Whether a prompting local action may attempt sandboxed execution before
    /// requesting user approval.
    pub sandbox_first_local_prompts: bool,
    /// Product permission decision for the message recipient.
    ///
    /// Products apply explicit deny and allow rules before the effective
    /// approval policy, so this is the authoritative message decision.
    pub message_rule_decision: Option<RuleDecision>,
    /// Structured product permission evaluation for the message recipient.
    pub message_permission_evaluation: Option<&'a PermissionEvaluation>,
}

impl Default for ActionPlanningInput<'_> {
    fn default() -> Self {
        Self {
            local_plan: None,
            local_rule_decision: None,
            local_permission_evaluation: None,
            network_plan: None,
            network_rule_decision: None,
            network_permission_evaluation: None,
            approval_policy: ApprovalPolicy::Ask,
            approval_bypass: false,
            mcp_approval_required: true,
            subagent_scope_risk: None,
            sandbox_first_local_prompts: false,
            message_rule_decision: None,
            message_permission_evaluation: None,
        }
    }
}

/// Canonical initial results and lifecycle state derived for one MAAP batch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlannedBatchActionResults {
    /// Initial result for every action in provider-authored order.
    pub action_results: Vec<ActionResult>,
    /// Whether the provider declared this batch terminal after effects finish.
    pub final_turn: bool,
    /// Lifecycle state derived from all initial results and final-turn intent.
    pub terminal_state: AgentTurnState,
}

/// Plans initial canonical results for one validated MAAP batch.
///
/// Persistent-memory guardrails run before the injected product planner so
/// skipped memory actions cannot reach concrete runtime dispatch. All other
/// actions retain provider order and delegate product-specific planning facts
/// through the callback.
pub fn plan_batch_action_results<Error>(
    turn: &(impl AgentTurnResultIdentity + ?Sized),
    context: &AgentContext,
    batch: &MaapBatch,
    mut plan_action: impl FnMut(&AgentAction) -> Result<ActionResult, Error>,
) -> Result<PlannedBatchActionResults, Error> {
    let mut action_results = Vec::with_capacity(batch.actions.len());
    let mut memory_budget = MemoryActionBudget::from_context(context);
    for action in &batch.actions {
        if let Some(result) = memory_budget.accept_or_skip(turn, action, &batch.rationale) {
            action_results.push(result);
            continue;
        }
        action_results.push(plan_action(action)?);
    }
    let final_turn = crate::maap::batch_requests_terminal_completion(&batch.actions);
    let terminal_state = turn_state_from_action_results(&action_results, final_turn);
    Ok(PlannedBatchActionResults {
        action_results,
        final_turn,
        terminal_state,
    })
}

/// Projects one validated MAAP batch into the canonical turn-execution record.
///
/// Product adapters supply only per-action policy planning. Request, response,
/// token accounting, ordered results, final-turn intent, and lifecycle state
/// are assembled by the provider-independent owner.
pub fn plan_turn_execution_from_batch<Error>(
    turn: &(impl AgentTurnResultIdentity + ?Sized),
    context: &AgentContext,
    request: ModelRequest,
    response: ModelResponse,
    latest_response_usage: ModelTokenUsage,
    batch: &MaapBatch,
    plan_action: impl FnMut(&AgentAction) -> Result<ActionResult, Error>,
) -> Result<AgentTurnExecution, Error> {
    let planned = plan_batch_action_results(turn, context, batch, plan_action)?;
    Ok(AgentTurnExecution {
        request,
        response,
        latest_response_usage,
        routing_token_usage_by_model: std::collections::BTreeMap::new(),
        action_results: planned.action_results,
        final_turn: planned.final_turn,
        terminal_state: planned.terminal_state,
    })
}

/// Builds the canonical terminal failure used when negotiation finishes
/// without an executable MAAP batch.
pub fn failed_turn_execution_without_batch(
    request: ModelRequest,
    response: ModelResponse,
    latest_response_usage: ModelTokenUsage,
) -> AgentTurnExecution {
    AgentTurnExecution {
        request,
        response,
        latest_response_usage,
        routing_token_usage_by_model: std::collections::BTreeMap::new(),
        action_results: Vec::new(),
        final_turn: true,
        terminal_state: AgentTurnState::Failed,
    }
}

/// Plans the initial canonical result for one validated MAAP action.
pub fn plan_action_result(
    turn: &(impl AgentTurnResultIdentity + ?Sized),
    action: &AgentAction,
    input: ActionPlanningInput<'_>,
) -> ActionPlanningResult<ActionResult> {
    match &action.payload {
        AgentActionPayload::Say {
            status,
            text,
            content_type,
        } => Ok(ActionResult::succeeded(
            turn,
            action,
            vec![text.clone()],
            Some(say_action_structured_content_json(
                *status,
                content_type,
                text,
            )),
        )),
        AgentActionPayload::RequestCapability { .. } => Err(ActionPlanningError::new(
            "request_capability reached executable action planning",
        )),
        AgentActionPayload::RequestSkills => Ok(ActionResult::running(
            turn,
            action,
            vec!["skill catalog accepted for runtime lookup".to_string()],
            Some(r#"{"state":"pending_runtime_skill_lookup"}"#.to_string()),
        )),
        AgentActionPayload::CallSkill { name, .. } => Ok(ActionResult::running(
            turn,
            action,
            vec![format!("skill {name} accepted for runtime loading")],
            Some(serde_json::json!({"state":"pending_runtime_skill_load","name":name}).to_string()),
        )),
        _ if input.local_plan.is_some() => plan_local_action(turn, action, input),
        _ if input.network_plan.is_some() => plan_network_action(turn, action, input),
        AgentActionPayload::SendMessage {
            recipient,
            scope,
            content_type,
            payload,
            ..
        } => plan_message_action(
            turn,
            action,
            recipient,
            scope.as_deref(),
            content_type,
            payload,
            input,
        ),
        AgentActionPayload::SpawnAgent {
            role,
            placement,
            cooperation_mode,
            read_scopes,
            write_scopes,
            session_mode,
            size,
            reasoning_effort,
            lifetime,
            objective,
            task_prompt,
        } => Ok(ActionResult::running(
            turn,
            action,
            vec!["subagent spawn accepted for control endpoint placement".to_string()],
            Some(
                serde_json::json!({
                    "role":role,"placement":placement,"cooperation_mode":cooperation_mode,
                    "read_scopes":read_scopes,"write_scopes":write_scopes,
                    "session":session_mode.map(|mode| mode.as_str()),
                    "lifetime":lifetime.as_str(),"objective":objective,
                    "size":size,"reasoning_effort":reasoning_effort,"prompt_bytes":task_prompt.len()
                })
                .to_string(),
            ),
        )),
        AgentActionPayload::CloseAgent { .. } => Ok(ActionResult::running(
            turn,
            action,
            vec!["persistent child close accepted for runtime execution".to_string()],
            Some(r#"{"state":"pending_runtime_persistent_child_close"}"#.to_string()),
        )),
        AgentActionPayload::MemorySearch { .. } | AgentActionPayload::MemoryStore { .. } => {
            Ok(ActionResult::running(
                turn,
                action,
                vec!["memory action accepted for runtime execution".to_string()],
                Some(r#"{"state":"pending_runtime_memory"}"#.to_string()),
            ))
        }
        AgentActionPayload::IssueAdd { .. }
        | AgentActionPayload::IssueUpdate { .. }
        | AgentActionPayload::IssueQuery { .. }
        | AgentActionPayload::IssueDelete { .. } => Ok(ActionResult::running(
            turn,
            action,
            vec!["issue action accepted for runtime execution".to_string()],
            Some(r#"{"state":"pending_runtime_issue"}"#.to_string()),
        )),
        AgentActionPayload::McpServerSearch { .. } | AgentActionPayload::McpServerGet { .. } => {
            Ok(ActionResult::running(
                turn,
                action,
                vec!["MCP server discovery accepted for runtime execution".to_string()],
                Some(r#"{"state":"pending_runtime_mcp_discovery"}"#.to_string()),
            ))
        }
        AgentActionPayload::ListAgents { .. } => Ok(ActionResult::running(
            turn,
            action,
            vec!["agent discovery accepted for runtime execution".to_string()],
            Some(r#"{"state":"pending_runtime_agent_discovery"}"#.to_string()),
        )),
        AgentActionPayload::Wait { .. } => Ok(ActionResult::running(
            turn,
            action,
            vec!["entered idle state; MMP peer mail will resume this turn".to_string()],
            Some(r#"{"state":"waiting_for_peer_message"}"#.to_string()),
        )),
        AgentActionPayload::ConfigChange {
            setting_path,
            operation,
            ..
        } => plan_config_change(turn, action, setting_path, operation, input),
        AgentActionPayload::McpCall {
            server,
            tool,
            arguments_json,
        } => plan_mcp_call(turn, action, server, tool, arguments_json, input),
        AgentActionPayload::Complete => Ok(ActionResult::succeeded(
            turn,
            action,
            vec!["turn complete".to_string()],
            Some(r#"{"complete":true}"#.to_string()),
        )),
        AgentActionPayload::Abort { reason } => ActionResult::failed(
            turn,
            action,
            ActionStatus::Cancelled,
            "agent_aborted",
            reason,
        )
        .map_err(ActionPlanningError::from_contract),
        _ => Err(ActionPlanningError::new(
            "shell-backed action was not planned before action-result planning",
        )),
    }
}

/// Plans a semantic patch from product permission facts without shell lowering.
/// Preserves explicit deny, scope-risk prompting and auto-allow policy. Returns
/// a planning error for non-patches, invalid syntax or missing permission facts;
/// a running result is admission intent, never execution or filesystem authority.
pub fn plan_semantic_patch_action_result(
    turn: &(impl AgentTurnResultIdentity + ?Sized),
    action: &AgentAction,
    input: ActionPlanningInput<'_>,
) -> ActionPlanningResult<ActionResult> {
    if !matches!(action.payload, AgentActionPayload::ApplyPatch { .. }) {
        return Err(ActionPlanningError::new(
            "semantic patch planning requires apply_patch",
        ));
    }
    let descriptor = crate::local_action::local_action_policy(action)
        .map_err(|error| ActionPlanningError::new(error.message()))?
        .ok_or_else(|| ActionPlanningError::new("semantic patch descriptor unavailable"))?;
    let evaluation = input.local_permission_evaluation;
    let mut decision = evaluation
        .map(|value| value.decision)
        .or(input.local_rule_decision)
        .ok_or_else(|| {
            ActionPlanningError::new("semantic patch permission decision is required")
        })?;
    if decision == RuleDecision::Allow
        && input.subagent_scope_risk.is_some()
        && !prompt_gate_satisfied_by_policy(input)
    {
        decision = RuleDecision::Prompt;
    }
    let auto_allowed =
        decision == RuleDecision::Prompt && input.approval_policy == ApprovalPolicy::AutoAllow;
    let approval = if auto_allowed {
        serde_json::json!({"state":"auto_allowed","kind":"apply_patch","action_id":action.id,"reason":descriptor.summary})
    } else if decision == RuleDecision::Prompt {
        serde_json::json!({"state":"pending","kind":"apply_patch","action_id":action.id,"command":descriptor.policy_command})
    } else {
        serde_json::Value::Null
    };
    let state = if decision == RuleDecision::Prompt && !auto_allowed {
        "pending_approval"
    } else {
        "pending_dispatch"
    };
    let metadata = serde_json::json!({
        "kind":"apply_patch", "summary":descriptor.summary, "command":descriptor.policy_command,
        "policy_descriptor":"apply_patch", "execution_transport":"pending_local_dispatch", "sent_to_pane":false,
        "stateful":false, "approval":approval, "matched_rules":evaluation.map(|value| value.matched_rule_ids.as_slice()).unwrap_or_default(),
        "terminal_observation":{"state":state},
    }).to_string();
    let result = match decision {
        RuleDecision::Forbid => ActionResult::failed(
            turn,
            action,
            ActionStatus::Denied,
            "policy_forbidden",
            "local action denied by permission policy",
        )
        .map_err(ActionPlanningError::from_contract)?,
        RuleDecision::Prompt if !auto_allowed => ActionResult::blocked(
            turn,
            action,
            vec!["approval required before executing local action".into()],
            metadata,
        ),
        _ => {
            let content = if auto_allowed {
                vec![
                    "local action auto-allowed by model assessment".into(),
                    descriptor.summary,
                    APPROVAL_BROWSER_GUIDANCE.into(),
                ]
            } else {
                vec!["local action accepted for local dispatch".into()]
            };
            ActionResult::running(turn, action, content, Some(metadata))
        }
    };
    Ok(result.with_permission_evaluation(evaluation.cloned()))
}

/// Plans one local action after product lowering and permission classification.
fn plan_local_action(
    turn: &(impl AgentTurnResultIdentity + ?Sized),
    action: &AgentAction,
    input: ActionPlanningInput<'_>,
) -> ActionPlanningResult<ActionResult> {
    let plan = input
        .local_plan
        .ok_or_else(|| ActionPlanningError::new("local action plan is required"))?;
    let permission_evaluation = input.local_permission_evaluation;
    let mut decision = permission_evaluation
        .map(|evaluation| evaluation.decision)
        .or(input.local_rule_decision)
        .ok_or_else(|| ActionPlanningError::new("local action permission decision is required"))?;
    if decision == RuleDecision::Allow
        && input.subagent_scope_risk.is_some()
        && !prompt_gate_satisfied_by_policy(input)
    {
        decision = RuleDecision::Prompt;
    }
    let matched_rule_ids = permission_evaluation
        .map(|evaluation| evaluation.matched_rule_ids.as_slice())
        .unwrap_or_default();
    let result = match decision {
        RuleDecision::Allow => Ok(ActionResult::running(
            turn,
            action,
            vec!["local action accepted for local dispatch".to_string()],
            Some(shell_action_structured_content_json(
                action,
                plan,
                Some("pending_local_dispatch"),
                false,
                serde_json::Value::Null,
                matched_rule_ids,
                serde_json::json!({"state":"pending_dispatch"}),
            )),
        )),
        RuleDecision::Prompt
            if input.approval_policy == ApprovalPolicy::AutoAllow
                && action_supports_auto_allow(action, input) =>
        {
            let reason = action_auto_allow_reason(action, input);
            Ok(ActionResult::running(
                turn,
                action,
                vec![
                    "local action auto-allowed by model assessment".to_string(),
                    reason,
                    APPROVAL_BROWSER_GUIDANCE.to_string(),
                ],
                Some(shell_action_structured_content_json(
                    action,
                    plan,
                    Some("pending_local_dispatch"),
                    false,
                    auto_allow_approval_json(action, action.action_type(), input),
                    matched_rule_ids,
                    serde_json::json!({"state":"pending_dispatch"}),
                )),
            ))
        }
        RuleDecision::Prompt => Ok(ActionResult::blocked(
            turn,
            action,
            vec!["approval required before executing local action".to_string()],
            shell_action_structured_content_json(
                action,
                plan,
                Some("pending_local_dispatch"),
                false,
                serde_json::json!({"state":"pending","kind":action.action_type(),"action_id":action.id,"command":plan.policy_command}),
                matched_rule_ids,
                serde_json::json!({"state":"pending_approval"}),
            ),
        )),
        RuleDecision::Forbid => ActionResult::failed(
            turn,
            action,
            ActionStatus::Denied,
            "policy_forbidden",
            "local action denied by permission policy",
        )
        .map_err(ActionPlanningError::from_contract),
    }?;
    Ok(result.with_permission_evaluation(permission_evaluation.cloned()))
}

/// Plans one network action after product permission classification.
fn plan_network_action(
    turn: &(impl AgentTurnResultIdentity + ?Sized),
    action: &AgentAction,
    input: ActionPlanningInput<'_>,
) -> ActionPlanningResult<ActionResult> {
    let plan = input
        .network_plan
        .ok_or_else(|| ActionPlanningError::new("network action plan is required"))?;
    let permission_evaluation = input.network_permission_evaluation;
    let decision = permission_evaluation
        .map(|evaluation| evaluation.decision)
        .or(input.network_rule_decision)
        .ok_or_else(|| {
            ActionPlanningError::new("network action permission decision is required")
        })?;
    let search_evidence = permission_evaluation
        .and_then(|evaluation| evaluation.search_plan.as_deref())
        .map(crate::search::SearchExecutionPlan::public_evidence)
        .transpose()
        .map_err(|error| ActionPlanningError::new(error.to_string()))?;
    let structured = |approval: serde_json::Value, response| {
        if let Some(evidence) = &search_evidence {
            serde_json::json!({
                "kind": action.action_type(),
                "summary": plan.summary,
                "search_plan": evidence,
                "approval": approval,
                "response": response,
            })
            .to_string()
        } else {
            network_action_structured_content_from_plan(action, plan, approval, response)
        }
    };
    let (content, approval, response) = match decision {
        RuleDecision::Allow => (
            vec!["network action accepted for runtime execution".to_string()],
            serde_json::Value::Null,
            serde_json::json!({"state":"pending_runtime_network"}),
        ),
        RuleDecision::Prompt
            if input.approval_policy == ApprovalPolicy::AutoAllow
                && action_supports_auto_allow(action, input) =>
        {
            (
                vec![
                    "network action auto-allowed by model assessment".to_string(),
                    action_auto_allow_reason(action, input),
                    APPROVAL_BROWSER_GUIDANCE.to_string(),
                ],
                auto_allow_approval_json(action, action.action_type(), input),
                serde_json::json!({"state":"pending_runtime_network"}),
            )
        }
        RuleDecision::Prompt => {
            let mut approval = serde_json::json!({"state":"pending","kind":action.action_type(),"action_id":action.id});
            if search_evidence.is_none() {
                approval["policy_command"] = serde_json::json!(plan.policy_command);
            }
            return Ok(ActionResult::blocked(
                turn,
                action,
                vec!["approval required before executing network action".to_string()],
                structured(approval, serde_json::json!({"state":"pending_approval"})),
            )
            .with_permission_evaluation(permission_evaluation.cloned()));
        }
        RuleDecision::Forbid => {
            return ActionResult::failed(
                turn,
                action,
                ActionStatus::Denied,
                "policy_forbidden",
                "network action denied by permission policy",
            )
            .map(|result| result.with_permission_evaluation(permission_evaluation.cloned()))
            .map_err(ActionPlanningError::from_contract);
        }
    };
    Ok(
        ActionResult::running(turn, action, content, Some(structured(approval, response)))
            .with_permission_evaluation(permission_evaluation.cloned()),
    )
}

/// Plans one model-planned MMP `send_message` action against approval facts.
///
/// The product supplies the message-recipient rule decision, which already
/// applies explicit deny and allow rules ahead of the effective approval
/// policy. Explicit deny rules therefore win in every mode, bypassing policies
/// admit the message, auto-allow admits a prompting recipient only when the
/// action carries a non-empty model-authored reason, and ask mode returns a
/// blocked result whose approval payload binds the recipient and payload
/// identity while exposing only a bounded, redacted payload preview.
fn plan_message_action(
    turn: &(impl AgentTurnResultIdentity + ?Sized),
    action: &AgentAction,
    recipient: &str,
    scope: Option<&str>,
    content_type: &str,
    payload: &str,
    input: ActionPlanningInput<'_>,
) -> ActionPlanningResult<ActionResult> {
    let scope = scope.unwrap_or("project");
    let decision = input.message_rule_decision.unwrap_or(RuleDecision::Prompt);
    let permission_evaluation = input.message_permission_evaluation.cloned();
    let result = match decision {
        RuleDecision::Forbid => {
            return ActionResult::failed(
                turn,
                action,
                ActionStatus::Denied,
                "message_recipient_forbidden",
                "message recipient is denied by permission policy",
            )
            .map_err(ActionPlanningError::from_contract);
        }
        RuleDecision::Allow => ActionResult::running(
            turn,
            action,
            vec![format!(
                "message to {recipient} accepted by permission policy"
            )],
            Some(message_action_structured_content_json(
                recipient,
                scope,
                content_type,
                payload,
                message_allowed_approval_json(action, input),
                "pending_runtime_delivery",
            )),
        ),
        RuleDecision::Prompt
            if input.approval_policy == ApprovalPolicy::AutoAllow
                && action_supports_auto_allow(action, input) =>
        {
            ActionResult::running(
                turn,
                action,
                vec![
                    "message auto-allowed by model assessment".to_string(),
                    action_auto_allow_reason(action, input),
                    APPROVAL_BROWSER_GUIDANCE.to_string(),
                ],
                Some(message_action_structured_content_json(
                    recipient,
                    scope,
                    content_type,
                    payload,
                    auto_allow_approval_json(action, action.action_type(), input),
                    "pending_runtime_delivery",
                )),
            )
        }
        RuleDecision::Prompt => ActionResult::blocked(
            turn,
            action,
            vec![format!(
                "approval required before sending a message to {recipient}"
            )],
            message_action_structured_content_json(
                recipient,
                scope,
                content_type,
                payload,
                message_blocked_approval_json(action, recipient, scope, content_type, payload),
                "pending_approval",
            ),
        ),
    };
    Ok(result.with_permission_evaluation(permission_evaluation))
}

/// Builds the structured content carried by one planned message result.
fn message_action_structured_content_json(
    recipient: &str,
    scope: &str,
    content_type: &str,
    payload: &str,
    approval: serde_json::Value,
    delivery_status: &str,
) -> String {
    serde_json::json!({
        "recipient":recipient,"scope":scope,"content_type":content_type,"bytes":payload.len(),
        "message_id":serde_json::Value::Null,"delivery_status":delivery_status,
        "protocol_error":serde_json::Value::Null,"approval":approval
    })
    .to_string()
}

/// Returns the approval metadata for one message admitted by policy.
fn message_allowed_approval_json(
    action: &AgentAction,
    input: ActionPlanningInput<'_>,
) -> serde_json::Value {
    if prompt_gate_satisfied_by_policy(input) {
        policy_approval_json(action, "send_message", input)
    } else {
        serde_json::json!({"state":"allowed","kind":"send_message","action_id":action.id})
    }
}

/// Returns the resumable approval payload for one prompting message.
///
/// The payload binds the recipient and the payload identity so a resumed
/// approval is rejected when either changes, and it carries only a bounded,
/// redacted preview of the message text.
fn message_blocked_approval_json(
    action: &AgentAction,
    recipient: &str,
    scope: &str,
    content_type: &str,
    payload: &str,
) -> serde_json::Value {
    serde_json::json!({
        "state":"pending",
        "kind":"send_message",
        "action_id":action.id,
        "recipient":recipient,
        "scope":scope,
        "content_type":content_type,
        "payload_bytes":payload.len(),
        "payload_sha256":message_payload_digest(content_type, payload),
        "payload_preview":message_payload_preview(payload),
        "required_command":"/approve"
    })
}

/// Plans one configuration mutation against approval policy facts.
fn plan_config_change(
    turn: &(impl AgentTurnResultIdentity + ?Sized),
    action: &AgentAction,
    setting_path: &str,
    operation: &str,
    input: ActionPlanningInput<'_>,
) -> ActionPlanningResult<ActionResult> {
    let policy_allowed = prompt_gate_satisfied_by_policy(input);
    let auto_allowed = !policy_allowed
        && input.approval_policy == ApprovalPolicy::AutoAllow
        && action_supports_auto_allow(action, input);
    if !policy_allowed && !auto_allowed {
        return Ok(ActionResult::blocked(turn, action, vec!["approval required before applying configuration change".to_string()],
            serde_json::json!({"approval":{"state":"pending","kind":"config_change","path":setting_path,"operation":operation,"required_command":"/approve"},"setting_path":setting_path,"operation":operation,"validation":{"status":"pending_primary_approval"},"applied_layer":serde_json::Value::Null,"persistence":{"requested":true,"completed":false,"scope":"user"}}).to_string()));
    }
    let approval = if auto_allowed {
        auto_allow_approval_json(action, "config_change", input)
    } else {
        policy_approval_json(action, "config_change", input)
    };
    let content = if auto_allowed {
        vec![
            "configuration change accepted for runtime application".to_string(),
            APPROVAL_BROWSER_GUIDANCE.to_string(),
        ]
    } else {
        vec!["configuration change accepted for runtime application".to_string()]
    };
    Ok(ActionResult::running(turn, action, content, Some(
        serde_json::json!({"approval":approval,"setting_path":setting_path,"operation":operation,"validation":{"status":"pending_runtime_config_change"},"applied_layer":serde_json::Value::Null,"persistence":{"requested":true,"completed":false,"scope":"user"}}).to_string()
    )))
}

/// Plans one MCP call against tool and approval policy facts.
fn plan_mcp_call(
    turn: &(impl AgentTurnResultIdentity + ?Sized),
    action: &AgentAction,
    server: &str,
    tool: &str,
    arguments_json: &str,
    input: ActionPlanningInput<'_>,
) -> ActionPlanningResult<ActionResult> {
    let policy_allowed = input.mcp_approval_required && prompt_gate_satisfied_by_policy(input);
    let auto_allowed = input.mcp_approval_required
        && !policy_allowed
        && input.approval_policy == ApprovalPolicy::AutoAllow
        && action_supports_auto_allow(action, input);
    if input.mcp_approval_required && !policy_allowed && !auto_allowed {
        return Ok(ActionResult::blocked(turn, action, vec!["approval required before executing MCP tool call".to_string()],
            serde_json::json!({"approval":{"state":"pending","kind":"mcp_call","action_id":action.id,"server":server,"tool":tool}}).to_string()));
    }
    let content = if auto_allowed {
        vec![
            "mcp call auto-allowed by model assessment".to_string(),
            action_auto_allow_reason(action, input),
            APPROVAL_BROWSER_GUIDANCE.to_string(),
        ]
    } else if input.mcp_approval_required {
        vec!["mcp call accepted by approval policy".to_string()]
    } else {
        vec!["mcp call accepted for external-integration execution".to_string()]
    };
    let approval = if auto_allowed {
        auto_allow_approval_json(action, "mcp_call", input)
    } else if input.mcp_approval_required {
        policy_approval_json(action, "mcp_call", input)
    } else {
        serde_json::Value::Null
    };
    let arguments = serde_json::from_str::<serde_json::Value>(arguments_json)
        .map_err(|_| ActionPlanningError::new("validated MCP arguments must be JSON"))?;
    Ok(ActionResult::running(turn, action, content, Some(
        serde_json::json!({"server":server,"tool":tool,"arguments":arguments,"approval":approval}).to_string()
    )))
}

/// Builds the canonical structured payload for a visible say action.
pub fn say_action_structured_content_json(
    status: SayStatus,
    content_type: &str,
    text: &str,
) -> String {
    serde_json::json!({"kind":"say","status":status.as_str(),"content_type":content_type,"text":text}).to_string()
}

/// Builds canonical structured content for a lowered local action.
pub fn shell_action_structured_content_json(
    action: &AgentAction,
    plan: &LocalActionPlan,
    execution_transport: Option<&str>,
    sent_to_pane: bool,
    approval: serde_json::Value,
    matched_rules: &[String],
    terminal_observation: serde_json::Value,
) -> String {
    let generated_command_elided =
        !matches!(action.payload, AgentActionPayload::ShellCommand { .. });
    let command = if generated_command_elided {
        plan.policy_command.clone()
    } else {
        plan.command.clone()
    };
    serde_json::json!({
        "kind":action.action_type(),"summary":plan.summary,"command":command,
        "read_observations":shell_read_observations_for_command(&command),
        "generated_command_elided":generated_command_elided,
        "generated_command_bytes":if generated_command_elided { Some(plan.command.len()) } else { None },
        "execution_transport":execution_transport.unwrap_or("pane_shell"),"sent_to_pane":sent_to_pane,
        "stateful":plan.stateful,"approval":approval,"matched_rules":matched_rules,
        "terminal_observation":terminal_observation
    }).to_string()
}

/// Adds one bounded sandbox-boundary projection to existing shell structured
/// content under the fixed `sandbox_effective` key.
///
/// Only the supplied object is inserted and no other field is rewritten, so
/// callers keep the original bounded document. Content that is not one JSON
/// object is returned unchanged.
pub fn shell_structured_content_with_sandbox_effective_json(
    structured_content_json: &str,
    sandbox_effective: serde_json::Value,
) -> String {
    let Ok(mut document) = serde_json::from_str::<serde_json::Value>(structured_content_json)
    else {
        return structured_content_json.to_string();
    };
    let Some(object) = document.as_object_mut() else {
        return structured_content_json.to_string();
    };
    object.insert("sandbox_effective".to_string(), sandbox_effective);
    document.to_string()
}

/// Returns whether the action has a stable explanation for auto-allow metadata.
pub fn action_supports_auto_allow(action: &AgentAction, input: ActionPlanningInput<'_>) -> bool {
    !action_auto_allow_reason(action, input).trim().is_empty()
}

/// Returns the most concise available action explanation.
pub fn action_auto_allow_reason(action: &AgentAction, input: ActionPlanningInput<'_>) -> String {
    if let Some(plan) = input.local_plan
        && !plan.summary.trim().is_empty()
    {
        return plan.summary.clone();
    }
    if let Some(plan) = input.network_plan
        && !plan.summary.trim().is_empty()
    {
        return plan.summary.clone();
    }
    match &action.payload {
        AgentActionPayload::Say { text, .. } => text.clone(),
        AgentActionPayload::Abort { reason } => reason.clone(),
        AgentActionPayload::Wait { .. } => "wait for MMP peer mail".to_string(),
        AgentActionPayload::SendMessage {
            recipient,
            scope,
            payload,
            ..
        } => {
            format!(
                "send {} message to {recipient} ({} bytes)",
                scope.as_deref().unwrap_or("project"),
                payload.len()
            )
        }
        AgentActionPayload::CallSkill { name, .. } => format!("load skill {name}"),
        AgentActionPayload::RequestSkills => "request available skills".to_string(),
        AgentActionPayload::ConfigChange { setting_path, .. } => {
            format!("change setting {setting_path}")
        }
        AgentActionPayload::McpCall { server, tool, .. } => {
            format!("call {server} tool {tool}")
        }
        _ => String::new(),
    }
}

fn prompt_gate_satisfied_by_policy(input: ActionPlanningInput<'_>) -> bool {
    input.approval_bypass || input.approval_policy.bypasses_prompts()
}

fn policy_approval_json(
    action: &AgentAction,
    kind: &str,
    input: ActionPlanningInput<'_>,
) -> serde_json::Value {
    serde_json::json!({"state":if input.approval_bypass {"bypassed"} else {"full_access"},"kind":kind,"action_id":action.id})
}

fn auto_allow_approval_json(
    action: &AgentAction,
    kind: &str,
    input: ActionPlanningInput<'_>,
) -> serde_json::Value {
    serde_json::json!({"state":"auto_allowed","kind":kind,"action_id":action.id,"reason":action_auto_allow_reason(action, input)})
}

/// Result returned by canonical action-result planning.
pub type ActionPlanningResult<T> = Result<T, ActionPlanningError>;

/// Typed failure returned when product planning facts contradict the action.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActionPlanningError {
    message: String,
}

impl ActionPlanningError {
    fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }
    fn from_contract(error: crate::ActionResultContractError) -> Self {
        Self::new(error.message())
    }
    /// Returns the unformatted planning diagnostic.
    pub fn message(&self) -> &str {
        &self.message
    }
}

impl fmt::Display for ActionPlanningError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl Error for ActionPlanningError {}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        AgentActionResultIdentity, ContextBlock, ContextSourceKind, LocalActionKind,
        permissions::{
            CommandRule, CommandRuleScope, DeclaredCommandEffects, EffectCompleteness,
            PermissionPolicy, RuleMatch,
        },
    };

    struct TestTurn;
    impl AgentTurnResultIdentity for TestTurn {
        fn turn_id(&self) -> &str {
            "turn-1"
        }
        fn agent_id(&self) -> &str {
            "agent-1"
        }
    }

    fn request() -> ModelRequest {
        ModelRequest {
            provider: "test".to_string(),
            model: "test-model".to_string(),
            model_capabilities: Default::default(),
            max_input_tokens: None,
            reasoning_effort: None,
            thinking_enabled: None,
            latency_preference: None,
            prompt_cache_retention: None,
            max_output_tokens: None,
            temperature: None,
            prompt_cache_session_id: None,
            prompt_cache_lineage_id: None,
            turn_id: "turn-1".to_string(),
            agent_id: "agent-1".to_string(),
            available_mcp_tools: Vec::new(),
            memory_actions_enabled: false,
            issue_actions_enabled: false,
            interaction_kind: crate::ModelInteractionKind::ActionExecution,
            allowed_actions: crate::AllowedActionSet::respond_only(),
            stop: None,
            messages: Vec::new().into(),
        }
    }

    fn response(action_batch: Option<MaapBatch>) -> ModelResponse {
        ModelResponse {
            provider: "test".to_string(),
            model: "test-model".to_string(),
            raw_text: "response".to_string(),
            usage: ModelTokenUsage::default(),
            latest_request_usage: None,
            quota_usage: Vec::new(),
            action_batch,
            provider_transcript_events: Vec::new(),
        }
    }

    fn shell_action(_rationale: &str) -> AgentAction {
        AgentAction {
            id: "shell-1".to_string(),

            payload: AgentActionPayload::ShellCommand {
                summary: "Inspect files".to_string(),
                command: "rg --files".to_string(),
                interactive: false,
                stateful: false,
                timeout_ms: None,
            },
        }
    }

    fn local_plan() -> LocalActionPlan {
        LocalActionPlan {
            kind: LocalActionKind::ShellCommand,
            program_dialect: crate::LocalProgramDialect::PaneNative,
            summary: "Inspect files".to_string(),
            command: "rg --files".to_string(),
            input_sidecar: None,
            policy_command: "rg --files".to_string(),
            interactive: false,
            stateful: false,
            timeout_ms: None,
            display_output_after_completion: false,
        }
    }

    /// Builds a valid context with no prior action-result budget usage.
    fn context() -> AgentContext {
        AgentContext::new(vec![ContextBlock {
            source: ContextSourceKind::UserInstruction,
            placement: crate::ContextPlacement::ConversationAppend,
            label: "user".to_string(),
            content: "complete the task".to_string(),
        }])
        .unwrap()
    }

    #[test]
    /// Verifies local permission decisions map to running, blocked, and denied
    /// canonical results while preserving the lower-owned pending-dispatch
    /// structured envelope.
    fn action_planning_maps_local_permission_decisions() {
        let action = shell_action("inspect repository files");
        let plan = local_plan();
        for (decision, status) in [
            (RuleDecision::Allow, ActionStatus::Running),
            (RuleDecision::Prompt, ActionStatus::Blocked),
            (RuleDecision::Forbid, ActionStatus::Denied),
        ] {
            let result = plan_action_result(
                &TestTurn,
                &action,
                ActionPlanningInput {
                    local_plan: Some(&plan),
                    local_rule_decision: Some(decision),
                    ..ActionPlanningInput::default()
                },
            )
            .unwrap();
            assert_eq!(result.status, status);
        }
    }

    #[test]
    /// Verifies a sandbox-first backend cannot convert an approval requirement
    /// into runnable work before the primary user approves the exact action.
    fn action_planning_keeps_sandbox_first_prompts_blocked() {
        let action = shell_action("inspect repository files");
        let plan = local_plan();
        let result = plan_action_result(
            &TestTurn,
            &action,
            ActionPlanningInput {
                local_plan: Some(&plan),
                local_rule_decision: Some(RuleDecision::Prompt),
                sandbox_first_local_prompts: true,
                ..ActionPlanningInput::default()
            },
        )
        .unwrap();

        assert_eq!(result.status, ActionStatus::Blocked);
        assert!(
            result
                .structured_content_json
                .as_deref()
                .unwrap()
                .contains(r#""state":"pending_approval""#)
        );

        let policy_only = plan_action_result(
            &TestTurn,
            &action,
            ActionPlanningInput {
                local_plan: Some(&plan),
                local_rule_decision: Some(RuleDecision::Prompt),
                ..ActionPlanningInput::default()
            },
        )
        .unwrap();
        assert_eq!(policy_only.status, ActionStatus::Blocked);
    }

    #[test]
    /// Verifies the planner retains the exact structured permission evaluation
    /// and exposes stable matched rule identities in shell result metadata.
    fn action_planning_retains_structured_permission_evaluation() {
        let action = shell_action("inspect repository files");
        let plan = local_plan();
        let mut policy = PermissionPolicy::default();
        policy.add_rule(
            CommandRule::new(["rg", "--files"], RuleDecision::Allow, RuleMatch::Exact)
                .unwrap()
                .with_scope(CommandRuleScope::Session)
                .with_id("repository-files")
                .unwrap()
                .with_declared_effects(DeclaredCommandEffects {
                    completeness: EffectCompleteness::Complete,
                    read_scopes: vec![".".to_string()],
                    write_scopes: Vec::new(),
                    network: Some(false),
                    credentials: Some(false),
                    process_control: Some(false),
                })
                .unwrap(),
        );
        let evaluation = policy.evaluate_shell_command_structured(&plan.policy_command);

        let result = plan_action_result(
            &TestTurn,
            &action,
            ActionPlanningInput {
                local_plan: Some(&plan),
                local_permission_evaluation: Some(&evaluation),
                ..ActionPlanningInput::default()
            },
        )
        .unwrap();

        assert_eq!(result.status, ActionStatus::Running);
        assert_eq!(result.permission_evaluation.as_deref(), Some(&evaluation));
        let confinement = result
            .permission_evaluation
            .as_ref()
            .unwrap()
            .confinement_effects
            .as_ref()
            .unwrap();
        assert_eq!(confinement.reads, ["."]);
        let structured = result.structured_content_json.as_deref().unwrap();
        assert!(structured.contains(r#""matched_rules":["repository-files"]"#));
    }

    #[test]
    /// Verifies auto-allow converts a prompting local action into running work
    /// and records the validated local-plan summary in approval metadata.
    fn action_planning_auto_allows_prompted_local_action_with_reason() {
        let action = shell_action("inspect repository files");
        let plan = local_plan();
        let result = plan_action_result(
            &TestTurn,
            &action,
            ActionPlanningInput {
                local_plan: Some(&plan),
                local_rule_decision: Some(RuleDecision::Prompt),
                approval_policy: ApprovalPolicy::AutoAllow,
                ..ActionPlanningInput::default()
            },
        )
        .unwrap();

        assert_eq!(result.status, ActionStatus::Running);
        let structured = result.structured_content_json.unwrap();
        assert!(
            structured.contains(r#""state":"auto_allowed""#),
            "{structured}"
        );
        assert!(structured.contains("Inspect files"), "{structured}");
        assert!(
            result
                .content
                .iter()
                .any(|block| block.text.contains("/show-approvals")),
            "{:?}",
            result.content
        );
    }

    #[test]
    /// Verifies every ask-fallthrough auto-allow presentation advertises the
    /// pending browser while ordinary policy-allowed work does not.
    fn action_planning_limits_approval_browser_guidance_to_auto_allow() {
        let network = AgentAction {
            id: "search-1".to_string(),

            payload: AgentActionPayload::WebSearch {
                query: "mezzanine documentation".to_string(),
                domains: Vec::new(),
                recency_days: None,
                max_results: None,
            },
        };
        let network_plan = NetworkActionPlan {
            summary: "Search current documentation".to_string(),
            policy_command: "curl https://example.test".to_string(),
        };
        let config = AgentAction {
            id: "config-1".to_string(),

            payload: AgentActionPayload::ConfigChange {
                setting_path: "ui.theme".to_string(),
                operation: "set".to_string(),
                value: Some(r#""default""#.to_string()),
            },
        };
        let mcp = AgentAction {
            id: "mcp-1".to_string(),

            payload: AgentActionPayload::McpCall {
                server: "gitlab".to_string(),
                tool: "get_issue".to_string(),
                arguments_json: r#"{"id":1}"#.to_string(),
            },
        };
        let auto_allow = ActionPlanningInput {
            approval_policy: ApprovalPolicy::AutoAllow,
            ..ActionPlanningInput::default()
        };
        let results = [
            plan_action_result(
                &TestTurn,
                &network,
                ActionPlanningInput {
                    network_plan: Some(&network_plan),
                    network_rule_decision: Some(RuleDecision::Prompt),
                    ..auto_allow
                },
            )
            .unwrap(),
            plan_action_result(&TestTurn, &config, auto_allow).unwrap(),
            plan_action_result(&TestTurn, &mcp, auto_allow).unwrap(),
        ];
        for result in results {
            assert!(
                result
                    .content
                    .iter()
                    .any(|block| block.text.contains("/show-approvals")),
                "{:?}",
                result.content
            );
        }

        let allowed = plan_action_result(
            &TestTurn,
            &shell_action("inspect repository files"),
            ActionPlanningInput {
                local_plan: Some(&local_plan()),
                local_rule_decision: Some(RuleDecision::Allow),
                ..ActionPlanningInput::default()
            },
        )
        .unwrap();
        assert!(
            allowed
                .content
                .iter()
                .all(|block| !block.text.contains("/show-approvals")),
            "{:?}",
            allowed.content
        );
    }

    #[test]
    /// Verifies delegated-scope risk is an approval signal under ask mode
    /// rather than a controller-side execution denial.
    fn action_planning_prompts_for_local_subagent_scope_risk() {
        let action = shell_action("inspect repository files");
        let plan = local_plan();
        let result = plan_action_result(
            &TestTurn,
            &action,
            ActionPlanningInput {
                local_plan: Some(&plan),
                local_rule_decision: Some(RuleDecision::Allow),
                subagent_scope_risk: Some("path escapes delegated write scope"),
                ..ActionPlanningInput::default()
            },
        )
        .unwrap();

        assert_eq!(result.status, ActionStatus::Blocked);
        assert!(result.error.is_none());
    }

    #[test]
    /// Verifies model assessment can approve delegated-scope risk under
    /// auto-allow when the action carries a non-empty rationale.
    fn action_planning_auto_allows_local_subagent_scope_risk_with_rationale() {
        let action = shell_action("inspect repository files");
        let plan = local_plan();
        let result = plan_action_result(
            &TestTurn,
            &action,
            ActionPlanningInput {
                local_plan: Some(&plan),
                local_rule_decision: Some(RuleDecision::Allow),
                approval_policy: ApprovalPolicy::AutoAllow,
                subagent_scope_risk: Some("path escapes delegated read scope"),
                ..ActionPlanningInput::default()
            },
        )
        .unwrap();

        assert_eq!(result.status, ActionStatus::Running);
        assert!(result.error.is_none());
    }

    #[test]
    /// Verifies full-access bypasses delegated-scope approval risk while an
    /// explicit command forbid remains terminal.
    fn action_planning_full_access_bypasses_scope_risk_but_not_forbid() {
        let action = shell_action("inspect repository files");
        let plan = local_plan();
        let input = ActionPlanningInput {
            local_plan: Some(&plan),
            local_rule_decision: Some(RuleDecision::Allow),
            approval_policy: ApprovalPolicy::FullAccess,
            subagent_scope_risk: Some("path escapes delegated read scope"),
            ..ActionPlanningInput::default()
        };
        let allowed = plan_action_result(&TestTurn, &action, input).unwrap();
        assert_eq!(allowed.status, ActionStatus::Running);

        let forbidden = plan_action_result(
            &TestTurn,
            &action,
            ActionPlanningInput {
                local_rule_decision: Some(RuleDecision::Forbid),
                ..input
            },
        )
        .unwrap();
        assert_eq!(forbidden.status, ActionStatus::Denied);
        assert_eq!(forbidden.error.unwrap().code, "policy_forbidden");
    }

    #[test]
    /// Verifies configuration and MCP prompt gates block under ask policy but
    /// become running results when full-access policy supplies the required
    /// product authorization fact.
    fn action_planning_applies_config_and_mcp_prompt_policy() {
        let config = AgentAction {
            id: "config-1".to_string(),

            payload: AgentActionPayload::ConfigChange {
                setting_path: "ui.theme".to_string(),
                operation: "set".to_string(),
                value: Some(r#""default""#.to_string()),
            },
        };
        let mcp = AgentAction {
            id: "mcp-1".to_string(),

            payload: AgentActionPayload::McpCall {
                server: "gitlab".to_string(),
                tool: "get_issue".to_string(),
                arguments_json: r#"{"id":1}"#.to_string(),
            },
        };
        assert_eq!(
            plan_action_result(&TestTurn, &config, ActionPlanningInput::default())
                .unwrap()
                .status,
            ActionStatus::Blocked
        );
        assert_eq!(
            plan_action_result(&TestTurn, &mcp, ActionPlanningInput::default())
                .unwrap()
                .status,
            ActionStatus::Blocked
        );
        let full_access = ActionPlanningInput {
            approval_policy: ApprovalPolicy::FullAccess,
            mcp_approval_required: true,
            ..ActionPlanningInput::default()
        };
        assert_eq!(
            plan_action_result(&TestTurn, &config, full_access)
                .unwrap()
                .status,
            ActionStatus::Running
        );
        assert_eq!(
            plan_action_result(&TestTurn, &mcp, full_access)
                .unwrap()
                .status,
            ActionStatus::Running
        );
    }

    #[test]
    /// Verifies shell result shaping uses the product-supplied local plan while
    /// preserving command observation metadata and action identity.
    fn shell_action_structured_content_uses_lowered_plan() {
        let action = shell_action("");
        let plan = local_plan();
        let structured = shell_action_structured_content_json(
            &action,
            &plan,
            None,
            true,
            serde_json::Value::Null,
            &[],
            serde_json::json!({"exit_code":0}),
        );

        let value: serde_json::Value = serde_json::from_str(&structured).unwrap();
        assert_eq!(value["kind"], "shell_command");
        assert_eq!(value["command"], "rg --files");
        assert_eq!(value["sent_to_pane"], true);
        assert_eq!(action.action_id(), "shell-1");
    }

    /// Batch planning preserves provider action order and derives terminal
    /// completion from canonical results plus the final-turn declaration.
    #[test]
    fn batch_action_planning_derives_terminal_state() {
        let action = AgentAction {
            id: "say-1".to_string(),

            payload: AgentActionPayload::Say {
                status: SayStatus::Final,
                text: "Done.".to_string(),
                content_type: "text/plain; charset=utf-8".to_string(),
            },
        };
        let batch = MaapBatch {
            rationale: "finish the requested work".to_string(),

            actions: vec![action],
        };

        let planned = plan_batch_action_results(&TestTurn, &context(), &batch, |action| {
            plan_action_result(&TestTurn, action, ActionPlanningInput::default())
        })
        .unwrap();

        assert_eq!(planned.action_results[0].action_id, "say-1");
        assert!(planned.final_turn);
        assert_eq!(planned.terminal_state, AgentTurnState::Completed);
    }

    /// Verifies validated batch projection constructs the canonical execution
    /// record with ordered results and lifecycle state in the lower crate.
    #[test]
    fn batch_execution_projection_owns_canonical_turn_state() {
        let action = AgentAction {
            id: "say-1".to_string(),

            payload: AgentActionPayload::Say {
                status: SayStatus::Final,
                text: "Done.".to_string(),
                content_type: "text/plain".to_string(),
            },
        };
        let batch = MaapBatch {
            rationale: "finish".to_string(),

            actions: vec![action],
        };

        let execution = plan_turn_execution_from_batch(
            &TestTurn,
            &context(),
            request(),
            response(Some(batch.clone())),
            ModelTokenUsage::default(),
            &batch,
            |action| plan_action_result(&TestTurn, action, ActionPlanningInput::default()),
        )
        .unwrap();

        assert_eq!(execution.action_results[0].action_id, "say-1");
        assert!(execution.final_turn);
        assert_eq!(execution.terminal_state, AgentTurnState::Completed);
        assert!(execution.routing_token_usage_by_model.is_empty());
    }

    /// Verifies missing-batch failure projection is terminal, result-free, and
    /// preserves the durable request and latest response usage.
    #[test]
    fn missing_batch_execution_projection_is_terminal_failure() {
        let latest_usage = ModelTokenUsage {
            input_tokens: 12,
            output_tokens: 3,
            ..ModelTokenUsage::default()
        };
        let execution =
            failed_turn_execution_without_batch(request(), response(None), latest_usage);

        assert_eq!(execution.latest_response_usage, latest_usage);
        assert!(execution.action_results.is_empty());
        assert!(execution.final_turn);
        assert_eq!(execution.terminal_state, AgentTurnState::Failed);
    }

    /// Batch planning applies memory wrapper guardrails before invoking the
    /// product planner so skipped placeholders cannot reach runtime dispatch.
    #[test]
    fn batch_action_planning_skips_memory_placeholders_before_product_planning() {
        let action = AgentAction {
            id: "memory-1".to_string(),

            payload: AgentActionPayload::MemorySearch {
                query: "placeholder".to_string(),
                limit: Some(1),
            },
        };
        let batch = MaapBatch {
            rationale: "comply with the required function call".to_string(),

            actions: vec![action],
        };

        let planned = plan_batch_action_results(
            &TestTurn,
            &context(),
            &batch,
            |_| -> ActionPlanningResult<ActionResult> {
                panic!("memory placeholder must not reach product planning")
            },
        )
        .unwrap();

        assert_eq!(planned.action_results[0].status, ActionStatus::Succeeded);
        assert!(
            planned.action_results[0]
                .structured_content_json
                .as_deref()
                .unwrap()
                .contains("memory_wrapper_placeholder")
        );
    }

    /// Builds one `list_agents` discovery action for planning scenarios.
    fn list_agents_action(agent_type: Option<&str>) -> AgentAction {
        AgentAction {
            id: "list-agents-1".to_string(),

            payload: AgentActionPayload::ListAgents {
                agent_type: agent_type.map(str::to_string),
                scope: None,
            },
        }
    }

    /// Builds one `send_message` action for approval-mode scenarios.
    fn send_message_action(recipient: &str, payload: &str) -> AgentAction {
        AgentAction {
            id: "message-1".to_string(),

            payload: AgentActionPayload::SendMessage {
                expect_reply: false,
                recipient: recipient.to_string(),
                scope: None,
                content_type: "text/plain; charset=utf-8".to_string(),
                payload: payload.to_string(),
                correlation_id: None,
            },
        }
    }

    /// Verifies read-only agent discovery never prompts in any approval mode and
    /// stays unaffected by a prompting recipient rule decision.
    #[test]
    fn list_agents_never_prompts_in_any_approval_mode() {
        for approval_policy in [
            ApprovalPolicy::Ask,
            ApprovalPolicy::AutoAllow,
            ApprovalPolicy::FullAccess,
            ApprovalPolicy::HostAccess,
        ] {
            for agent_type in [
                None,
                Some("primary"),
                Some("subagent"),
                Some("internal"),
                Some("all"),
            ] {
                let result = plan_action_result(
                    &TestTurn,
                    &list_agents_action(agent_type),
                    ActionPlanningInput {
                        approval_policy,
                        ..ActionPlanningInput::default()
                    },
                )
                .unwrap();
                assert_eq!(
                    result.status,
                    ActionStatus::Running,
                    "{approval_policy:?} must not prompt for list_agents {agent_type:?}"
                );
            }
        }
    }

    /// Verifies model-planned messages follow the four-mode approval matrix for
    /// direct recipients and every fan-out recipient scope.
    #[test]
    fn send_message_follows_approval_mode_matrix() {
        for recipient in [
            "agent-7",
            "agent:agent-7",
            "session",
            "role:reviewer",
            "capability:search",
            "group:session",
        ] {
            let action = send_message_action(recipient, "peer update");
            let planning = |approval_policy, message_rule_decision| ActionPlanningInput {
                approval_policy,
                message_rule_decision: Some(message_rule_decision),
                ..ActionPlanningInput::default()
            };

            let blocked = plan_action_result(
                &TestTurn,
                &action,
                planning(ApprovalPolicy::Ask, RuleDecision::Prompt),
            )
            .unwrap();
            assert_eq!(blocked.status, ActionStatus::Blocked, "{recipient}");

            let allowed = plan_action_result(
                &TestTurn,
                &action,
                planning(ApprovalPolicy::AutoAllow, RuleDecision::Prompt),
            )
            .unwrap();
            assert_eq!(allowed.status, ActionStatus::Running, "{recipient}");
            for approval_policy in [ApprovalPolicy::FullAccess, ApprovalPolicy::HostAccess] {
                let bypassed = plan_action_result(
                    &TestTurn,
                    &action,
                    planning(approval_policy, RuleDecision::Allow),
                )
                .unwrap();
                assert_eq!(bypassed.status, ActionStatus::Running, "{recipient}");
            }
            for approval_policy in [
                ApprovalPolicy::Ask,
                ApprovalPolicy::AutoAllow,
                ApprovalPolicy::FullAccess,
                ApprovalPolicy::HostAccess,
            ] {
                let denied = plan_action_result(
                    &TestTurn,
                    &action,
                    planning(approval_policy, RuleDecision::Forbid),
                )
                .unwrap();
                assert_eq!(denied.status, ActionStatus::Denied, "{recipient}");
            }
        }
    }

    /// Verifies a blocked send approval binds the recipient and payload identity
    /// while carrying only a bounded, redacted payload preview.
    #[test]
    fn blocked_send_approval_binds_recipient_and_payload() {
        let payload = "first line\n".to_string() + &"x".repeat(400);
        let action = send_message_action("role:reviewer", &payload);
        let blocked = plan_action_result(
            &TestTurn,
            &action,
            ActionPlanningInput {
                approval_policy: ApprovalPolicy::Ask,
                message_rule_decision: Some(RuleDecision::Prompt),
                ..ActionPlanningInput::default()
            },
        )
        .unwrap();

        let structured: serde_json::Value =
            serde_json::from_str(blocked.structured_content_json.as_deref().unwrap()).unwrap();
        let approval = &structured["approval"];
        assert_eq!(approval["kind"], "send_message");
        assert_eq!(approval["recipient"], "role:reviewer");
        assert_eq!(approval["content_type"], "text/plain; charset=utf-8");
        assert_eq!(approval["payload_bytes"], payload.len());
        assert_eq!(
            approval["payload_sha256"],
            crate::message_payload_digest("text/plain; charset=utf-8", &payload)
        );
        let preview = approval["payload_preview"].as_str().unwrap();
        assert!(preview.len() <= crate::MESSAGE_APPROVAL_PREVIEW_BYTES);
        assert!(preview.ends_with("..."));
        assert!(!preview.contains('\n'));
        assert!(!structured.to_string().contains(&payload));
    }
    /// Semantic planning preserves explicit deny and human prompt boundaries
    /// without emitting a shell program, sidecar or generated-source byte count.
    /// Auto-allow remains an explicit policy decision with a semantic rationale.
    #[test]
    fn semantic_patch_planning_needs_no_shell_lowering_and_keeps_policy_gates() {
        let action = AgentAction {
            id: "patch".into(),
            payload: AgentActionPayload::ApplyPatch {
                patch: "*** Begin Patch\n*** Add File: file\n+content\n*** End Patch".into(),
                strip: None,
            },
        };
        for (decision, status) in [
            (RuleDecision::Allow, ActionStatus::Running),
            (RuleDecision::Prompt, ActionStatus::Blocked),
            (RuleDecision::Forbid, ActionStatus::Denied),
        ] {
            let result = plan_semantic_patch_action_result(
                &TestTurn,
                &action,
                ActionPlanningInput {
                    local_rule_decision: Some(decision),
                    ..ActionPlanningInput::default()
                },
            )
            .unwrap();
            assert_eq!(result.status, status);
            if let Some(text) = result.structured_content_json {
                let metadata: serde_json::Value = serde_json::from_str(&text).unwrap();
                assert_eq!(metadata["policy_descriptor"], "apply_patch");
                for absent in [
                    "generated_command_bytes",
                    "input_sidecar",
                    "stdout",
                    "exit_code",
                ] {
                    assert!(metadata.get(absent).is_none());
                }
            }
        }
        let allowed = plan_semantic_patch_action_result(
            &TestTurn,
            &action,
            ActionPlanningInput {
                local_rule_decision: Some(RuleDecision::Prompt),
                approval_policy: ApprovalPolicy::AutoAllow,
                ..ActionPlanningInput::default()
            },
        )
        .unwrap();
        assert_eq!(allowed.status, ActionStatus::Running);
        assert!(
            allowed
                .structured_content_json
                .unwrap()
                .contains("auto_allowed")
        );
        assert!(
            plan_semantic_patch_action_result(&TestTurn, &action, ActionPlanningInput::default())
                .is_err()
        );
    }
}
