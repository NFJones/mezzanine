//! Async Runtime Client implementation.
//!
//! This module owns the async runtime client boundary for Mezzanine. It keeps related
//! state transitions and helper routines localized so neighboring modules
//! interact through typed APIs instead of duplicating subsystem details.

#[cfg(test)]
use super::AsyncRuntimeService;
use super::AsyncRuntimeServiceExit;
use super::{
    AgentCompactionEvent, AgentProviderEvent, AgentRememberEvent, AgentTurnLedger, AgentTurnRunner,
    AsyncAgentProviderPollReport, AsyncAgentProviderServiceConfig, AsyncAttachedTerminalIo,
    AsyncAttachedTerminalLoopRequest, AsyncAttachedTerminalResolvedLoopRequest,
    AsyncRuntimeSessionHandle, AsyncTerminalIoFuture, AsyncTerminalOutputWriteReport,
    AttachedTerminalClientLoopReport, AttachedTerminalFdReadiness, AttachedTerminalFdRole,
    AttachedTerminalOutputModes, ClientId, ClientStatusLine, ClientViewRole,
    DEFAULT_ASYNC_ATTACHED_TERMINAL_POLL_TIMEOUT,
    DEFAULT_ATTACHED_TERMINAL_OUTPUT_WRITE_LIMIT_BYTES, MezError, MouseAction, Result,
    RuntimeAgentCompactionDispatch, RuntimeAgentProviderDispatch,
    RuntimeAgentProviderDispatchProvider, RuntimeAgentRememberDispatch,
    RuntimeApprovedExternalActionDispatch, RuntimeApprovedExternalActionOutcome, RuntimeEvent,
    RuntimeEventBatch, RuntimeLifecycleState, RuntimeNativeShellDispatch,
    RuntimeNativeShellOutcome, RuntimeSideEffect, Size, TerminalClientLoopAction,
    empty_attached_terminal_loop_report, is_terminal_runtime_lifecycle_state,
    merge_attached_terminal_loop_report, run_async_attached_terminal_client_loop_with_snapshot,
    sleep,
};
use crate::error::MezErrorKind;
use crate::host::async_runtime::RenderInvalidationReason;
use crate::host::terminal::TerminalFdInterest;
use crate::integrations::agent::provider::{AsyncModelProvider, provider_error_retry_class};
use crate::integrations::http::ReqwestProviderHttpTransport;
use crate::runtime::runtime_execute_auto_sizing_with_async_provider;
use mez_agent::AgentTurnRecord;
use mez_agent::{
    AgentTurnExecution, AgentTurnState, ModelProfile, ModelRequest, ModelResponse,
    ProviderErrorRetryClass,
};
use mez_core::ids::AgentId;
use mez_terminal::TerminalStyleSpan;
use tokio::sync::watch;
use tokio::task::JoinSet;

mod provider_service;
mod saved_fork_retirement;
mod terminal_service;

#[cfg(test)]
pub(super) use provider_service::{
    join_budget_shell_for_fixture, monitor_budget_dispatch_for_fixture, queue_independent_title,
    settle_independent_title_in_fixture,
};

pub(super) use provider_service::run_async_agent_command_service_owned;
pub(super) use provider_service::{
    AgentProviderServiceRetirement, run_async_agent_provider_service_owned,
};
pub(super) use saved_fork_retirement::SavedForkServiceRetirement;

#[cfg(test)]
pub(in crate::host::async_runtime) use provider_service::classify_provider_monitor_liveness;
#[cfg(test)]
pub(crate) use provider_service::execute_approved_external_action;
#[cfg(test)]
pub(crate) use provider_service::join_ordinary_external_worker_for_tests;
#[cfg(all(test, target_os = "linux"))]
pub(crate) use provider_service::prepare_audited_sibling;
#[cfg(test)]
pub(crate) use provider_service::reap_ordinary_external_worker_for_tests;
#[cfg(test)]
pub(super) use provider_service::run_agent_presentation_resize_worker;
#[cfg(test)]
pub use provider_service::run_async_agent_command_service;
#[cfg(test)]
pub use provider_service::run_async_agent_provider_service;
pub(crate) use terminal_service::attached_terminal_client_service_exit;
#[cfg(test)]
pub use terminal_service::build_async_attached_terminal_client_service;
pub use terminal_service::{
    AsyncAttachedTerminalClientServiceConfig, run_async_attached_terminal_client_service,
};
