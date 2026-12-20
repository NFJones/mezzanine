//! Async Runtime Actor implementation.
//!
//! This module owns the async runtime actor boundary for Mezzanine. It keeps related
//! state transitions and helper routines localized so neighboring modules
//! interact through typed APIs instead of duplicating subsystem details.
use super::actor_types::TranscriptReceiptReply;
use super::actor_types::{AsyncTerminalClientConfigInput, AsyncTerminalClientConfigSnapshot};
use super::config::AsyncTerminalLifecycleFlushGuard;
use super::{
    AgentId, AgentProviderEvent, Arc, AsyncControlInputResult, AsyncHookEvent,
    AsyncIrohRenderSnapshot, AsyncMessageFanout, AsyncMessageInputResult, AsyncRenderedClientFlush,
    AsyncRenderedClientFrame, AsyncRuntimeActorConfig, AsyncRuntimeActorExit, AsyncRuntimeRequest,
    AsyncRuntimeRequestEnvelope, AsyncRuntimeSessionActor, AsyncRuntimeSessionHandle,
    AttachedClientStepApplication, AttachedTerminalClientStepPlan, AttachedTerminalOutputModes,
    ClientClipboardRouteCleanup, ClientClipboardRouteLease, ClientEvent, ClientId, ClientState,
    ClientStatusLine, ClientViewRole, ControlConnectionState, DEFAULT_ASYNC_IDLE_CLEANUP_INTERVAL,
    MessageConnection, MezError, Notify, PaneEvent, PersistenceEvent, RenderInvalidationReason,
    Result, RuntimeAgentProviderDispatch, RuntimeApprovedExternalActionDispatch,
    RuntimeApprovedExternalActionOutcome, RuntimeEvent, RuntimeEventBatch,
    RuntimeEventIngressReport, RuntimeEventWakeup, RuntimeLifecycleState, RuntimeSessionService,
    RuntimeSideEffect, RuntimeSnapshotControlAsyncOutcome, RuntimeSnapshotControlAsyncWork,
    RuntimeSnapshotControlAsyncWorkKind, RuntimeTimerKey, RuntimeTimerKind, RuntimeTransition,
    ShutdownEvent, Size, TerminalClientLoopConfig, TimerEvent, VecDeque,
    compose_client_presentation_with_styles, mpsc, oneshot, watch,
};
#[cfg(test)]
use super::{DeliveryCursor, FanoutBatch, RenderedClientView, RuntimeAgentProviderTask};
use crate::control::{decode_control_frame, encode_control_body};
use crate::integrations::agent::provider::{
    provider_error_retry_class_from_parts, provider_event_error_from_parts,
    provider_event_error_kind,
};
use crate::runtime::PaneResizeUpdate;
#[cfg(test)]
use crate::runtime::RuntimeEventConnectionTable;
#[cfg(test)]
use crate::runtime::coalesce_config_persistence_effects;
use mez_agent::{DEFAULT_PROVIDER_TIMEOUT_MS, ProviderErrorRetryClass};

// Serialized runtime actor and handle implementation.

/// Defines the DEFAULT SHELL RECOVERY INTERVAL MS const used by this subsystem.
///
/// Keeping this value documented makes the contract explicit at the module
/// boundary and avoids relying on call-site inference.
const DEFAULT_SHELL_RECOVERY_INTERVAL_MS: u64 = 250;
/// Grace added to provider worker claim leases beyond the provider timeout.
///
/// The async runtime watchdog must never expire a legitimate provider request
/// before the provider transport has had a chance to return its own timeout or
/// failure. A small grace window covers timer scheduling and event-ingress
/// latency without leaving abandoned worker claims unbounded.
const DEFAULT_PROVIDER_CLAIM_TIMEOUT_GRACE_MS: u64 = 30_000;
/// Provider worker claim lease before the runtime fails a still-running turn.
///
/// This lease follows the provider transport timeout instead of using an
/// independent short watchdog, preventing long-running model requests from
/// being failed by the actor while the HTTP provider call is still valid.
const DEFAULT_PROVIDER_CLAIM_TIMEOUT_MS: u64 =
    DEFAULT_PROVIDER_TIMEOUT_MS + DEFAULT_PROVIDER_CLAIM_TIMEOUT_GRACE_MS;
/// Bounded wait for actor-validated persistence work, including SQLite contention.
const DEFAULT_PROVIDER_PERSISTENCE_TIMEOUT_MS: u64 = 120_000;
/// Defines the DEFAULT PANE PIPE HEALTH DELAY MS const used by this subsystem.
///
/// Keeping this value documented makes the contract explicit at the module
/// boundary and avoids relying on call-site inference.
const DEFAULT_PANE_PIPE_HEALTH_DELAY_MS: u64 = 50;

pub(super) mod audit_restore;
mod claim_admission;
mod coalesce;
mod construction;
#[cfg(target_os = "linux")]
mod copilot_classic;
pub(super) mod delivery_lease;
mod drain;
mod enrollment;
mod events;
mod external_usage_retry;
mod handle;
mod history_workers;
/// Whole-payload initial fork persistence settlement and startup fencing.
mod initial_transcripts;
pub(super) mod message_custody;
mod provider_handoff;
pub(super) mod provider_persistence_deadline;
mod provider_retry_handoff;
mod queue;
pub(super) mod receipt_frontier;
mod replay_epoch_publication;
mod requests;
pub(super) mod routes;
pub(super) mod snapshot_resume;
mod source_end;
pub(super) mod terminal_layout;

pub(super) use provider_handoff::{BudgetPreparation, SourceDispatch};

#[cfg(test)]
pub(crate) use history_workers::HistoryWorkerFixture;

#[cfg(test)]
mod tests;
/// Re-exports the pre-application side-effect capacity classifier.
///
/// The async-runtime boundary uses this so supervised services can defer a
/// transient queue-full rejection instead of failing the service. Work that
/// already consumed a destructive drain is deliberately excluded.
pub(super) fn retryable_side_effect_capacity(error: &crate::MezError) -> bool {
    queue::is_retryable_side_effect_queue_full_error(error)
}
