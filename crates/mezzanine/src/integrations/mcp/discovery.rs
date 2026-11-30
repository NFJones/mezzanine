//! MCP discovery composition over the transport leaf.
//!
//! Registry mutation, availability marking and session blacklisting are product
//! policy. The bounded wire mechanics they drive live in the transport leaf.

#![allow(dead_code)] // reached through cfg(test) re-exports only

use super::combine_mcp_discovery_retirement_error;
use super::streamable_http::execute_streamable_http_exchange;
use crate::error::{MezError, Result};
use mez_agent::mcp::{
    McpInitializeResponse, McpRegistry, McpStartupPlan, McpStdioDiscovery,
    McpStreamableHttpDiscovery, McpToolCallPlan, McpToolCallResponse, McpToolDiscoveryBudget,
    McpToolListPagination, build_mcp_initialized_notification, mcp_tools_call_operation,
    mcp_tools_list_operation,
};
use mez_mcp_transport::stdio::{
    discover_stdio_mcp_server_with_connection, spawn_stdio_mcp_connection,
};
use mez_mcp_transport::streamable_http::initialize_streamable_http_mcp_server_with_auth_token;
use std::collections::BTreeMap;
use std::time::Duration;

pub async fn discover_stdio_mcp_server(
    plan: &McpStartupPlan,
    environment: &BTreeMap<String, String>,
    client_name: &str,
    client_version: &str,
) -> Result<McpStdioDiscovery> {
    let mut connection = spawn_stdio_mcp_connection(plan, environment)
        .await
        .map_err(MezError::from)?;
    let discovery = discover_stdio_mcp_server_with_connection(
        &mut connection,
        plan,
        client_name,
        client_version,
    )
    .await
    .map_err(MezError::from);
    match (discovery, connection.retire().await.map_err(MezError::from)) {
        (Ok(discovery), Ok(())) => Ok(discovery),
        (Ok(_), Err(retirement_error)) => Err(retirement_error),
        (Err(error), Ok(())) => Err(error),
        (Err(error), Err(retirement_error)) => Err(combine_mcp_discovery_retirement_error(
            error,
            retirement_error,
        )),
    }
}

/// Runs the discover stdio mcp server into registry operation for this subsystem.
///
/// The function keeps parsing, state changes, and error propagation in
/// the owning module so callers receive typed results instead of relying
/// on duplicated control-flow logic.
pub async fn discover_stdio_mcp_server_into_registry(
    registry: &mut McpRegistry,
    server_id: &str,
    environment: &BTreeMap<String, String>,
    client_name: &str,
    client_version: &str,
) -> Result<McpStdioDiscovery> {
    let checked_at = mez_mcp_transport::current_mcp_unix_seconds();
    let plan = registry.startup_plan(server_id, environment, checked_at)?;
    match discover_stdio_mcp_server(&plan, environment, client_name, client_version).await {
        Ok(discovery) => {
            registry.mark_available_from_discovery(
                server_id,
                discovery.tools.clone(),
                discovery.initialize.instructions.as_deref(),
                checked_at,
            )?;
            Ok(discovery)
        }
        Err(error) => {
            let reason = error.message().to_string();
            let _ = registry.blacklist_for_session(server_id, reason, checked_at);
            Err(error)
        }
    }
}

/// Runs the initialize streamable http mcp server operation for this subsystem.
///
/// The function keeps parsing, state changes, and error propagation in
/// the owning module so callers receive typed results instead of relying
/// on duplicated control-flow logic.
pub async fn initialize_streamable_http_mcp_server(
    plan: &McpStartupPlan,
    environment: &BTreeMap<String, String>,
    client_name: &str,
    client_version: &str,
) -> Result<(McpInitializeResponse, Option<String>)> {
    initialize_streamable_http_mcp_server_with_auth_token(
        plan,
        environment,
        client_name,
        client_version,
        None,
    )
    .await
    .map_err(MezError::from)
}

/// Runs the discover streamable http mcp server operation for this subsystem.
///
/// The function keeps parsing, state changes, and error propagation in
/// the owning module so callers receive typed results instead of relying
/// on duplicated control-flow logic.
pub async fn discover_streamable_http_mcp_server(
    plan: &McpStartupPlan,
    environment: &BTreeMap<String, String>,
    client_name: &str,
    client_version: &str,
) -> Result<McpStreamableHttpDiscovery> {
    discover_streamable_http_mcp_server_with_auth_token(
        plan,
        environment,
        client_name,
        client_version,
        None,
    )
    .await
}

/// Runs the discover streamable http mcp server with auth token operation for this subsystem.
///
/// The function keeps parsing, state changes, and error propagation in
/// the owning module so callers receive typed results instead of relying
/// on duplicated control-flow logic.
pub async fn discover_streamable_http_mcp_server_with_auth_token(
    plan: &McpStartupPlan,
    environment: &BTreeMap<String, String>,
    client_name: &str,
    client_version: &str,
    oauth_bearer_token: Option<&str>,
) -> Result<McpStreamableHttpDiscovery> {
    let (initialize, mut session_id) = initialize_streamable_http_mcp_server_with_auth_token(
        plan,
        environment,
        client_name,
        client_version,
        oauth_bearer_token,
    )
    .await?;
    let notification = build_mcp_initialized_notification();
    let initialized = execute_streamable_http_exchange(
        plan,
        environment,
        &notification,
        None,
        plan.timeout_ms,
        session_id.as_deref(),
        oauth_bearer_token,
    )
    .await?;
    if initialized.session_id.is_some() {
        session_id = initialized.session_id;
    }

    let mut tools = Vec::new();
    if initialize.supports_tools {
        tools = tokio::time::timeout(Duration::from_millis(plan.timeout_ms), async {
            let mut tools = Vec::new();
            let mut cursor = None;
            let mut request_id = 2;
            let mut pagination = McpToolListPagination::default();
            let mut budget = McpToolDiscoveryBudget::default();
            loop {
                let operation =
                    mcp_tools_list_operation(request_id, cursor.as_deref(), plan.timeout_ms);
                let response = execute_streamable_http_exchange(
                    plan,
                    environment,
                    operation.request_body(),
                    Some(operation.request_id()),
                    operation.timeout_ms(),
                    session_id.as_deref(),
                    oauth_bearer_token,
                )
                .await?;
                if response.session_id.is_some() {
                    session_id = response.session_id.clone();
                }
                let listed = operation.parse_response(&response.protocol_body)?;
                budget.accept_page(&plan.server_id, response.body_bytes, &listed.tools)?;
                tools.extend(listed.tools);
                let Some(next_cursor) = pagination.advance(&plan.server_id, listed.next_cursor)?
                else {
                    break;
                };
                cursor = Some(next_cursor);
                request_id += 1;
            }
            Ok::<_, MezError>(tools)
        })
        .await
        .map_err(|_| {
            MezError::invalid_state(format!(
                "MCP server `{}` exceeded the aggregate tools/list deadline of {} ms",
                plan.server_id, plan.timeout_ms
            ))
        })??;
    }

    Ok(McpStreamableHttpDiscovery {
        initialize,
        tools,
        session_id,
    })
}

/// Runs the discover streamable http mcp server into registry operation for this subsystem.
///
/// The function keeps parsing, state changes, and error propagation in
/// the owning module so callers receive typed results instead of relying
/// on duplicated control-flow logic.
pub async fn discover_streamable_http_mcp_server_into_registry(
    registry: &mut McpRegistry,
    server_id: &str,
    environment: &BTreeMap<String, String>,
    client_name: &str,
    client_version: &str,
) -> Result<McpStreamableHttpDiscovery> {
    let checked_at = mez_mcp_transport::current_mcp_unix_seconds();
    let plan = registry.startup_plan(server_id, environment, checked_at)?;
    match discover_streamable_http_mcp_server(&plan, environment, client_name, client_version).await
    {
        Ok(discovery) => {
            registry.mark_available_from_discovery(
                server_id,
                discovery.tools.clone(),
                discovery.initialize.instructions.as_deref(),
                checked_at,
            )?;
            Ok(discovery)
        }
        Err(error) => {
            let reason = error.message().to_string();
            let _ = registry.blacklist_for_session(server_id, reason, checked_at);
            Err(error)
        }
    }
}

/// Runs the call streamable http mcp tool operation for this subsystem.
///
/// The function keeps parsing, state changes, and error propagation in
/// the owning module so callers receive typed results instead of relying
/// on duplicated control-flow logic.
pub async fn call_streamable_http_mcp_tool(
    plan: &McpStartupPlan,
    environment: &BTreeMap<String, String>,
    tool_call: &McpToolCallPlan,
    request_id: u64,
    session_id: Option<&str>,
) -> Result<McpToolCallResponse> {
    let operation = mcp_tools_call_operation(request_id, tool_call)?;
    let response = execute_streamable_http_exchange(
        plan,
        environment,
        operation.request_body(),
        Some(operation.request_id()),
        operation.timeout_ms(),
        session_id,
        None,
    )
    .await?;
    Ok(operation.parse_response(&response.protocol_body)?)
}
