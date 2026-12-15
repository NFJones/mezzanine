//! Tokio orchestration for the runtime session service.
//!
//! The runtime session service is intentionally synchronous: it owns session
//! state, terminal screens, process metadata, message state, and control
//! idempotency in one place. This module adds an asynchronous command boundary
//! around that owner so future socket tasks, timer tasks, and terminal fd tasks
//! can run concurrently while all session mutations remain serialized through a
//! single actor.

use mez_mux::presentation::{
    AttachedTerminalOutputModes, ClientStatusLine, ClientViewRole, RenderedClientView,
};
use std::collections::{HashMap, HashSet, VecDeque};
use std::future::Future;
use std::os::fd::AsRawFd;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures_util::StreamExt;
use tokio::io::AsyncWriteExt;
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::{Notify, OwnedSemaphorePermit, Semaphore, mpsc, oneshot, watch};
use tokio::task::{Id as TokioTaskId, JoinError, JoinSet};
use tokio::time::sleep;
use tokio_util::codec::Framed;

use crate::control::{AuthenticatedPeer, ControlConnectionState, encode_control_body};
use crate::error::{MezError, Result};
use crate::host::terminal::{
    AttachedTerminalClientLoopConfig, AttachedTerminalClientLoopReport,
    AttachedTerminalClientStepPlan, AttachedTerminalFdReadiness, AttachedTerminalFdRole,
    MouseAction, TerminalClientLoopAction, TerminalClientLoopConfig,
    plan_attached_terminal_client_step_with_host_paste_buffer,
};
use crate::integrations::agent::actions::AgentTurnRunner;
#[cfg(test)]
use crate::protocol::event::EventAudience;
use crate::protocol::event::encode_event_notification;
use crate::protocol::framing::{ProtocolFrameCodec, encode_frame};
#[cfg(test)]
use crate::runtime::authorize_unix_peer_raw_fd;
use crate::runtime::{
    AttachedClientStepApplication, RuntimeAgentCompactionDispatch, RuntimeAgentProviderDispatch,
    RuntimeAgentProviderDispatchProvider, RuntimeAgentProviderTask, RuntimeAgentRememberDispatch,
    RuntimeAgentSessionTitleDispatch, RuntimeApprovedExternalActionDispatch,
    RuntimeApprovedExternalActionOutcome, RuntimeEventWakeup, RuntimeLifecycleState,
    RuntimeNativeShellDispatch, RuntimeNativeShellOutcome, RuntimeProviderInfoRefreshOutcome,
    RuntimeSessionService, RuntimeSnapshotControlAsyncOutcome, RuntimeSnapshotControlAsyncWork,
    RuntimeSnapshotControlAsyncWorkKind, authenticated_unix_peer_uid, current_effective_uid,
};
use mez_agent::AgentTurnLedger;
#[cfg(test)]
use mez_agent::messaging::DeliveryCursor;
use mez_agent::messaging::{FanoutBatch, MessageConnection};
use mez_core::ids::{AgentId, ClientId};
use mez_mux::layout::Size;
use mez_mux::presentation::compose_client_presentation_with_styles;
use mez_mux::process::{PaneExitStatus, PaneProcess};
use mez_mux::session::ClientState;
use mez_terminal::TerminalStyleSpan;

// Production service assembly stays private; cross-boundary runtime tests use
// the same builder to retain real provider/writer supervision dependencies.
#[cfg(test)]
pub(crate) use provider::build_async_agent_provider_service;

/// Typed pane-certification state exposed only to async boundary tests.
///
/// The snapshot lets tests wait on runtime-owned lifecycle and identity state
/// instead of guessing how long bootstrap output and foreground observation
/// should take on a loaded host.
#[cfg(test)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct AsyncPaneCertificationSnapshot {
    /// Whether the exact pane is still present in the runtime layout.
    pub pane_present: bool,
    /// Whether the pane currently delegates input ownership to an agent shell.
    pub child_active: bool,
    /// Whether environment bootstrap still gates pane readiness.
    pub bootstrap_pending: bool,
    /// Current dependency-free loader phase, when explicit entry owns one.
    pub foreign_bootstrap_phase: Option<&'static str>,
    /// Whether parsed bootstrap evidence awaits a fresh worker observation.
    pub certification_pending: bool,
    /// Whether certified environment context has been published.
    pub environment_signature_present: bool,
    /// Whole-map transaction count observed before fixture lifecycle cleanup.
    pub running_shell_transactions: usize,
    /// Current semantic readiness state for the pane.
    pub readiness: mez_agent::PaneReadinessState,
    /// Latest stable certification rejection, when certification failed.
    pub certification_rejection: Option<&'static str>,
    /// Whether the current foreground group is a certified shell identity.
    pub foreground_certified_shell: Option<bool>,
    /// Current shell-interaction generation used to reject stale evidence.
    pub shell_interaction_generation: Option<u64>,
    /// Structured foreground-process evidence retained for timeout diagnosis.
    pub foreground_diagnostic: serde_json::Value,
}

/// Exposes the actor module boundary.
///
/// The nested module keeps its implementation details isolated while this
/// declaration makes the boundary available to the crate.
mod actor;

/// Reports whether one actor-origin error is transient side-effect capacity
/// pressure that did not consume any deferred work.
///
/// Supervised services may defer and retry this condition through their normal
/// wakeup ownership instead of failing the service and tearing down unrelated
/// panes. Failures carrying applied/consumed work are never retryable because a
/// retry cannot restore work the actor already drained.
pub(crate) fn error_is_retryable_side_effect_capacity(error: &crate::MezError) -> bool {
    actor::retryable_side_effect_capacity(error)
}
/// Exposes the actor types module boundary.
///
/// The nested module keeps its implementation details isolated while this
/// declaration makes the boundary available to the crate.
mod actor_types;
/// Exposes the client module boundary.
///
/// The nested module keeps its implementation details isolated while this
/// declaration makes the boundary available to the crate.
mod client;
/// Exposes the config module boundary.
///
/// The nested module keeps its implementation details isolated while this
/// declaration makes the boundary available to the crate.
mod config;
/// Exposes the daemon module boundary.
///
/// The nested module keeps its implementation details isolated while this
/// declaration makes the boundary available to the crate.
mod daemon;
/// Exposes the events module boundary.
///
/// The nested module keeps its implementation details isolated while this
/// declaration makes the boundary available to the crate.
mod events;
/// Original MMP storage custody with raw/ACK actor ownership; product activation pending.
#[allow(
    dead_code,
    reason = "durable MMP ingress integration continues under e048f9a8"
)]
pub(crate) mod mmp_custody;
/// Exposes the pane io module boundary.
///
/// The nested module keeps its implementation details isolated while this
/// declaration makes the boundary available to the crate.
mod pane_io;
/// Actual writer lifetime shared by supervised producer retirement.
mod persistence_retirement;
/// Exposes the provider module boundary.
///
/// The nested module keeps its implementation details isolated while this
/// declaration makes the boundary available to the crate.
mod provider;
/// Exposes the side effects module boundary.
///
/// The nested module keeps its implementation details isolated while this
/// declaration makes the boundary available to the crate.
mod side_effects;
/// Exposes the supervisor module boundary.
///
/// The nested module keeps its implementation details isolated while this
/// declaration makes the boundary available to the crate.
mod supervisor;
/// Exposes the terminal module boundary.
///
/// The nested module keeps its implementation details isolated while this
/// declaration makes the boundary available to the crate.
mod terminal;
/// Exposes the terminal io module boundary.
///
/// The nested module keeps its implementation details isolated while this
/// declaration makes the boundary available to the crate.
mod terminal_io;

pub use crate::runtime::{
    AgentCompactionEvent, AgentProviderEvent, AgentRememberEvent, AsyncHookEvent, ClientEvent,
    PaneEvent, PaneForegroundProcessObservation, PaneProcessEvent, PaneProcessInstance,
    PaneProcessIoEffect, PersistenceEvent, PersistenceTarget, PersistenceWriteMode, ProcessEvent,
    RenderInvalidationReason, RuntimeEvent, RuntimeEventBatch, RuntimeEventIngressReport,
    RuntimeSideEffect, RuntimeTimerKey, RuntimeTimerKind, RuntimeTransition, ShutdownEvent,
    TimerEvent,
};
#[cfg(test)]
pub use actor_types::serve_authenticated_async_runtime_control_connection_loop_with_snapshots;
pub(crate) use actor_types::submit_control_connection_disconnect_event;
#[cfg(test)]
pub use actor_types::{
    AsyncAttachedTerminalStepRequest, plan_and_apply_async_attached_terminal_client_step,
    plan_async_attached_terminal_client_step, serve_async_runtime_control_connection,
    serve_async_runtime_control_connection_loop, serve_async_runtime_control_listener,
    serve_async_runtime_message_connection, serve_async_runtime_message_connection_loop,
    serve_async_runtime_message_listener,
};
pub use actor_types::{
    AsyncIrohRenderSnapshot, AsyncRenderedClientFlush, AsyncRenderedClientFrame,
    AsyncTerminalClientConfigSnapshot, serve_async_runtime_control_listener_with_snapshots,
    serve_async_runtime_message_listener_concurrent,
    serve_authenticated_async_runtime_control_connection_loop_with_snapshots_hooks_and_cancellation,
};
pub(crate) use client::attached_terminal_client_service_exit;
#[cfg(test)]
pub use client::build_async_attached_terminal_client_service;
#[cfg(test)]
pub(crate) use client::execute_approved_external_action;
#[cfg(test)]
pub(crate) use client::join_ordinary_external_worker_for_tests;
#[cfg(all(test, target_os = "linux"))]
pub(crate) use client::prepare_audited_sibling;
#[cfg(test)]
pub(crate) use client::reap_ordinary_external_worker_for_tests;
#[cfg(test)]
pub use client::run_async_agent_command_service;
#[cfg(test)]
pub use client::run_async_agent_provider_service;
pub use client::{
    AsyncAttachedTerminalClientServiceConfig, run_async_attached_terminal_client_service,
};
pub(crate) use config::AsyncRuntimeRequestLane;
pub(crate) use config::ClientClipboardRouteLease;
pub(crate) use config::ControlConnectionCleanupLease;
pub(crate) use config::ShutdownEventAdmission;
pub use config::{
    AsyncAgentProviderPollReport, AsyncAgentProviderServiceConfig, AsyncControlInputResult,
    AsyncMessageFanout, AsyncMessageInputResult, AsyncRuntimeActorConfig, AsyncRuntimeActorExit,
    AsyncRuntimeActorMetrics, AsyncRuntimeControlConnectionConfig, AsyncRuntimeDaemonConfig,
    AsyncRuntimeDaemonListeners, AsyncRuntimeEventConnectionConfig, AsyncRuntimeLatencyPhase,
    AsyncRuntimeMessageConnectionConfig, AsyncRuntimeRequestFamily, AsyncRuntimeSessionActor,
    AsyncRuntimeSessionHandle, RuntimeHistogram,
};
#[cfg(test)]
pub use daemon::run_async_runtime_daemon;
pub use daemon::{build_async_runtime_daemon_services, build_async_runtime_session_services};
#[cfg(test)]
pub(crate) use events::serve_bound_async_runtime_event_connection;
pub use events::serve_bound_async_runtime_event_listener;
#[cfg(test)]
pub use events::{
    flush_async_runtime_event_wakeups_to_stream, serve_async_runtime_event_connection,
    serve_async_runtime_event_listener,
};
#[cfg(test)]
pub use pane_io::AsyncFakePaneProcessIo;
pub use pane_io::build_async_pane_process_supervisor_service;
#[cfg(test)]
pub(crate) use pane_io::drain_native_pane_retirement;
#[cfg(test)]
pub use pane_io::{
    AsyncPaneForegroundProcess, AsyncPaneIoSideEffectServiceConfig, AsyncPaneProcessDriver,
    AsyncPaneProcessDriverConfig, AsyncPaneProcessDriverServiceConfig, AsyncPaneProcessIo,
    AsyncPaneProcessServiceConfig, AsyncPaneProcessSupervisorServiceConfig, AsyncPtyPaneProcessIo,
    run_async_pane_io_side_effect_service, run_async_pane_process_driver_service,
    run_async_pane_process_service, run_async_pane_process_supervisor_service,
};
#[cfg(test)]
pub(crate) use pane_io::{AsyncPaneProcessWorkerOutcome, run_owned_pane_process_worker};
pub(crate) use pane_io::{
    NATIVE_PANE_RETIREMENT_TIMEOUT, advance_native_pane_retirement_for_attempt,
    drain_native_pane_retirement_for_attempt,
};
pub use side_effects::{
    AsyncClientOutputFlushServiceReport, AsyncRuntimeSideEffectServiceConfig,
    build_async_hook_side_effect_service, build_async_host_clipboard_side_effect_service,
    build_async_persistence_side_effect_service, build_async_runtime_timer_side_effect_service,
    build_async_status_pill_side_effect_service, run_async_client_output_flush_service,
};
#[cfg(test)]
pub(crate) use side_effects::{
    WithheldPersistenceAck, run_async_hook_worker_with_held_grant_for_tests,
    run_async_hook_worker_with_held_offer_for_tests, run_persistence_with_withheld_ack_for_tests,
};
#[cfg(test)]
pub use side_effects::{
    run_async_hook_side_effect_service, run_async_host_clipboard_side_effect_service,
    run_async_persistence_side_effect_service, run_async_render_side_effect_service,
    run_async_runtime_side_effect_service, run_async_runtime_timer_side_effect_service,
    run_async_status_pill_side_effect_service,
};
pub use supervisor::AsyncRuntimeSupervisionReport;
pub use supervisor::{
    AsyncRuntimeService, AsyncRuntimeServiceExit, DEFAULT_ASYNC_ATTACHED_TERMINAL_POLL_TIMEOUT,
    DEFAULT_ASYNC_CONTROL_MAX_CONTENT_LENGTH, DEFAULT_ASYNC_EVENT_LIMIT_PER_CONNECTION,
    DEFAULT_ASYNC_IDLE_CLEANUP_INTERVAL, DEFAULT_ASYNC_RUNTIME_COMMAND_BUFFER,
    supervise_async_runtime_services,
};
#[cfg(test)]
pub use supervisor::{AsyncRuntimeServiceReport, AsyncRuntimeServiceSupervisor};
pub use terminal::AsyncAttachedTerminalLoopRequest;
#[cfg(test)]
pub use terminal::run_async_attached_terminal_client_loop;
pub(in crate::host::async_runtime) use terminal::{
    AsyncAttachedTerminalResolvedLoopRequest, run_async_attached_terminal_client_loop_with_snapshot,
};
#[cfg(test)]
pub use terminal_io::AsyncAttachedTerminalFdLoopIo;
#[cfg(test)]
pub use terminal_io::AsyncFakeAttachedTerminalIo;
#[cfg(test)]
pub use terminal_io::SyncAttachedTerminalIoAdapter;
pub use terminal_io::{
    AsyncAttachedTerminalIo, AsyncAttachedTerminalPresentationGuard, AsyncTerminalIoFuture,
    AsyncTerminalOutputWriteReport, DEFAULT_ATTACHED_TERMINAL_OUTPUT_WRITE_LIMIT_BYTES,
};

use actor_types::{AsyncRuntimeRequest, AsyncRuntimeRequestEnvelope};
use config::ClientClipboardRouteCleanup;
use provider::{
    empty_attached_terminal_loop_report, is_terminal_runtime_lifecycle_state,
    merge_attached_terminal_loop_report,
};

/// Exposes the tests module boundary.
///
/// The nested module keeps its implementation details isolated while this
/// declaration makes the boundary available to the crate.
#[cfg(test)]
mod tests;

/// Typed filesystem authority RPC and process-free producer execution.
#[allow(
    dead_code,
    reason = "filesystem bridge is being connected to runtime selection"
)]
pub(crate) mod native_filesystem;
