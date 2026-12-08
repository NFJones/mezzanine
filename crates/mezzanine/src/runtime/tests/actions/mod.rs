//! Runtime actions test modules.

use super::*;
use mez_agent::outcome::runtime_unrecovered_failure_output_lines;

mod completion_owner;
mod config;
mod config_steps;
mod deferred_logs;
mod failure_recovery;
mod issues;
mod mcp;
pub(in crate::runtime) mod mcp_cancellation;
mod mcp_directory;
mod memory;
mod messaging;
mod native_integrations;
mod native_lifecycle;
mod network;
mod ordered_barrier_drain;
mod patch;
mod shell;
mod shell_protocol;
