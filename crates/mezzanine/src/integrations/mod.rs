//! Concrete agent, hook, macro, MCP, and skill integrations.
//!
//! This boundary owns product transports, subprocesses, credentials, embedded
//! assets, and filesystem discovery over lower provider-independent contracts.

pub(crate) mod agent;
pub(crate) mod bootstrap;
pub(crate) mod copilot_paired_hook;
pub(crate) mod copilot_topology;
pub(crate) mod cursor_topology;
pub(crate) mod harness_pairing;
pub(crate) mod harness_policy;
pub(crate) mod hooks;
pub(crate) mod http;
pub(crate) mod macros;
pub(crate) mod mcp;
pub(crate) mod shared_workflow_documents;
pub(crate) mod skills;
