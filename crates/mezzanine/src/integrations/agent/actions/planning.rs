//! Product inputs for provider-independent action-result planning.
//!
//! This adapter computes concrete permission, subagent-scope risk, non-executable local classification,
//! and MCP approval facts, then delegates canonical action-result construction
//! to `mez-agent`. Runtime execution and product error projection remain in the
//! composition crate.

use super::super::{
    ActionResult, AgentAction, AgentActionPayload, AgentTurnRecord, MezError, Result,
    local_action_plan,
};
use super::AgentTurnRunner;
use mez_agent::{ActionPlanningInput, network_action_plan, subagent_action_scope_violation};

impl<'a, P> AgentTurnRunner<'a, P> {
    /// Plans one initial action result from product-owned policy facts.
    pub(crate) fn plan_action_result(
        &self,
        turn: &AgentTurnRecord,
        action: &AgentAction,
    ) -> Result<ActionResult> {
        if matches!(action.payload, AgentActionPayload::ApplyPatch { .. }) {
            let descriptor = mez_agent::local_action_policy(action)?.ok_or_else(|| {
                MezError::invalid_state("semantic patch policy descriptor unavailable")
            })?;
            let risk = self
                .subagent_scope
                .map(|scope| {
                    subagent_action_scope_violation(
                        self.subagent_scope_enforcement,
                        scope,
                        action,
                        &descriptor.policy_command,
                        self.permissions.shell_classification(),
                    )
                })
                .transpose()
                .map_err(MezError::invalid_args)?
                .flatten();
            let evaluation = self
                .permissions
                .evaluate_command_structured(&descriptor.policy_command);
            return mez_agent::plan_semantic_patch_action_result(
                turn,
                action,
                ActionPlanningInput {
                    local_permission_evaluation: Some(&evaluation),
                    approval_policy: self.permissions.approval_policy(),
                    approval_bypass: self.permissions.approval_bypass(),
                    subagent_scope_risk: risk.as_deref(),
                    ..ActionPlanningInput::default()
                },
            )
            .map_err(|error| MezError::invalid_state(error.message()));
        }
        let local_plan = local_action_plan(action)?;
        let (network_plan, search_plan) = if let AgentActionPayload::WebSearch {
            query,
            domains,
            recency_days,
            max_results,
        } = &action.payload
        {
            let Some(revision) = self.permissions.builtin_search_revision() else {
                // The network reducer settles this unbound slot locally. A
                // terminal failure here would suppress runnable siblings in
                // the same batch before the reducer can offer their work.
                return Ok(ActionResult::running(turn, action, Vec::new(), None));
            };
            let request = mez_agent::search::SearchRequest {
                query: query.clone(),
                domains: domains.clone(),
                recency_days: *recency_days,
                max_results: *max_results,
            };
            let plan = mez_agent::search::SearchExecutionPlan::installed_ddg(&request, revision)
                .map_err(|error| MezError::invalid_args(error.to_string()))?;
            let url = plan
                .ddg_url(&request)
                .map_err(|error| MezError::invalid_args(error.to_string()))?;
            (
                Some(mez_agent::NetworkActionPlan {
                    summary: format!("I’ll search the web for `{query}`."),
                    policy_command: format!("curl {}", mez_agent::shell_quote(&url)),
                }),
                Some(plan),
            )
        } else {
            (network_action_plan(action), None)
        };
        let subagent_scope_risk = match (self.subagent_scope, local_plan.as_ref()) {
            (Some(scope), Some(plan)) => subagent_action_scope_violation(
                self.subagent_scope_enforcement,
                scope,
                action,
                &plan.policy_command,
                self.permissions.shell_classification(),
            )
            .map_err(MezError::invalid_args)?,
            _ => None,
        };
        let local_permission_evaluation = local_plan.as_ref().map(|plan| {
            self.permissions
                .evaluate_command_structured(&plan.policy_command)
        });
        let network_permission_evaluation = network_plan.as_ref().map(|plan| {
            let mut evaluation = if search_plan.is_some() {
                self.permissions
                    .evaluate_search_command(&plan.policy_command)
            } else {
                self.permissions
                    .evaluate_command_structured(&plan.policy_command)
            };
            evaluation.search_plan = search_plan.map(Box::new);
            evaluation
        });
        let mcp_approval_required = match &action.payload {
            AgentActionPayload::McpCall { server, tool, .. } => {
                self.mcp_tool_requires_approval(server, tool)
            }
            _ => false,
        };
        let message_plan = mez_agent::message_action_plan(action);
        let message_rule_decision = message_plan.as_ref().map(|plan| {
            self.permissions
                .evaluate_message_recipient_with_scope(&plan.recipient, &plan.scope)
        });
        let message_permission_evaluation = message_plan.as_ref().map(|plan| {
            self.permissions
                .evaluate_command_structured(&plan.policy_command)
        });

        mez_agent::plan_action_result(
            turn,
            action,
            ActionPlanningInput {
                local_plan: local_plan.as_ref(),
                local_rule_decision: None,
                local_permission_evaluation: local_permission_evaluation.as_ref(),
                network_plan: network_plan.as_ref(),
                network_rule_decision: None,
                network_permission_evaluation: network_permission_evaluation.as_ref(),
                approval_policy: self.permissions.approval_policy(),
                approval_bypass: self.permissions.approval_bypass(),
                mcp_approval_required,
                subagent_scope_risk: subagent_scope_risk.as_deref(),
                sandbox_first_local_prompts: self.permissions.sandbox_first_local_prompts(),
                message_rule_decision,
                message_permission_evaluation: message_permission_evaluation.as_ref(),
            },
        )
        .map_err(|error| MezError::invalid_state(error.message()))
    }

    /// Returns whether the selected live MCP tool requires approval.
    fn mcp_tool_requires_approval(&self, server: &str, tool: &str) -> bool {
        self.available_mcp_tools
            .iter()
            .find(|available| available.server_id == server && available.tool_name == tool)
            .map(|available| available.approval_required)
            .unwrap_or(true)
    }
}
