//! Runtime agent MCP discovery action helpers.
//!
//! This module executes the fixed read-only `mcp_server_search` and
//! `mcp_server_get` MAAP actions against the live registry. It returns only
//! safe server metadata and never starts a transport or grants tool authority.
//! Exact configured identity is sufficient for passive lookup: prior search,
//! descriptive prose and transport readiness are not authorization gates.
//! Only a complete available retrieval can subsequently become manifest evidence;
//! the separate call executor still validates live schemas and permissions.

use super::{
    ActionResult, ActionStatus, AgentAction, AgentActionPayload, AgentTurnExecution,
    AgentTurnRecord, MezError, Result, RuntimeSessionService, runtime_agent_action_summary,
    runtime_agent_turn_state_from_action_results, runtime_mezzanine_error_code,
};

impl RuntimeSessionService {
    /// Passive fixture lookup through the real fixed-action executor. Returning
    /// metadata does not itself install a manifest or authorize any tool call.
    #[cfg(test)]
    pub(crate) fn mcp_metadata_result_for_tests(
        &self,
        turn_id: &str,
        server: &str,
    ) -> Result<ActionResult> {
        let turn = self
            .agent_turn_ledger()
            .turn(turn_id)
            .ok_or_else(|| MezError::invalid_state("fixture metadata owner unavailable"))?;
        self.execute_mcp_discovery_action(
            turn,
            &AgentAction {
                id: "budget-fixture-get".into(),
                payload: AgentActionPayload::McpServerGet {
                    server: server.into(),
                },
            },
        )
    }

    /// Acceptance-only metadata refresh and original-result observation. The
    /// refresh uses the same registry adoption operation as native discovery;
    /// it never creates a transport, approval, result, or budget grant. Returns
    /// only transport presence and exact-action schema-failure presence, not
    /// private execution/context payloads.
    #[cfg(test)]
    pub(crate) fn budget_mcp_schema_probe_for_tests(
        &mut self,
        turn: &str,
        action: &str,
        server: &str,
        refresh: bool,
    ) -> Result<(bool, bool)> {
        if refresh {
            let mut tools = self
                .mcp_registry()
                .list_servers()
                .into_iter()
                .find(|state| state.configured.id == server)
                .ok_or_else(|| MezError::invalid_state("fixture MCP server unavailable"))?
                .tools
                .clone();
            let tool = tools
                .iter_mut()
                .find(|tool| tool.name == "echo")
                .ok_or_else(|| MezError::invalid_state("fixture MCP tool unavailable"))?;
            let mut schema: serde_json::Value = serde_json::from_str(&tool.input_schema_json)
                .map_err(|error| MezError::invalid_state(error.to_string()))?;
            schema["properties"]["message"]["minLength"] = serde_json::json!(1);
            tool.input_schema_json = schema.to_string();
            self.mcp_registry_mut().mark_available(server, tools, 2)?;
        }
        let header = format!("[action_result {action} mcp_call failed]");
        let has_schema_failure = |content: &str| {
            content.contains(&header) && content.contains("error: mcp_schema_changed")
        };
        let schema_failure = self
            .retained_completion_execution_for_tests(turn)
            .and_then(|execution| {
                execution
                    .action_results
                    .iter()
                    .find(|result| result.action_id == action)
            })
            .map(mez_agent::action_result_context_content)
            .is_some_and(|content| has_schema_failure(&content))
            || self.agent_turn_contexts().get(turn).is_some_and(|context| {
                context
                    .blocks()
                    .iter()
                    .any(|block| has_schema_failure(&block.content))
            });
        Ok((
            self.integration
                .mcp_transports_mut()
                .transports
                .contains_key(server),
            schema_failure,
        ))
    }

    /// Executes pending fixed MCP discovery actions for one running turn.
    pub(crate) fn execute_running_mcp_discovery_actions_for_turn(
        &mut self,
        turn: &AgentTurnRecord,
        execution: &mut AgentTurnExecution,
    ) -> Result<usize> {
        // This reads the local catalog only. Keep its original slot from
        // being stranded behind an independent search approval.
        if !Self::local_discovery_phase_is_eligible(execution) {
            return Ok(0);
        }
        let Some(batch) = execution.response.action_batch.clone() else {
            return Ok(0);
        };
        let mut executed = 0usize;
        for index in 0..execution.action_results.len() {
            if execution.action_results[index].status != ActionStatus::Running
                || !matches!(
                    execution.action_results[index].action_type,
                    "mcp_server_search" | "mcp_server_get"
                )
            {
                continue;
            }
            let action = batch
                .actions
                .iter()
                .find(|action| action.id == execution.action_results[index].action_id)
                .cloned()
                .ok_or_else(|| {
                    MezError::invalid_state("running MCP discovery result does not match an action")
                })?;
            if !self.queue_ordered_provider_header(&turn.pane_id, execution, &action)? {
                self.append_agent_status_text_to_terminal_buffer(
                    &turn.pane_id,
                    &format!(
                        "agent: {}",
                        runtime_agent_action_summary(&action)
                            .unwrap_or_else(|| "MCP server discovery".to_string())
                    ),
                )?;
            }
            execution.action_results[index] = self.execute_mcp_discovery_action(turn, &action)?;
            self.flush_ordered_provider_headers(&turn.pane_id, execution)?;
            executed = executed.saturating_add(1);
        }
        execution.terminal_state = runtime_agent_turn_state_from_action_results(
            &execution.action_results,
            execution.final_turn,
        );
        Ok(executed)
    }

    /// Projects one fixed MCP discovery action into a settled safe result.
    pub(super) fn execute_mcp_discovery_action(
        &self,
        turn: &AgentTurnRecord,
        action: &AgentAction,
    ) -> Result<ActionResult> {
        match &action.payload {
            AgentActionPayload::McpServerSearch { query, limit } => {
                let limit = limit.unwrap_or(10) as usize;
                let servers = self.mcp_registry().search_agent_shell_servers(query, limit);
                let structured = serde_json::json!({
                    "query": query,
                    "servers": servers.iter().map(mcp_directory_record).collect::<Vec<_>>(),
                })
                .to_string();
                Ok(ActionResult::succeeded(
                    turn,
                    action,
                    vec![format!(
                        "MCP server search returned {} result(s)",
                        servers.len()
                    )],
                    Some(structured),
                ))
            }
            AgentActionPayload::McpServerGet { server } => {
                let summary = match self.mcp_registry().agent_shell_server_summary(server) {
                    Ok(summary) => summary,
                    Err(error) => {
                        let error = MezError::from(error);
                        return Ok(ActionResult::failed(
                            turn,
                            action,
                            ActionStatus::Failed,
                            runtime_mezzanine_error_code(error.kind()),
                            error.message().to_string(),
                        )?);
                    }
                };
                let diagnostic = self.mcp_registry().server_diagnostic(server)?;
                let structured = serde_json::json!({
                    "server": mcp_server_record(&summary, diagnostic),
                })
                .to_string();
                Ok(ActionResult::succeeded(
                    turn,
                    action,
                    vec![format!(
                        "MCP server metadata retrieved for {}",
                        summary.server_id
                    )],
                    Some(structured),
                ))
            }
            _ => Err(MezError::invalid_args(
                "MCP discovery execution requires an mcp_server_search or mcp_server_get action",
            )),
        }
    }
}

/// Serializes compact safe directory metadata for MCP server search results.
fn mcp_directory_record(server: &mez_agent::AgentShellMcpServerSummary) -> serde_json::Value {
    serde_json::json!({
        "server_id": server.server_id,
        "display_name": server.display_name,
        "purpose": server.purpose,
        "usage_instructions": server.usage_instructions,
        "state": server.state,
    })
}

/// Serializes safe metadata for one MCP server lookup result.
fn mcp_server_record(
    server: &mez_agent::AgentShellMcpServerSummary,
    diagnostic: mez_agent::McpServerDiagnostic,
) -> serde_json::Value {
    serde_json::json!({
        "server_id": server.server_id,
        "display_name": server.display_name,
        "purpose": server.purpose,
        "usage_instructions": server.usage_instructions,
        "state": server.state,
        "status": server.status,
        "enabled": server.enabled,
        "retryable": server.retryable,
        "reason": (diagnostic != mez_agent::McpServerDiagnostic::Available).then(|| diagnostic.reason()),
        "recovery": diagnostic.recovery(),
        "tools": server.tools.iter().map(|tool| serde_json::json!({
            "name": tool.name,
            "state": tool.state,
            "description": tool.description,
            "input_schema": serde_json::from_str::<serde_json::Value>(&tool.input_schema_json)
                .unwrap_or(serde_json::Value::Null),
        })).collect::<Vec<_>>(),
    })
}
