//! Bounded MCP HTTP and stdio exchange.
//!
//! This crate owns subprocess stdio framing, bounded protocol reads, the
//! streamable-HTTP request/response exchange, and the protocol-level discovery
//! composition over `mez_agent::mcp` records. It carries no credential store,
//! no OAuth flow, no admission policy, no launch authority and no live
//! connection supervision: callers decide what may launch and how it is
//! supervised.

pub mod error;
pub mod stdio;
pub mod streamable_http;

pub use error::{McpTransportError, McpTransportErrorKind, Result};

/// Returns the current unix time in seconds for transport annotations.
pub fn current_mcp_unix_seconds() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs())
}
