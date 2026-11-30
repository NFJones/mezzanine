//! Product MCP transport, configuration, credential, and audit adapters.
//!
//! Canonical protocol records, registry transitions, tool-call planning, and
//! prompt projection live in `mez_agent::mcp`. Root retains concrete stdio and
//! HTTP exchange, environment/credential resolution, persisted configuration
//! commands, runtime transport ownership, and audit emission.

use std::time::Duration;

use crate::error::{MezError, Result};

/// One deadline shared by every `tools/list` page in an MCP discovery.
pub(crate) struct McpToolDiscoveryDeadline {
    deadline: tokio::time::Instant,
    timeout_ms: u64,
}

impl McpToolDiscoveryDeadline {
    /// Starts an aggregate discovery deadline from the current Tokio clock.
    pub(crate) fn new(timeout_ms: u64) -> Self {
        Self {
            deadline: tokio::time::Instant::now() + Duration::from_millis(timeout_ms),
            timeout_ms,
        }
    }

    /// Returns the remaining per-operation timeout without extending the deadline.
    pub(crate) fn remaining_timeout_ms(&self, server_id: &str) -> Result<u64> {
        let remaining = self
            .deadline
            .checked_duration_since(tokio::time::Instant::now())
            .ok_or_else(|| {
                MezError::invalid_state(format!(
                    "MCP server `{server_id}` exceeded the aggregate tools/list discovery deadline of {} ms",
                    self.timeout_ms
                ))
            })?;
        let remaining_ms = remaining.as_millis().div_ceil(1).max(1);
        Ok(u64::try_from(remaining_ms).unwrap_or(u64::MAX))
    }
}

/// Exposes the audit module boundary.
///
/// The nested module keeps its implementation details isolated while this
/// declaration makes the boundary available to the crate.
#[cfg(test)]
mod audit;
/// Exposes the config commands module boundary.
///
/// The nested module keeps its implementation details isolated while this
/// declaration makes the boundary available to the crate.
mod config_commands;
/// Exposes the stdio module boundary.
///
/// The nested module keeps its implementation details isolated while this
/// declaration makes the boundary available to the crate.
mod discovery;
pub use mez_mcp_transport::stdio;
/// Exposes the streamable http module boundary.
///
/// The nested module keeps its implementation details isolated while this
/// declaration makes the boundary available to the crate.
pub use mez_mcp_transport::streamable_http;

#[cfg(test)]
pub use audit::{
    McpToolAuditCallContext, call_stdio_mcp_tool_with_audit,
    call_streamable_http_mcp_tool_with_audit,
};

pub use config_commands::{
    McpConfigCommand, McpConfigTransport, mcp_config_command_report, mcp_config_setting_from_user,
    persist_mcp_config_command,
};
/// Combines one primary MCP discovery failure with retirement uncertainty.
pub(crate) fn combine_mcp_discovery_retirement_error(
    primary: MezError,
    retirement: MezError,
) -> MezError {
    MezError::new(
        primary.kind(),
        format!(
            "{}; transport retirement also reported cleanup uncertainty: {}",
            primary.message(),
            retirement.message()
        ),
    )
}
pub use discovery::discover_streamable_http_mcp_server_with_auth_token;
#[cfg(test)]
pub use discovery::{
    call_streamable_http_mcp_tool, discover_streamable_http_mcp_server_into_registry,
    initialize_streamable_http_mcp_server,
};
#[cfg(test)]
pub use discovery::{discover_stdio_mcp_server, discover_stdio_mcp_server_into_registry};
pub use stdio::{McpStdioConnection, spawn_stdio_mcp_connection};
pub use streamable_http::execute_streamable_http_exchange;

#[cfg(test)]
use stdio::read_bounded_protocol_line;

/// Exposes the tests module boundary.
///
/// The nested module keeps its implementation details isolated while this
/// declaration makes the boundary available to the crate.
#[cfg(test)]
mod tests;
