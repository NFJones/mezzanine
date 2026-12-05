//! Runtime MCP server option readers.
//!
//! This module owns `mcp_servers` materialization from effective runtime
//! configuration, including server transport, approval, timeout, and external
//! capability settings. Keeping MCP parsing here separates integration policy
//! from provider, hook, permission, and general JSON helper domains.

use std::collections::BTreeMap;

use mez_agent::mcp::{McpApprovalSetting, McpExternalCapability, McpServerConfig};
use serde_json::Value;

use crate::error::{MezError, Result};
use mez_agent::mcp::McpRegistry;

use super::{
    runtime_json_bool, runtime_json_object, runtime_json_string, runtime_json_string_array,
    runtime_json_string_map, runtime_json_u64,
};

#[derive(Clone, Copy)]
pub(in crate::runtime) enum McpTransportFailure {
    Arguments,
    HttpArguments,
    MissingCommand,
    Timeout(McpTimeout),
}

#[derive(Clone, Copy)]
pub(in crate::runtime) enum McpTimeout {
    Startup,
    Tool,
}

impl McpTimeout {
    fn millis(self, server: &serde_json::Map<String, Value>) -> Option<u64> {
        let (millis, seconds) = match self {
            Self::Startup => ("startup_timeout_ms", "startup_timeout_sec"),
            Self::Tool => ("tool_timeout_ms", "tool_timeout_sec"),
        };
        runtime_json_u64(server.get(millis)).or_else(|| {
            runtime_json_u64(server.get(seconds)).map(|value| value.saturating_mul(1000))
        })
    }
}

enum McpTransportOptions<'a> {
    Http(&'a str),
    Stdio(&'a str, Vec<String>),
}

fn parse_mcp_transport<'a>(
    id: &str,
    server: &'a serde_json::Map<String, Value>,
) -> std::result::Result<McpTransportOptions<'a>, (McpTransportFailure, MezError)> {
    let args = runtime_json_string_array(server.get("args"))
        .map_err(|error| (McpTransportFailure::Arguments, error))?
        .unwrap_or_default();
    if let Some(url) = runtime_json_string(server.get("url")) {
        return if args.is_empty() {
            Ok(McpTransportOptions::Http(url))
        } else {
            Err((
                McpTransportFailure::HttpArguments,
                MezError::config(format!(
                    "mcp_servers.{id}.args is only valid for stdio transport"
                )),
            ))
        };
    }
    let command = runtime_json_string(server.get("command")).ok_or_else(|| {
        (
            McpTransportFailure::MissingCommand,
            MezError::config(format!(
                "mcp_servers.{id}.command is required for stdio transport"
            )),
        )
    })?;
    Ok(McpTransportOptions::Stdio(command, args))
}

/// Check transport selection and deadlines without opening a connection or installing a registry.
pub(in crate::runtime) fn runtime_validate_mcp_transport(
    root: &Value,
) -> std::result::Result<(), (&str, McpTransportFailure, Box<MezError>)> {
    if let Some(servers) = runtime_json_object(root, "mcp_servers") {
        for (id, server) in servers {
            if let Some(server) = server.as_object() {
                parse_mcp_transport(id, server)
                    .map_err(|(failure, error)| (id.as_str(), failure, Box::new(error)))?;
                for timeout in [McpTimeout::Startup, McpTimeout::Tool] {
                    if timeout.millis(server) == Some(0) {
                        return Err((
                            id.as_str(),
                            McpTransportFailure::Timeout(timeout),
                            Box::new(MezError::invalid_args(
                                "MCP startup and tool timeouts must be non-zero",
                            )),
                        ));
                    }
                }
            }
        }
    }
    Ok(())
}

impl McpTransportFailure {
    /// Only the failed input matters; unrelated server options cannot change its source.
    pub(in crate::runtime) fn is_inherited(
        self,
        id: &str,
        candidate: &Value,
        shared: &Value,
    ) -> bool {
        let Some(shared) = shared
            .get("mcp_servers")
            .and_then(|servers| servers.get(id))
            .and_then(Value::as_object)
        else {
            return false;
        };
        let same_args = || {
            candidate
                .get("mcp_servers")
                .and_then(|servers| servers.get(id))
                .and_then(|server| server.get("args"))
                == shared.get("args")
        };
        match self {
            Self::Arguments => same_args(),
            Self::HttpArguments => runtime_json_string(shared.get("url")).is_some() && same_args(),
            Self::MissingCommand => {
                runtime_json_string(shared.get("url")).is_none()
                    && runtime_json_string(shared.get("command")).is_none()
            }
            Self::Timeout(timeout) => timeout.millis(shared) == Some(0),
        }
    }
}

/// Runs the runtime mcp registry from config operation for this subsystem.
///
/// The function keeps parsing, state changes, and error propagation in
/// the owning module so callers receive typed results instead of relying
/// on duplicated control-flow logic.
pub(crate) fn runtime_mcp_registry_from_config(root: &Value) -> Result<McpRegistry> {
    let mut registry = McpRegistry::default();
    let Some(servers) = runtime_json_object(root, "mcp_servers") else {
        return Ok(registry);
    };
    for (server_id, value) in servers {
        let Some(server) = value.as_object() else {
            return Err(MezError::config(format!(
                "mcp_servers.{server_id} must be an object"
            )));
        };
        let name = runtime_json_string(server.get("name")).unwrap_or(server_id);
        let mut config = match parse_mcp_transport(server_id, server).map_err(|(_, error)| error)? {
            McpTransportOptions::Http(url) => {
                McpServerConfig::streamable_http(server_id, name, url)
            }
            McpTransportOptions::Stdio(command, args) => {
                McpServerConfig::stdio(server_id, name, command, args)
            }
        };
        if let Some(enabled) = runtime_json_bool(server.get("enabled")) {
            config.enabled = enabled;
        }
        config.env = runtime_json_string_map(server.get("env"))?.unwrap_or_default();
        config.env_vars = runtime_json_string_array(server.get("env_vars"))?.unwrap_or_default();
        config.cwd = runtime_json_string(server.get("cwd")).map(ToOwned::to_owned);
        config.http_headers =
            runtime_json_string_map(server.get("http_headers"))?.unwrap_or_default();
        config.bearer_token_env =
            runtime_json_string(server.get("bearer_token_env")).map(ToOwned::to_owned);
        config.enabled_tools =
            runtime_json_string_array(server.get("enabled_tools"))?.unwrap_or_default();
        config.disabled_tools =
            runtime_json_string_array(server.get("disabled_tools"))?.unwrap_or_default();
        if let Some(timeout) = McpTimeout::Startup.millis(server) {
            config.startup_timeout_ms = timeout;
        }
        if let Some(timeout) = McpTimeout::Tool.millis(server) {
            config.tool_timeout_ms = timeout;
        }
        if let Some(approval) = runtime_json_string(server.get("approval")) {
            config.approval = runtime_mcp_approval_setting(approval)?;
        }
        if let Some(approvals) = server.get("tool_approvals") {
            config.tool_approvals = runtime_mcp_tool_approvals(approvals)?;
        }
        if let Some(external) = server.get("external_capability") {
            config.external_capability = runtime_mcp_external_capability(external)?;
        }
        registry.add_server(config)?;
    }
    Ok(registry)
}

/// Parses the MCP approval policy setting used by a server or individual tool.
fn runtime_mcp_approval_setting(value: &str) -> Result<McpApprovalSetting> {
    match value {
        "inherit" => Ok(McpApprovalSetting::Inherit),
        "prompt" => Ok(McpApprovalSetting::Prompt),
        "allow" => Ok(McpApprovalSetting::Allow),
        "deny" | "forbid" => Ok(McpApprovalSetting::Deny),
        _ => Err(MezError::config("unsupported MCP approval setting")),
    }
}

/// Parses per-tool MCP approval overrides from a server configuration object.
fn runtime_mcp_tool_approvals(value: &Value) -> Result<BTreeMap<String, McpApprovalSetting>> {
    let object = value
        .as_object()
        .ok_or_else(|| MezError::config("mcp tool_approvals must be a map"))?;
    let mut approvals = BTreeMap::new();
    for (tool, approval) in object {
        let Some(value) = approval.as_str() else {
            return Err(MezError::config("mcp tool approvals must be strings"));
        };
        approvals.insert(tool.clone(), runtime_mcp_approval_setting(value)?);
    }
    Ok(approvals)
}

/// Parses the external-capability classification used for MCP capability routing.
fn runtime_mcp_external_capability(value: &Value) -> Result<McpExternalCapability> {
    let object = value
        .as_object()
        .ok_or_else(|| MezError::config("mcp external_capability must be a map"))?;
    Ok(McpExternalCapability {
        mutates_filesystem_outside_shell: runtime_json_bool(
            object.get("mutates_filesystem_outside_shell"),
        )
        .unwrap_or(false),
        executes_processes_outside_shell: runtime_json_bool(
            object.get("executes_processes_outside_shell"),
        )
        .unwrap_or(false),
        accesses_credentials_outside_shell: runtime_json_bool(
            object.get("accesses_credentials_outside_shell"),
        )
        .unwrap_or(false),
        purpose: runtime_json_string(object.get("purpose"))
            .unwrap_or_default()
            .to_string(),
        usage_instructions: runtime_json_string(object.get("usage_instructions"))
            .unwrap_or_default()
            .to_string(),
    })
}
