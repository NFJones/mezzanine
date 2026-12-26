//! Runtime agent provider dispatch and loop state records.
//!
//! This module owns data-only records used by provider-backed agent workers,
//! automatic sizing decisions, loop bookkeeping, compaction, and memory
//! generation. The runtime actor still owns behavior; these records simply
//! describe queued or claimed work across async boundaries.

use super::{
    AgentTurnExecution, AgentTurnRecord, DeepSeekChatCompletionsProvider, MemoryScope,
    ModelProfile, ModelRequest, OpenAiCompatibleChatCompletionsProvider, OpenAiResponsesProvider,
    PathScopes, PermissionPolicy, ReqwestProviderHttpTransport, RuntimeAutoSizingDispatch,
    SessionApprovalStore, SubagentScopeDeclaration,
};
use crate::integrations::agent::provider::AnthropicMessagesProvider;
use crate::runtime::processes::NativeShellContext;
use crate::storage::issues::IssueStore;
use crate::storage::memory::PersistentMemoryStore;
use mez_agent::{
    AutoSizingRoutingSelection, McpPromptTool, PreparedModelContext, ShellExecutionOutput,
    ShellExecutionRequest,
};

/// Carries Runtime Agent Provider Task state for this subsystem.
///
/// The type keeps related data explicit so callers can inspect and move
/// structured runtime state without parsing display text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuntimeAgentProviderTask {
    /// Stores the turn id value for this data structure.
    ///
    /// The field is part of the structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub turn_id: String,
    /// Stores the agent id value for this data structure.
    ///
    /// The field is part of structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub agent_id: String,
    /// Stores the pane id value for this data structure.
    ///
    /// The field is part of the structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub pane_id: String,
    /// Stores the model profile value for this data structure.
    ///
    /// The field is part of structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub model_profile: ModelProfile,
}

/// Original pending approval allocation, including an optional native budget
/// claim. Replacing/removing this record revokes its weak capture, even when a
/// later response reuses the same turn/action strings. Schema absence retains
/// its existing unverifiable-approval meaning; it is not budget authority.
#[derive(Debug)]
pub(crate) struct RuntimeApprovedExternalOffer {
    pub(crate) schema_generation: Option<String>,
    pub(crate) identity: std::sync::Arc<()>,
    pub(crate) budget_claim: Option<crate::runtime::RuntimeBudgetEffectClaim>,
    /// Original search plan and whether its exact occurrence was approved once.
    pub(crate) search_authorization: Option<(Box<mez_agent::search::SearchExecutionPlan>, bool)>,
    /// An explicit human approval of this exact fetch offer, never a sibling grant.
    pub(crate) manual_fetch_approval: bool,
    /// An authenticated decision for this exact MCP occurrence.
    pub(crate) manual_mcp_approval: bool,
    /// Created in the original provider suffix, not on approval resumption.
    pub(crate) original_search_mcp_sibling: bool,
}

impl RuntimeApprovedExternalOffer {
    pub(crate) fn new(schema_generation: Option<String>) -> Self {
        Self {
            schema_generation,
            identity: std::sync::Arc::new(()),
            budget_claim: None,
            search_authorization: None,
            manual_fetch_approval: false,
            manual_mcp_approval: false,
            original_search_mcp_sibling: false,
        }
    }
}

/// Passive fixture witness populated only after actual original actor acceptance.
#[cfg(test)]
pub(crate) type RuntimeExternalAcceptedResultObserverForTests =
    std::sync::Arc<std::sync::Mutex<Option<(String, String, mez_agent::ActionStatus)>>>;

/// One approved external action transferred from the runtime actor to a worker.
///
/// The actor retains turn and execution ownership. The worker receives only
/// the immutable action inputs and, for MCP, the concrete server transport
/// needed to perform the call without borrowing serialized runtime state.
pub(crate) struct RuntimeApprovedExternalActionDispatch {
    /// Turn that owns the approved action.
    pub turn: AgentTurnRecord,
    /// Approved action to execute.
    pub action: mez_agent::AgentAction,
    /// Actor-issued generation that fences this worker's presentation updates.
    pub attempt: String,
    /// Exact attempt cancellation; retirement never authorizes remote replay.
    pub cancellation: crate::runtime::processes::native_cancellation::NativeActionCancellation,
    /// MCP-specific transport state when the action is an MCP call.
    pub mcp: Option<RuntimeApprovedMcpActionDispatch>,
    /// Exact search plan retained at permission evaluation and checked at claim.
    pub search_plan: Option<mez_agent::search::SearchExecutionPlan>,
    /// Attempt-owned, write-once transport observations; never dispatch authority.
    pub search_exchange: Option<
        std::sync::Arc<
            std::sync::OnceLock<crate::integrations::agent::network::SearchExchangeMetrics>,
        >,
    >,
    /// Original budget claim's result slot, shared with the registered reaper.
    pub budget_custody: Option<RuntimeExternalBudgetCustody>,
    /// Unique pre-enrollment guard, only for dispatches without a leased transport.
    pub(crate) unenrolled_http: Option<RuntimeUnenrolledBudgetHttp>,
    /// Offline transport for this issued dispatch in integration tests only.
    #[cfg(test)]
    pub http_transport_for_tests:
        Option<std::sync::Arc<dyn crate::integrations::http::AsyncProviderHttpTransport>>,
    /// Test barrier after a genuine result is produced but before actor handoff.
    #[cfg(test)]
    pub result_handoff_gate_for_tests:
        Option<std::sync::Arc<(tokio::sync::Notify, tokio::sync::Notify)>>,
    /// Test-only observation after the real original result is actor-accepted.
    /// This witness cannot inject a result or grant dispatch/retirement authority.
    #[cfg(test)]
    pub accepted_result_for_tests: Option<RuntimeExternalAcceptedResultObserverForTests>,
}

/// Only dropping the original, unregistered HTTP dispatch can prove abandonment.
/// There is no executor outcome, and this guard never writes actor state.
pub(crate) struct RuntimeUnenrolledBudgetHttp(Option<RuntimeExternalBudgetCustody>);

impl RuntimeApprovedExternalActionDispatch {
    pub(crate) fn arm_unenrolled_budget_http(&mut self) {
        if self.mcp.is_none()
            && let Some(custody) = &self.budget_custody
        {
            let mut state = custody.0.lock().unwrap_or_else(|error| error.into_inner());
            if matches!(*state, ExternalBudgetResult::Pending) {
                *state = ExternalBudgetResult::UnenrolledHttp;
                self.unenrolled_http = Some(RuntimeUnenrolledBudgetHttp(Some(custody.clone())));
            }
        }
    }

    /// The host calls this immediately before synchronously enrolling its worker.
    pub(crate) fn disarm_unenrolled_budget_http(&mut self) {
        if let Some(mut guard) = self.unenrolled_http.take()
            && let Some(custody) = guard.0.take()
        {
            let mut state = custody.0.lock().unwrap_or_else(|error| error.into_inner());
            if matches!(*state, ExternalBudgetResult::UnenrolledHttp) {
                *state = ExternalBudgetResult::Pending;
            }
        }
    }
}

impl Drop for RuntimeUnenrolledBudgetHttp {
    fn drop(&mut self) {
        if let Some(custody) = &self.0 {
            let mut state = custody.0.lock().unwrap_or_else(|error| error.into_inner());
            if matches!(*state, ExternalBudgetResult::UnenrolledHttp) {
                *state = ExternalBudgetResult::AbandonedBeforeEnrollment;
            }
        }
    }
}

/// MCP transport inputs moved into one approved-action worker.
pub(crate) struct RuntimeApprovedMcpActionDispatch {
    /// Validated tool-call plan retained from the actor-owned registry.
    pub plan: mez_agent::mcp::McpToolCallPlan,
    /// Exact live transport, or None when the stdio lease is in budget custody.
    pub transport: Option<super::RuntimeMcpTransport>,
    /// Environment exposed to the configured MCP transport.
    pub environment: std::collections::BTreeMap<String, String>,
    /// Optional credential store used by authenticated HTTP MCP transports.
    pub auth_store: Option<crate::security::auth::AuthStore>,
}

/// Result returned by an approved external-action worker.
pub(crate) struct RuntimeApprovedExternalActionOutcome {
    /// Turn that owns the completed action.
    pub turn_id: String,
    /// Stable action identity within the turn.
    pub action_id: String,
    /// Exact actor-issued generation that produced this outcome.
    pub attempt: String,
    /// Settled result or typed execution failure.
    pub result: crate::error::Result<mez_agent::ActionResult>,
    /// MCP transport returned to actor ownership after the call.
    pub mcp_transport: Option<(String, super::RuntimeMcpTransport)>,
}

/// One original exchange, separate from its monitor and actor reply. A join
/// qualifies the first stored result, or records that no outcome was observed.
#[derive(Clone, Default)]
pub(crate) struct RuntimeExternalBudgetCustody(
    std::sync::Arc<std::sync::Mutex<ExternalBudgetResult>>,
    #[cfg(test)] std::sync::Arc<ExternalStdioRetirementGate>,
);

#[cfg(test)]
type ExternalStdioRetirementGate =
    std::sync::Mutex<Option<std::sync::Arc<(tokio::sync::Notify, tokio::sync::Notify)>>>;

#[derive(Default)]
enum ExternalBudgetResult {
    #[default]
    Pending,
    PendingStdio(std::sync::Arc<DetachedBudgetStdio>),
    UnenrolledHttp,
    AbandonedBeforeEnrollment,
    Produced(Box<RuntimeApprovedExternalActionOutcome>),
    Joined(Option<Box<RuntimeApprovedExternalActionOutcome>>),
    JoinedWithoutOutcomeStdio(std::sync::Arc<DetachedBudgetStdio>),
    Consumed(Option<std::sync::Arc<DetachedBudgetStdio>>),
}

/// The original stopped connection remains owned even when the delivery task
/// waiting on it is cancelled. The actor never locks the async transport slot.
struct DetachedBudgetStdio {
    connection: tokio::sync::Mutex<Option<crate::integrations::mcp::McpStdioConnection>>,
    observed_all_handles: std::sync::atomic::AtomicBool,
    failure: std::sync::OnceLock<crate::error::MezError>,
}

impl DetachedBudgetStdio {
    fn new(connection: crate::integrations::mcp::McpStdioConnection) -> std::sync::Arc<Self> {
        std::sync::Arc::new(Self {
            connection: tokio::sync::Mutex::new(Some(connection)),
            observed_all_handles: std::sync::atomic::AtomicBool::new(false),
            failure: std::sync::OnceLock::new(),
        })
    }

    fn observed_all_handles(&self) -> bool {
        self.observed_all_handles
            .load(std::sync::atomic::Ordering::Acquire)
    }

    fn clean(&self) -> bool {
        self.observed_all_handles() && self.failure.get().is_none()
    }
}

impl RuntimeExternalBudgetCustody {
    /// Adopts the original stdio lease immediately before the host registers its
    /// worker, with no suspension between binding and registration. Until then
    /// a lost claim reply must not pin a live transport with no host reaper.
    pub(crate) fn bind_stdio(&self, dispatch: &mut RuntimeApprovedMcpActionDispatch) {
        if !matches!(
            dispatch.transport,
            Some(super::RuntimeMcpTransport::Stdio(_))
        ) {
            return;
        }
        let mut state = self.0.lock().unwrap_or_else(|error| error.into_inner());
        if matches!(*state, ExternalBudgetResult::Pending)
            && let Some(super::RuntimeMcpTransport::Stdio(connection)) = dispatch.transport.take()
        {
            *state = ExternalBudgetResult::PendingStdio(DetachedBudgetStdio::new(connection));
        }
    }

    /// Borrow the lease for one exchange. Dropping the call releases only the
    /// borrow; a joined worker with no outcome leaves the transport for cleanup.
    pub(crate) async fn call_stdio(
        &self,
        plan: &mez_agent::mcp::McpToolCallPlan,
        convert: impl FnOnce(
            crate::Result<mez_agent::mcp::McpToolCallResponse>,
        ) -> crate::Result<mez_agent::ActionResult>,
    ) -> crate::Result<(
        crate::Result<mez_agent::ActionResult>,
        super::RuntimeMcpTransport,
    )> {
        let missing = || {
            crate::error::MezError::invalid_state("budget MCP worker lost its owned stdio lease")
        };
        let owner = {
            let state = self.0.lock().unwrap_or_else(|error| error.into_inner());
            match &*state {
                ExternalBudgetResult::PendingStdio(owner) => owner.clone(),
                _ => return Err(missing()),
            }
        };
        let mut slot = owner.connection.lock().await;
        let response = slot
            .as_mut()
            .ok_or_else(missing)?
            .call_tool(plan)
            .await
            .map_err(crate::error::MezError::from);
        let result = convert(response);
        let connection = slot.take().ok_or_else(missing)?;
        // The caller synchronously retains the outcome before another await.
        Ok((result, super::RuntimeMcpTransport::Stdio(connection)))
    }

    pub(crate) fn awaits_http_handoff_retirement(&self) -> bool {
        let state = self.0.lock().unwrap_or_else(|error| error.into_inner());
        matches!(
            *state,
            ExternalBudgetResult::UnenrolledHttp | ExternalBudgetResult::AbandonedBeforeEnrollment
        )
    }

    pub(crate) fn abandoned_before_enrollment(&self) -> bool {
        let state = self.0.lock().unwrap_or_else(|error| error.into_inner());
        matches!(*state, ExternalBudgetResult::AbandonedBeforeEnrollment)
    }

    pub(crate) fn retain(
        &self,
        outcome: RuntimeApprovedExternalActionOutcome,
    ) -> crate::Result<()> {
        let mut state = self.0.lock().unwrap_or_else(|error| error.into_inner());
        if !matches!(
            *state,
            ExternalBudgetResult::Pending | ExternalBudgetResult::PendingStdio(_)
        ) {
            return Err(crate::error::MezError::invalid_state(
                "external budget worker result slot already used",
            ));
        }
        *state = ExternalBudgetResult::Produced(Box::new(outcome));
        Ok(())
    }

    /// Called by the registered host reaper only after observing its task join.
    pub(crate) fn observe_join(&self) {
        let mut state = self.0.lock().unwrap_or_else(|error| error.into_inner());
        match &mut *state {
            ExternalBudgetResult::Pending => *state = ExternalBudgetResult::Joined(None),
            ExternalBudgetResult::PendingStdio(owner) => {
                *state = ExternalBudgetResult::JoinedWithoutOutcomeStdio(owner.clone());
            }
            ExternalBudgetResult::Produced(_) => {
                if let ExternalBudgetResult::Produced(outcome) =
                    std::mem::replace(&mut *state, ExternalBudgetResult::Consumed(None))
                {
                    *state = ExternalBudgetResult::Joined(Some(outcome));
                }
            }
            ExternalBudgetResult::UnenrolledHttp
            | ExternalBudgetResult::AbandonedBeforeEnrollment
            | ExternalBudgetResult::Joined(_)
            | ExternalBudgetResult::JoinedWithoutOutcomeStdio(_)
            | ExternalBudgetResult::Consumed(_) => {}
        }
    }

    #[cfg(test)]
    pub(crate) fn joined_observation_for_tests(
        &self,
    ) -> Option<(String, String, mez_agent::ActionStatus)> {
        let state = self.0.lock().unwrap();
        let ExternalBudgetResult::Joined(Some(outcome)) = &*state else {
            return None;
        };
        let result = outcome.result.as_ref().ok()?;
        Some((
            result.turn_id.clone(),
            result.action_id.clone(),
            result.status,
        ))
    }

    /// Only the actor's original allocation can consume the joined fact.
    pub(crate) fn take_joined(
        &self,
        delivered: &Self,
    ) -> Option<Option<Box<RuntimeApprovedExternalActionOutcome>>> {
        if !std::sync::Arc::ptr_eq(&self.0, &delivered.0) {
            return None;
        }
        let mut state = self.0.lock().unwrap_or_else(|error| error.into_inner());
        if let ExternalBudgetResult::Joined(outcome) = &mut *state {
            let outcome = outcome.take();
            *state = ExternalBudgetResult::Consumed(None);
            Some(outcome)
        } else if let ExternalBudgetResult::JoinedWithoutOutcomeStdio(owner) = &*state {
            *state = ExternalBudgetResult::Consumed(Some(owner.clone()));
            Some(None)
        } else {
            None
        }
    }

    /// Actor-only transfer after it has consumed the exact joined result.
    pub(crate) fn retain_detached_stdio(
        &self,
        connection: crate::integrations::mcp::McpStdioConnection,
    ) {
        let mut state = self.0.lock().unwrap_or_else(|error| error.into_inner());
        if let ExternalBudgetResult::Consumed(slot @ None) = &mut *state {
            *slot = Some(DetachedBudgetStdio::new(connection));
        }
    }

    /// Returns true only when a detached stdio transport actually joined its
    /// readers and reaped its child. Cancellation leaves the same connection
    /// available to the already registered delivery owner's shutdown drain.
    pub(crate) async fn observe_detached_stdio_retirement(&self) -> crate::Result<bool> {
        let owner = {
            let state = self.0.lock().unwrap_or_else(|error| error.into_inner());
            match &*state {
                ExternalBudgetResult::Consumed(Some(owner)) => owner.clone(),
                _ => return Ok(false),
            }
        };
        #[cfg(test)]
        {
            let gate = self.1.lock().unwrap().take();
            if let Some(gate) = gate {
                gate.0.notify_one();
                gate.1.notified().await;
            }
        }
        let mut slot = owner.connection.lock().await;
        if let Some(connection) = slot.as_mut() {
            if let Err(error) = connection.observe_retirement().await {
                let _ = owner.failure.set(crate::error::MezError::from(error));
            }
            if connection.retirement_handles_observed() {
                *slot = None;
                owner
                    .observed_all_handles
                    .store(true, std::sync::atomic::Ordering::Release);
            }
        }
        owner
            .failure
            .get()
            .map_or_else(|| Ok(owner.clean()), |error| Err(error.clone()))
    }

    /// Holds one observation without substituting any process or archive evidence.
    #[cfg(test)]
    pub(crate) fn gate_stdio_retirement_for_tests(
        &self,
        gate: std::sync::Arc<(tokio::sync::Notify, tokio::sync::Notify)>,
    ) {
        *self.1.lock().unwrap() = Some(gate);
    }

    /// Positive evidence, as opposed to the absence of a stdio obligation.
    pub(crate) fn has_clean_detached_stdio_retirement(&self) -> bool {
        let state = self.0.lock().unwrap_or_else(|error| error.into_inner());
        matches!(&*state, ExternalBudgetResult::Consumed(Some(owner)) if owner.clean())
    }

    /// The host keeps its reaper entry until these exact handles are observed.
    pub(crate) fn detached_stdio_observation_pending(&self) -> bool {
        let state = self.0.lock().unwrap_or_else(|error| error.into_inner());
        matches!(&*state, ExternalBudgetResult::JoinedWithoutOutcomeStdio(owner)
            | ExternalBudgetResult::Consumed(Some(owner)) if !owner.observed_all_handles())
    }

    /// First bounded error from this slot, separate from archive refusal.
    pub(crate) fn detached_stdio_failure(&self) -> Option<crate::error::MezError> {
        let state = self.0.lock().unwrap_or_else(|error| error.into_inner());
        match &*state {
            ExternalBudgetResult::Consumed(Some(owner)) => owner.failure.get().cloned(),
            _ => None,
        }
    }

    /// No stdio obligation is distinct from one without positive cleanup.
    pub(crate) fn detached_stdio_is_settled(&self) -> bool {
        let state = self.0.lock().unwrap_or_else(|error| error.into_inner());
        match &*state {
            ExternalBudgetResult::Consumed(Some(owner)) => owner.clean(),
            _ => true,
        }
    }

    pub(crate) fn is_same_exchange(&self, other: &Self) -> bool {
        std::sync::Arc::ptr_eq(&self.0, &other.0)
    }
}

/// One bounded presentation update observed by an approved external worker.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RuntimeApprovedExternalActionProgress {
    /// Typed progress fenced by the claimed approved-external attempt.
    pub(crate) presentation: mez_agent::ActionPresentationProgress,
}

/// Immutable spawned-shell work transferred from the runtime actor to a worker.
///
/// The actor retains turn and action ownership while the worker receives only
/// the inferred process context and already-authorized execution request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RuntimeNativeShellDispatch {
    /// Turn that owns the native shell action.
    pub(crate) turn_id: String,
    /// Stable action identity within the turn.
    pub(crate) action_id: String,
    /// Exact transaction marker used to fence stale worker completions.
    pub(crate) marker: String,
    /// Exact optional native budget claim; clones share this offer's identity.
    pub(crate) budget_claim: Option<crate::runtime::RuntimeBudgetEffectClaim>,
    /// Physical worker observation for the exact transferred budget claim.
    /// Queued offers and the disabled path carry no witness.
    pub(crate) budget_worker_join: Option<RuntimeNativeShellJoinWitness>,
    /// Monotonic actor/worker-owner cancellation for this exact dispatch.
    pub(crate) cancellation:
        crate::runtime::processes::native_cancellation::NativeActionCancellation,
    /// Inferred shell, environment, and working-directory context.
    pub(crate) context: NativeShellContext,
    /// Uncached backend-tagged capability proof run by the external worker.
    pub(crate) capability_probe: Option<crate::runtime::processes::NativeSandboxCapabilityProbe>,
    /// Whether the worker must stop after capability proof without launching
    /// the user workload.
    pub(crate) capability_probe_only: bool,
    /// Exact backend whose lifecycle evidence must be validated.
    pub(crate) sandbox_backend: Option<crate::runtime::SandboxBackend>,
    /// Managed-home lease retained through worker probe and workload execution.
    pub(crate) bubblewrap_activity_lease:
        Option<crate::runtime::processes::NativeBubblewrapActivityLease>,
    /// Seatbelt action/home/temp cleanup lease retained through execution.
    pub(crate) seatbelt_workload_lease: Option<crate::security::sandbox::SeatbeltWorkloadLease>,
    /// Fully materialized spawned-shell request.
    pub(crate) request: ShellExecutionRequest,
    /// Actor-selected semantic purpose, never inferred from command text.
    pub(crate) launch_reason: crate::runtime::processes::launch_accounting::NativeLaunchReason,
    /// Runtime wall-clock timestamp used by shell completion metrics.
    pub(crate) started_at_unix_ms: u64,
}

/// Typed spawned-shell failure safe to carry through runtime events.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RuntimeNativeShellFailure {
    /// Stable runtime failure kind used in action-result metadata.
    pub(crate) kind: String,
    /// Human-readable worker failure diagnostic.
    pub(crate) message: String,
    /// Bounded lifecycle evidence; absent for failures unrelated to sandbox status.
    pub(crate) lifecycle: Option<crate::security::sandbox::SandboxLifecycleFailure>,
}

/// Bounded cumulative progress observed while a native shell worker is running.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RuntimeNativeShellWorkerProgress {
    /// Monotonically newer bounded shell-output snapshot.
    pub(crate) output: Option<(u64, String)>,
}

/// One executor presentation update carried from the native worker to the actor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RuntimeNativeShellProgress {
    /// Typed presentation-only progress fenced by the claimed native attempt.
    pub(crate) presentation: mez_agent::ActionPresentationProgress,
}

/// What the original host owner observed about the blocking shell worker.
/// None of these facts grants result delivery or proves process cleanup.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RuntimeNativeWorkerRetirement {
    /// An executor result or fixture without a host join observation.
    Unobserved,
    /// The original blocking handle returned its outcome.
    JoinedWithOutcome,
    /// The original handle terminated without an executor outcome.
    JoinedWithoutOutcome,
    /// Retirement consumed the original slot before any handle was installed.
    NotStarted,
}

/// Shared physical retirement observation for one actor-transferred dispatch.
/// Dropping the dispatch, abandoning delivery, or requesting cancellation does
/// not change this cell. Only the host owner uses the transition methods.
#[derive(Debug, Clone, Default)]
pub(crate) struct RuntimeNativeShellJoinWitness(std::sync::Arc<std::sync::atomic::AtomicU8>);

impl PartialEq for RuntimeNativeShellJoinWitness {
    fn eq(&self, other: &Self) -> bool {
        std::sync::Arc::ptr_eq(&self.0, &other.0)
    }
}
impl Eq for RuntimeNativeShellJoinWitness {}

impl RuntimeNativeShellJoinWitness {
    const RESERVED: u8 = 0;
    const REGISTERED: u8 = 1;
    const HANDLE_OWNED: u8 = 2;
    const JOINED_WITH_OUTCOME: u8 = 3;
    const NEVER_STARTED: u8 = 4;
    const JOINED_WITHOUT_OUTCOME: u8 = 5;

    /// Binds one host owner before its monitor can run or retire. Cloning a
    /// dispatch does not grant a second registration.
    pub(crate) fn register_host(&self) -> bool {
        self.transition(Self::RESERVED, Self::REGISTERED)
    }

    /// Called under the registered owner's mutex immediately before it
    /// installs its blocking handle.
    pub(crate) fn claim_handle(&self) -> bool {
        self.transition(Self::REGISTERED, Self::HANDLE_OWNED)
    }

    /// Called only after awaiting the handle installed by this owner.
    pub(crate) fn observe_joined(&self, with_outcome: bool) {
        let joined = if with_outcome {
            Self::JOINED_WITH_OUTCOME
        } else {
            Self::JOINED_WITHOUT_OUTCOME
        };
        let _ = self.transition(Self::HANDLE_OWNED, joined);
    }

    /// Called under the unstarted owner's mutex before any handle exists.
    pub(crate) fn observe_never_started(&self) -> bool {
        self.transition(Self::REGISTERED, Self::NEVER_STARTED)
    }

    /// Only physical host retirement; this says nothing about the result,
    /// process descendants, cleanup, or durable archive settlement.
    pub(in crate::runtime) fn retired(&self) -> bool {
        matches!(
            self.0.load(std::sync::atomic::Ordering::Acquire),
            Self::JOINED_WITH_OUTCOME | Self::JOINED_WITHOUT_OUTCOME | Self::NEVER_STARTED
        )
    }

    /// Qualifies only the host-observed disposition for this allocation.
    fn matches_retirement(&self, retirement: RuntimeNativeWorkerRetirement) -> bool {
        let expected = match retirement {
            RuntimeNativeWorkerRetirement::JoinedWithOutcome => Self::JOINED_WITH_OUTCOME,
            RuntimeNativeWorkerRetirement::JoinedWithoutOutcome => Self::JOINED_WITHOUT_OUTCOME,
            RuntimeNativeWorkerRetirement::NotStarted => Self::NEVER_STARTED,
            RuntimeNativeWorkerRetirement::Unobserved => return false,
        };
        self.0.load(std::sync::atomic::Ordering::Acquire) == expected
    }

    /// The host seals the exact delivery after consuming the original joined
    /// result. Keep the snapshot in the transport, not the long-lived join cell.
    pub(crate) fn seal_delivery(&self, outcome: &mut RuntimeNativeShellOutcome) {
        outcome.budget_worker_join = None;
        if self.matches_retirement(outcome.worker_retirement) {
            outcome.budget_worker_join = Some(RuntimeNativeShellDelivery {
                join: self.clone(),
                original: std::sync::Arc::new(outcome.clone()),
            });
        }
    }

    fn transition(&self, from: u8, to: u8) -> bool {
        use std::sync::atomic::Ordering;
        self.0
            .compare_exchange(from, to, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
    }
}

/// Per-delivery evidence, distinct from proof that the blocking handle joined.
#[derive(Clone, PartialEq, Eq)]
pub(crate) struct RuntimeNativeShellDelivery {
    join: RuntimeNativeShellJoinWitness,
    original: std::sync::Arc<RuntimeNativeShellOutcome>,
}

impl std::fmt::Debug for RuntimeNativeShellDelivery {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("RuntimeNativeShellDelivery(..)")
    }
}

/// Result returned by a native shell worker for actor-owned settlement.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RuntimeNativeShellOutcome {
    /// Turn that owned the dispatched work.
    pub(crate) turn_id: String,
    /// Stable action identity within the turn.
    pub(crate) action_id: String,
    /// Exact marker copied from the claimed dispatch.
    pub(crate) marker: String,
    /// Command retained for audit, history, and apply-patch phase handling.
    pub(crate) command: String,
    /// Runtime wall-clock timestamp captured before worker dispatch.
    pub(crate) started_at_unix_ms: u64,
    /// Successful native capability proof returned for actor-owned caching.
    pub(crate) sandbox_capability: Option<Box<crate::security::sandbox::SandboxCapability>>,
    /// Whether this outcome represents only a capability preflight.
    pub(crate) capability_probe_only: bool,
    /// Direct launch evidence; None means unavailable, not zero launches.
    pub(crate) launch_counts:
        Option<Vec<crate::runtime::processes::launch_accounting::NativeLaunchCount>>,
    /// Positive evidence for the direct workload only: observed child reap,
    /// joined capture readers, and successful removal of its launch directory.
    /// False means unproved by this outcome, not necessarily still running.
    /// This does not attest probe/lease cleanup, descendant exit, host join,
    /// result adoption, or durable settlement.
    pub(crate) direct_workload_cleanup_verified: bool,
    /// Host-owned observation independent of the direct workload's cleanup.
    pub(crate) worker_retirement: RuntimeNativeWorkerRetirement,
    /// Attached by the host after retirement; the blocking executor cannot
    /// supply this as proof of its own retirement.
    pub(crate) budget_worker_join: Option<RuntimeNativeShellDelivery>,
    /// Normalized shell output or a typed worker failure.
    pub(crate) result: std::result::Result<ShellExecutionOutput, RuntimeNativeShellFailure>,
}

impl RuntimeNativeShellOutcome {
    /// Compare every payload field against the host's immutable snapshot once
    /// the transport-only evidence is removed. A rejected copy cannot consume
    /// the original receipt, and the actor need not retain the snapshot.
    pub(in crate::runtime) fn take_exact_budget_delivery(
        &mut self,
        expected_join: &RuntimeNativeShellJoinWitness,
    ) -> bool {
        self.budget_worker_join.take().is_some_and(|delivery| {
            &delivery.join == expected_join && delivery.original.as_ref() == self
        })
    }
}

/// Tracks a provider task after the async actor has claimed it from the queue.
///
/// Provider workers run outside the serialized runtime actor. This record gives
/// the actor a finite lease it can enforce if the worker never submits a
/// completion or failure event.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RuntimeAgentProviderClaim {
    /// Runtime turn owned by the claimed provider worker.
    pub turn_id: String,
    /// Frozen request attribution independent of subsequent pane state.
    pub accounting_origin: crate::storage::token_usage::AccountingOrigin,
    /// Immutable conversation that owns the claimed provider request.
    pub conversation_id: String,
    /// Agent identity that owns the turn.
    pub agent_id: String,
    /// Exact configured provider instance and API that own native continuity.
    pub provider_owner: Option<mez_agent::ProviderContinuityOwner>,
    /// Timer generation associated with the current claim lease.
    pub generation: u64,
    /// Unix timestamp, in milliseconds, when the provider task was claimed.
    pub claimed_at_unix_ms: u64,
    /// Maximum lease duration before the runtime fails the turn.
    pub timeout_ms: u64,
    /// Highest canonical event sequence consumed by the claimed request.
    pub context_event_high_water_mark: u64,
    /// Exact selected dependency generation, recipient index, canonical source
    /// sequence and digest present in the actual ordinary dispatch context.
    /// This volatile proof is never reconstructed from a returned worker body.
    pub request_wait_context: Option<(u64, usize, mez_agent::ContextEventSequence, [u8; 32])>,
    /// Pinned native child result occurrences in this ordinary dispatch.
    pub owned_child_completion_context: Vec<mez_agent::ContextEventSequence>,
    /// Canonical serialized OpenAI Responses body bytes for the claimed request.
    ///
    /// Non-Responses providers leave this unset. Context-limit recovery uses
    /// the value as a strict upper bound for the next provider retry.
    pub openai_request_bytes: Option<usize>,
    /// Streaming mode used to serialize the claimed OpenAI Responses request.
    pub openai_request_stream: Option<bool>,
}

/// Carries Runtime Agent Provider Dispatch Provider state for this subsystem.
///
/// The type keeps related data explicit so callers can inspect and move
/// structured runtime state without parsing display text.
#[derive(Debug, Clone)]
pub enum RuntimeAgentProviderDispatchProvider {
    /// Represents the Open Ai case for this enumeration.
    ///
    /// Callers use this variant to describe one explicit state or command path
    /// without relying on stringly typed status values.
    OpenAi(OpenAiResponsesProvider<ReqwestProviderHttpTransport>),
    /// Represents the Deep Seek case for this enumeration.
    ///
    /// Callers use this variant to describe one explicit state or command path
    /// without relying on stringly typed status values.
    DeepSeek(DeepSeekChatCompletionsProvider<ReqwestProviderHttpTransport>),
    /// Represents the Anthropic Messages case for this enumeration.
    ///
    /// Callers use this variant to describe one explicit state or command path
    /// without relying on stringly typed status values.
    Anthropic(AnthropicMessagesProvider<ReqwestProviderHttpTransport>),
    /// Represents a named OpenAI-compatible Chat Completions provider.
    ///
    /// Callers use this variant for configured provider instances that share
    /// the Chat Completions wire contract without inheriting native OpenAI
    /// Responses semantics.
    OpenAiCompatible(OpenAiCompatibleChatCompletionsProvider<ReqwestProviderHttpTransport>),
}

impl RuntimeAgentProviderDispatchProvider {
    /// Runs the provider id operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    pub fn provider_id(&self) -> &str {
        match self {
            Self::OpenAi(provider) => provider.provider_id(),
            Self::DeepSeek(provider) => provider.provider_id(),
            Self::Anthropic(provider) => provider.provider_id(),
            Self::OpenAiCompatible(provider) => provider.provider_id(),
        }
    }

    /// Returns the exact wire API implemented by this dispatched provider.
    pub(crate) fn api_compatibility(&self) -> mez_agent::ProviderApiCompatibility {
        match self {
            Self::OpenAi(_) => mez_agent::ProviderApiCompatibility::OpenAiResponses,
            Self::DeepSeek(_) => mez_agent::ProviderApiCompatibility::DeepSeekChatCompletions,
            Self::Anthropic(_) => mez_agent::ProviderApiCompatibility::AnthropicMessages,
            Self::OpenAiCompatible(_) => mez_agent::ProviderApiCompatibility::OpenAiChatCompletions,
        }
    }

    /// Returns the wire streaming mode used to serialize one provider request.
    pub(crate) fn request_stream(&self, request: &ModelRequest) -> bool {
        match self {
            Self::OpenAi(provider) => provider.streams_responses(),
            Self::DeepSeek(provider) => provider.streams_request(request),
            Self::Anthropic(provider) => provider.streams_request(request),
            Self::OpenAiCompatible(provider) => provider.streams_request(request),
        }
    }
}

/// Carries Runtime Agent Provider Dispatch state for this subsystem.
///
/// The type keeps related data explicit so callers can inspect and move
/// structured runtime state without parsing display text.
#[derive(Debug, Clone)]
pub struct RuntimeAgentProviderDispatch {
    /// Exact actor-assigned generation of the provider claim owning this dispatch.
    pub claim_generation: u64,
    /// Remaining finite error capacity captured by the actor retry owner.
    /// Canonical incomplete retries retain this policy and their exact request.
    pub turn_limits: mez_agent::AgentTurnLimits,
    /// Immutable accounting attribution; never resampled on response settlement.
    pub(crate) accounting_origin: crate::storage::token_usage::AccountingOrigin,
    /// Kernel-backed original binding custody, retained through actual worker
    /// retirement independently of actor replacement or observer cancellation.
    pub(crate) budget_owner: Option<super::RuntimeBudgetRequestOwner>,
    /// Drop and registration witness for an actor-transferred budget dispatch.
    pub(crate) delivery: Option<super::RuntimeCompactionDispatchDelivery>,
    /// Stores the turn value for this data structure.
    ///
    /// The field is part of the structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub turn: AgentTurnRecord,
    /// Stores the context value for this data structure.
    ///
    /// The field is part of structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub context: PreparedModelContext,
    /// Accumulated action surface retained across provider-worker boundaries
    /// for this logical turn.
    pub allowed_actions: Option<mez_agent::AllowedActionSet>,
    /// Controller-selected exceptional interaction for this provider request.
    pub interaction_kind: Option<mez_agent::ModelInteractionKind>,
    /// Stores the model profile value for this data structure.
    ///
    /// The field is part of the structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub model_profile: ModelProfile,
    /// Structured macro judge request awaiting model feedback instead of an
    /// ordinary MAAP action batch.
    pub macro_judge_request: Option<ModelRequest>,
    /// Structured sandbox failure assessment request awaiting model
    /// attribution instead of an ordinary MAAP action batch.
    pub sandbox_failure_assessment_request: Option<ModelRequest>,
    /// Optional automatic sizing context for the worker's first provider step.
    pub auto_sizing: Option<RuntimeAutoSizingDispatch>,
    /// Optional router provider for auto-sizing when different from the main
    /// turn provider. When set, auto-sizing requests use this provider.
    pub auto_sizing_provider: Option<RuntimeAgentProviderDispatchProvider>,
    /// Stores the provider value for this data structure.
    ///
    /// The field is part of structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub provider: RuntimeAgentProviderDispatchProvider,
    /// Stores the permission policy value for this data structure.
    ///
    /// The field is part of the structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub permission_policy: PermissionPolicy,
    /// Executable search selection frozen for this provider planning request.
    pub(crate) builtin_search_revision: Option<u64>,
    /// Whether prompting local actions may attempt Bubblewrap execution before
    /// requesting user approval.
    pub sandbox_first_local_prompts: bool,
    /// Pane-owned shell classification used for both permission analysis and
    /// eventual command rendering during this provider dispatch.
    pub shell_classification: String,
    /// Stores the session approvals value for this data structure.
    ///
    /// The field is part of structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub session_approvals: SessionApprovalStore,
    /// Stores the path scopes value for this data structure.
    ///
    /// The field is part of the structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub path_scopes: Option<PathScopes>,
    /// Stores the subagent scope value for this data structure.
    ///
    /// The field is part of structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub subagent_scope: Option<SubagentScopeDeclaration>,
    /// Macro and bridge child agent ids owned by this provider turn.
    ///
    /// Runtime macro and bridge sends stay ungated, so the planning adapter must
    /// know which recipients are runtime-owned orchestration targets rather than
    /// model-chosen peers.
    pub macro_bridge_recipients: Vec<String>,
    /// Stores the available mcp servers value for this data structure.
    ///
    /// The field is part of the structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub available_mcp_servers: Vec<String>,
    /// Stores the available mcp tools value for this data structure.
    ///
    /// The field is part of structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub available_mcp_tools: Vec<McpPromptTool>,
    /// Whether persistent memory actions are enabled for this provider turn.
    ///
    /// Async provider workers execute outside the runtime actor, so the live
    /// memory gate must be carried with the dispatch instead of recomputed from
    /// unavailable actor-owned state.
    pub memory_actions_enabled: bool,
    /// Whether local issue-tracking actions are enabled for this provider turn.
    pub issue_actions_enabled: bool,
    /// Optional `/loop` controller metadata for this provider turn.
    #[allow(
        dead_code,
        reason = "provider dispatch carries loop context across worker ownership"
    )]
    pub loop_turn: Option<RuntimeAgentLoopTurn>,
}

/// Result produced by one provider worker before actor-owned state mutation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RuntimeAgentProviderWorkerOutcome {
    /// A normal provider execution ready for runtime application.
    Execution(Box<AgentTurnExecution>),
    /// A routing decision ready for policy-specific application by the runtime actor.
    RoutingSelected(Box<AutoSizingRoutingSelection>),
    /// Original execution with descriptive terminal-receipt delivery custody.
    SettledExecution(
        Box<AgentTurnExecution>,
        crate::runtime::RuntimeBudgetProviderSettlement,
    ),
    /// Original routing result with the same non-authorizing delivery contract.
    SettledRoutingSelected(
        Box<AutoSizingRoutingSelection>,
        crate::runtime::RuntimeBudgetProviderSettlement,
    ),
}

/// Captured actor-owned identity for one persistence settlement generation.
#[derive(Debug, Clone)]
pub(crate) struct RuntimeAgentProviderPersistenceOwner {
    /// Immutable originating turn, including agent, pane, and conversation identity.
    pub(crate) turn: AgentTurnRecord,
    /// Exact worker generation admitted for this owner.
    pub(crate) generation: u64,
    /// Same permanent phase cell carried by every delivery of the captured Work.
    pub(crate) issuance: RuntimeProviderPersistenceIssuance,
    /// Exact ordinary-action grant, absent when assembly is disabled.
    pub(crate) budget_claim: Option<crate::runtime::RuntimeBudgetEffectClaim>,
    /// Original unissued work, not a regenerated execution or another queue.
    pub(crate) budget_work: Option<Box<RuntimeAgentProviderPersistenceWork>>,
    /// Original reuse worker descriptor. Custody cannot reissue it.
    pub(crate) reuse_settlement_work: Option<Box<RuntimeAgentProviderPersistenceWork>>,
    pub(crate) budget_reoffer_queued: bool,
    pub(crate) budget_retry_after: Option<std::time::Instant>,
    /// Positive numeric denial for this exact unissued phase, not reader loss.
    pub(crate) budget_held: bool,
    /// The original approved metadata phase released its scheduler slot. Its
    /// reoffers may observe policy, but cannot claim until fair selection.
    pub(crate) budget_capacity_parked: bool,
    /// Deny-only notice watermarks, bounded by original phase ownership.
    pub(crate) budget_notice_projection: u64,
    pub(crate) budget_notice_root_policy: u64,
    /// One coalesced descriptor wake, including while a query owns the cell.
    /// Cleared by an up-to-date observation or a single original reoffer.
    pub(crate) budget_notice_pending: bool,
}

impl RuntimeAgentProviderPersistenceOwner {
    /// Checks immutable identity without treating a reported state as authority.
    pub(crate) fn matches_turn(&self, turn: &AgentTurnRecord) -> bool {
        self.turn.turn_id == turn.turn_id
            && self.turn.agent_id == turn.agent_id
            && self.turn.pane_id == turn.pane_id
            && self.turn.conversation_id == turn.conversation_id
    }
}

/// Clone-shared, single-use delivery identity for one persistence phase.
///
/// Claiming is permanent, including on validation or executor failure: replay
/// must never be inferred from absence of an outcome. Equality is allocation
/// identity and does not change when the worker claims it. This is an issuance
/// fence, not budget/permission authority or custody of partial results. Actor
/// retirement may permanently withdraw only an unclaimed phase; it cannot
/// cancel an issued worker or revoke individual actions inside that worker.
#[derive(Debug, Clone, Default)]
pub(crate) struct RuntimeProviderPersistenceIssuance(
    std::sync::Arc<std::sync::atomic::AtomicU8>,
    std::sync::Arc<ProviderPersistenceTiming>,
    #[cfg(test)]
    std::sync::Arc<std::sync::Mutex<Option<crate::storage::memory::MemoryContentionGate>>>,
);

#[derive(Debug)]
struct ProviderPersistenceTiming {
    queued: std::time::Instant,
    started: std::sync::OnceLock<std::time::Instant>,
    returned: std::sync::OnceLock<std::time::Instant>,
    retired: std::sync::atomic::AtomicBool,
    reader_stop: std::sync::OnceLock<std::sync::Arc<std::sync::atomic::AtomicBool>>,
    independent_read: std::sync::OnceLock<std::sync::Arc<std::sync::atomic::AtomicBool>>,
    terminal_read: std::sync::OnceLock<(Vec<mez_agent::TranscriptEntry>, u64)>,
    fork_spawn_route: std::sync::OnceLock<RuntimeForkSpawnRoute>,
    local_metadata_route: std::sync::OnceLock<RuntimeLocalMetadataRoute>,
    #[cfg(test)]
    fork_gate: std::sync::Mutex<Option<crate::runtime::control::OrderedForkTestGate>>,
}

impl Default for ProviderPersistenceTiming {
    fn default() -> Self {
        Self {
            queued: std::time::Instant::now(),
            started: Default::default(),
            returned: Default::default(),
            retired: Default::default(),
            reader_stop: Default::default(),
            independent_read: Default::default(),
            terminal_read: Default::default(),
            fork_spawn_route: Default::default(),
            local_metadata_route: Default::default(),
            #[cfg(test)]
            fork_gate: Default::default(),
        }
    }
}

/// Storage scope of one prepared actor-owned fork spawn. This does not carry
/// the checked snapshot or the one-use budget permit.
#[derive(Debug, Clone)]
pub(crate) struct RuntimeForkSpawnRoute {
    pub(crate) store: crate::storage::transcript::AgentTranscriptStore,
    pub(crate) source: Option<String>,
    pub(crate) child: String,
    pub(crate) action_id: String,
}

/// Exact next actor occurrence that needs no transcript read or mutation.
#[derive(Debug)]
pub(crate) enum RuntimeLocalMetadataRoute {
    Lookup(String),
    ForkReadRefused(String),
}

impl RuntimeLocalMetadataRoute {
    /// Validates the action in the immutable response descriptor.
    pub(crate) fn matches(&self, action: &mez_agent::AgentAction) -> bool {
        use mez_agent::AgentActionPayload as Payload;
        match self {
            Self::Lookup(id) => {
                action.id == *id
                    && matches!(
                        action.payload,
                        Payload::ListAgents { .. }
                            | Payload::McpServerSearch { .. }
                            | Payload::McpServerGet { .. }
                            | Payload::RequestSkills
                            | Payload::CallSkill { .. }
                    )
            }
            Self::ForkReadRefused(id) => {
                action.id == *id
                    && matches!(
                        action.payload,
                        Payload::SpawnAgent {
                            session_mode: Some(mez_agent::SubagentSessionMode::Fork),
                            ..
                        }
                    )
            }
        }
    }
}

impl RuntimeProviderPersistenceIssuance {
    /// Installs one pair of blocking holds for this original fork publication.
    #[cfg(test)]
    pub(crate) fn hold_ordered_fork_for_tests(
        &self,
        gate: crate::runtime::control::OrderedForkTestGate,
    ) {
        assert!(self.unclaimed() && self.1.fork_gate.lock().unwrap().replace(gate).is_none());
    }

    #[cfg(test)]
    pub(super) fn take_ordered_fork_gate(
        &self,
    ) -> Option<crate::runtime::control::OrderedForkTestGate> {
        self.1.fork_gate.lock().unwrap().take()
    }

    /// Sets the ordered writer's routing scope before this phase is queued.
    pub(super) fn bind_fork_spawn_route(&self, route: RuntimeForkSpawnRoute) {
        let _ = self.1.fork_spawn_route.set(route);
    }

    /// Returns descriptive scope only; issuance remains actor-owned.
    pub(crate) fn fork_spawn_route(&self) -> Option<&RuntimeForkSpawnRoute> {
        self.1.fork_spawn_route.get()
    }

    /// Captures the next transcript-independent action; this is not a grant.
    pub(super) fn bind_local_metadata_route(&self, route: RuntimeLocalMetadataRoute) {
        let _ = self.1.local_metadata_route.set(route);
    }

    /// Names the exact transcript-independent action selected by the actor.
    pub(crate) fn local_metadata_route(&self) -> Option<&RuntimeLocalMetadataRoute> {
        self.1.local_metadata_route.get()
    }

    #[cfg(test)]
    pub(crate) fn gate_memory_contention_for_tests(
        &self,
        gate: crate::storage::memory::MemoryContentionGate,
    ) {
        let mut slot = self.2.lock().unwrap();
        assert!(slot.is_none() && self.unclaimed());
        *slot = Some(gate);
    }

    #[cfg(test)]
    pub(crate) fn take_memory_contention_gate_for_tests(
        &self,
    ) -> Option<crate::storage::memory::MemoryContentionGate> {
        self.2.lock().unwrap().take()
    }

    pub(crate) fn claim(&self) -> bool {
        let claimed = self
            .0
            .compare_exchange(
                0,
                1,
                std::sync::atomic::Ordering::AcqRel,
                std::sync::atomic::Ordering::Acquire,
            )
            .is_ok();
        if claimed {
            self.1.started.get_or_init(std::time::Instant::now);
        }
        claimed
    }

    /// Observes exit of the original executor, not acceptance or durability.
    /// The caller must already own the single-use claim.
    pub(crate) fn observe_worker_return(&self) -> impl Drop + use<> {
        struct ReturnObservation(std::sync::Arc<ProviderPersistenceTiming>);
        impl Drop for ReturnObservation {
            fn drop(&mut self) {
                self.0.returned.get_or_init(std::time::Instant::now);
            }
        }
        ReturnObservation(self.1.clone())
    }

    /// Keeps only checked read data, never a continuation or a claim capability.
    pub(crate) fn retain_terminal_read(&self, history: &[mez_agent::TranscriptEntry], next: u64) {
        let _ = self.1.terminal_read.set((history.to_vec(), next));
    }

    /// Returns the result of this exact allocation, if the worker reached it.
    pub(crate) fn retained_terminal_read(&self) -> Option<(Vec<mez_agent::TranscriptEntry>, u64)> {
        self.1.terminal_read.get().cloned()
    }

    /// Wall-clock observations are diagnostic only; the actor owns expiry.
    pub(crate) fn timeout_progress(&self) -> String {
        let now = std::time::Instant::now();
        let returned = self.1.returned.get().copied();
        let started = self.1.started.get().copied();
        if let Some(started) = started {
            let queue_ms = started.saturating_duration_since(self.1.queued).as_millis();
            if let Some(returned) = returned {
                let worker_ms = returned.saturating_duration_since(started).as_millis();
                let delivery_ms = now.saturating_duration_since(returned).as_millis();
                format!(
                    "stage=awaiting_actor queue_ms={queue_ms} worker_ms={worker_ms} delivery_ms={delivery_ms}"
                )
            } else {
                let worker_ms = now.saturating_duration_since(started).as_millis();
                format!("stage=worker_running queue_ms={queue_ms} worker_ms={worker_ms}")
            }
        } else {
            let queue_ms = now.saturating_duration_since(self.1.queued).as_millis();
            format!("stage=awaiting_worker queue_ms={queue_ms}")
        }
    }

    /// Orders withdrawal against the original worker's single claim. An issued
    /// phase (1) remains issued; no failure/Stop can make it claimable again.
    /// Returns whether the phase is permanently withdrawn without issuance.
    pub(crate) fn withdraw(&self) -> bool {
        self.1
            .retired
            .store(true, std::sync::atomic::Ordering::Release);
        match self.0.compare_exchange(
            0,
            2,
            std::sync::atomic::Ordering::AcqRel,
            std::sync::atomic::Ordering::Acquire,
        ) {
            Ok(_) | Err(2) => true,
            Err(_) => false,
        }
    }

    /// Extends cancellation only to a bookkeeping lock wait, not to issued
    /// mutations, recovery under the acquired lease, or result delivery.
    pub(crate) fn bind_bookkeeping_stop(
        &self,
        stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
    ) {
        let _ = self.1.reader_stop.set(stop);
    }

    pub(crate) fn bookkeeping_lock_cancelled(&self) -> bool {
        use std::sync::atomic::Ordering::Acquire;
        self.1.retired.load(Acquire)
            || self
                .1
                .reader_stop
                .get()
                .is_some_and(|stop| stop.load(Acquire))
    }

    /// Attaches a deny-only actor fence to this exact lateral read offer.
    pub(crate) fn bind_independent_read(
        &self,
        changed: std::sync::Arc<std::sync::atomic::AtomicBool>,
    ) {
        let _ = self.1.independent_read.set(changed);
    }

    pub(crate) fn independent_read_invalidated(&self) -> Option<bool> {
        self.1
            .independent_read
            .get()
            .map(|changed| changed.load(std::sync::atomic::Ordering::Acquire))
    }

    pub(crate) fn withdrawn(&self) -> bool {
        self.0.load(std::sync::atomic::Ordering::Acquire) == 2
    }

    pub(crate) fn unclaimed(&self) -> bool {
        self.0.load(std::sync::atomic::Ordering::Acquire) == 0
    }

    /// Positive original worker claim; withdrawal never becomes issuance.
    pub(crate) fn claimed(&self) -> bool {
        self.0.load(std::sync::atomic::Ordering::Acquire) == 1
    }
}

impl PartialEq for RuntimeProviderPersistenceIssuance {
    fn eq(&self, other: &Self) -> bool {
        std::sync::Arc::ptr_eq(&self.0, &other.0)
    }
}

impl Eq for RuntimeProviderPersistenceIssuance {}

/// Identifies the consumer of one provider settlement phase. Actor phases
/// carry diagnostic snapshots that must never execute on the SQLite worker.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RuntimeProviderPersistencePhase {
    Worker,
    Config,
    Metadata,
}

/// Fork worker input and the original search destination carried back to
/// the actor. Neither can authorize child allocation from the worker.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RuntimeProviderForkRead {
    pub(crate) read: crate::runtime::control::RuntimeSubagentForkReadWork,
    pub(super) search_workspace: Option<Box<super::agent::SearchSuffixWorkspace>>,
}

/// Immutable descriptor for one provider settlement phase.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuntimeAgentProviderPersistenceWork {
    /// Original phase issuance; every cloned delivery shares this identity.
    pub(crate) issuance: RuntimeProviderPersistenceIssuance,
    /// Executor-boundary fault only: false before I/O, true after returned I/O
    /// but before its result is retained. Not a production scheduling control.
    #[cfg(test)]
    pub(crate) panic_at_effect_for_tests: Option<bool>,
    /// Required writer-ordered admission for one ordinary action. Descriptive
    /// usage reads and cloned work cannot transfer this cell into a grant.
    pub(crate) budget_claim: Option<crate::runtime::RuntimeBudgetEffectClaim>,
    /// Worker execution or claim-only actor handoff.
    pub(crate) phase: RuntimeProviderPersistencePhase,
    /// Running turn that owns every action in the execution.
    pub turn: AgentTurnRecord,
    /// Exact persistence settlement generation for rejecting late worker results.
    pub generation: u64,
    /// Effective model profile selected for this execution.
    pub model_profile: ModelProfile,
    /// Provider identity retained for trace and failure reporting.
    pub provider_id: String,
    /// Provider execution whose running memory and issue results need settling.
    pub execution: AgentTurnExecution,
    /// Fork-only read phase; later persistence actions must wait for actor spawn settlement.
    pub(crate) fork_read: Option<RuntimeProviderForkRead>,
    /// Terminal bookkeeping read; actor settlement waits for checked chronology.
    pub(crate) bookkeeping_read: Option<crate::runtime::RuntimeBookkeepingTranscriptReadWork>,
    /// Whether persistent-memory actions were enabled for this execution.
    pub memory_enabled: bool,
    /// Persistent-memory repository when memory actions are available.
    pub memory_store: Option<PersistentMemoryStore>,
    /// Runtime-visible memory scopes for this turn.
    pub memory_scopes: Vec<MemoryScope>,
    /// Default retention applied to memory records without an explicit expiry.
    pub memory_default_ttl_days: u64,
    /// Whether local issue actions were enabled for this execution.
    pub issues_enabled: bool,
    /// Local issue repository when issue actions are available.
    pub issue_store: Option<IssueStore>,
    /// Stable project key used by every issue action in this batch.
    pub issue_project: String,
    /// The original issue loop has started. Preserve its eligibility across
    /// returned failed results; this is not permission for another effect.
    pub(crate) issue_family_started: bool,
    /// Successful query fingerprints already observed during this logical turn.
    pub issue_query_freshness: std::collections::BTreeMap<String, String>,
    /// Non-persistence actions settled before the actor deferred SQLite work.
    pub actions_executed_before_persistence: usize,
    /// Terminal action results observed before the SQLite family boundary.
    pub settled_action_results_before_persistence: Vec<mez_agent::ActionResult>,
}

impl RuntimeAgentProviderPersistenceWork {
    /// Reports whether this descriptor returns to its original actor owner.
    pub(crate) fn is_actor_phase(&self) -> bool {
        self.phase != RuntimeProviderPersistencePhase::Worker
    }

    pub(crate) fn is_config_phase(&self) -> bool {
        self.phase == RuntimeProviderPersistencePhase::Config
    }

    pub(crate) fn is_metadata_phase(&self) -> bool {
        self.phase == RuntimeProviderPersistencePhase::Metadata
    }
}

/// Original persistence inputs carried back through the actor between actions.
/// These are captured destinations/scopes, not refreshed configuration or an
/// effect grant. Returning them cannot authorize another worker by itself.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RuntimeProviderPersistenceContext {
    pub(crate) memory_enabled: bool,
    pub(crate) memory_store: Option<PersistentMemoryStore>,
    pub(crate) memory_scopes: Vec<MemoryScope>,
    pub(crate) memory_default_ttl_days: u64,
    pub(crate) issues_enabled: bool,
    pub(crate) issue_store: Option<IssueStore>,
    pub(crate) issue_project: String,
    pub(crate) issue_family_started: bool,
}

/// Original returned executor error, retained by allocation alongside partial
/// results. Equality identifies the same captured failure, not equivalent text.
/// This is diagnostic custody, never a retry or continuation capability.
#[derive(Clone)]
pub(crate) struct RuntimeProviderPersistenceFailure {
    pub(crate) result_index: usize,
    pub(crate) error: std::sync::Arc<crate::error::MezError>,
}

impl std::fmt::Debug for RuntimeProviderPersistenceFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RuntimeProviderPersistenceFailure")
            .field("result_index", &self.result_index)
            .field("kind", &self.error.kind())
            .finish_non_exhaustive()
    }
}

impl PartialEq for RuntimeProviderPersistenceFailure {
    fn eq(&self, other: &Self) -> bool {
        self.result_index == other.result_index && std::sync::Arc::ptr_eq(&self.error, &other.error)
    }
}

impl Eq for RuntimeProviderPersistenceFailure {}

/// Actor-side metadata produced while settling provider persistence actions.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuntimeAgentProviderPersistenceOutcome {
    /// Original allocation, never reconstructed from reported IDs or text.
    pub(crate) issuance: RuntimeProviderPersistenceIssuance,
    /// Deny-only duplicate delivery marker: never consumes the original owner.
    pub(crate) duplicate_delivery: bool,
    /// Exact phase retired before its first worker claim; no I/O was issued.
    pub(crate) withdrawn_delivery: bool,
    /// Returned executor failure; preceding results remain real, later actions
    /// remain unissued. The actor retains this outcome without adopting/retrying.
    pub(crate) execution_failure: Option<RuntimeProviderPersistenceFailure>,
    /// Original action-phase inputs, absent for reads, duplicate/withdrawn work
    /// and returned executor errors. Only exact actor adoption may offer a next
    /// phase; this data is never a worker-side continuation or replay permit.
    pub(crate) context: Option<RuntimeProviderPersistenceContext>,
    /// Running turn that owned the validated persistence work.
    pub turn: AgentTurnRecord,
    /// Exact persistence settlement generation for rejecting late worker results.
    pub generation: u64,
    /// Effective model profile selected for this execution.
    pub model_profile: ModelProfile,
    /// Provider identity retained for trace and failure reporting.
    pub provider_id: String,
    /// Original execution retained until actor-owned family boundaries apply results.
    pub execution: AgentTurnExecution,
    /// Captured fork owner returned for actor freshness validation.
    pub(crate) fork_read: Option<RuntimeProviderForkRead>,
    /// Checked fork history or bounded diagnostic; never authorizes worker-side spawning.
    pub(crate) fork_snapshot:
        Option<std::result::Result<crate::runtime::control::RuntimeSubagentForkSnapshot, String>>,
    /// Exact captured history owner for terminal bookkeeping acceptance.
    pub(crate) bookkeeping_read: Option<crate::runtime::RuntimeBookkeepingTranscriptReadWork>,
    /// Checked turn rows and the store's next sequence, prepared without live runtime state.
    pub(crate) bookkeeping_history: Option<(Vec<mez_agent::TranscriptEntry>, u64)>,
    /// Memory results keyed by their original execution result indexes.
    pub memory_results: Vec<(usize, mez_agent::ActionResult)>,
    /// Issue results keyed by their original execution result indexes.
    pub issue_results: Vec<(usize, mez_agent::ActionResult)>,
    /// Final successful issue-query fingerprints after ordered batch execution.
    pub issue_query_freshness: std::collections::BTreeMap<String, String>,
    /// Whether an issue mutation changed selector-visible records.
    pub issue_records_changed: bool,
    /// Non-persistence actions settled before the actor deferred SQLite work.
    pub actions_executed_before_persistence: usize,
    /// Terminal action results observed before the SQLite family boundary.
    pub settled_action_results_before_persistence: Vec<mez_agent::ActionResult>,
}

/// Identifies the role of one runtime turn owned by a `/loop` command.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RuntimeAgentLoopTurnKind {
    /// A normal work iteration that should attempt to satisfy the original prompt.
    Work,
}

/// Identifies how `/loop` prepares the pane conversation for each work turn.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RuntimeAgentLoopMode {
    /// Run each iteration in the pane's current conversation.
    ReuseCurrentConversation,
    /// Run each iteration in a fresh transcript fork of the parent conversation.
    ForkEachIteration,
    /// Run each iteration in a fresh empty conversation with no parent fork context.
    NewEachIteration,
}

/// Parent macro action waiting for one logical `/loop` controller result.
///
/// Loop work turns are transient and receive a new turn id for every
/// iteration. This record therefore lives on the controller so parent
/// completion cannot be lost when an intermediate iteration settles.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuntimeAgentLoopCompletion {
    /// Parent macro orchestration turn waiting for the loop.
    pub parent_turn_id: String,
    /// Parent action that should receive the terminal loop result.
    pub parent_action_id: String,
    /// First loop work turn exposed as the logical macro step identifier.
    pub child_turn_id: String,
    /// Persistent macro child agent executing the loop.
    pub child_agent_id: String,
    /// Human-readable display name assigned to the macro child.
    pub child_display_name: Option<String>,
    /// Original parent accounting root, not the current iteration's binding.
    pub(crate) budget_root: Option<(String, String)>,
}

/// Original NoStore parent policy, independent of its copied work conversation.
/// This describes a saved source window only; it grants no execution rights.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RuntimeLoopNoStoreSource {
    pub(crate) conversation_id: Option<String>,
    pub(crate) entries: u64,
}

/// Runtime-owned state for one active `/loop` command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuntimeAgentLoopState {
    /// Stable identity shared by every work turn in this logical loop.
    pub loop_id: String,
    /// Unix timestamp when the logical loop operation started.
    ///
    /// Each work iteration retains its own turn timestamp and deadline for
    /// execution policy, while user-facing elapsed time spans the full loop.
    pub operation_started_at_unix_seconds: u64,
    /// Pane whose visible agent shell invoked and presents the loop.
    pub invoking_pane_id: String,
    /// Pane that currently executes loop work turns.
    pub execution_pane_id: String,
    /// Original user prompt supplied after `/loop`.
    pub original_prompt: String,
    /// Optional semantic completion goal evaluated by the model after each
    /// work iteration instead of using the default patch-emission heuristic.
    pub goal: Option<String>,
    /// Conversation preparation mode for loop-owned work turns.
    pub mode: RuntimeAgentLoopMode,
    /// Parent conversation id restored after fresh loop iterations and used as
    /// the fork source when applicable.
    pub parent_conversation_id: String,
    /// Exact parent's immutable native workspace and instruction discovery,
    /// captured before ephemeral rebinding. This is contextual/launch data,
    /// never filesystem or cleanup authority.
    pub parent_native_directory: Option<mez_agent::AgentNativeWorkingDirectory>,
    /// Ephemeral conversation installed by this controller's latest successful
    /// work binding. History/source labels cannot substitute for this identity.
    pub work_conversation_id: Option<String>,
    /// Durable parent transcript count to restore after ephemeral loop forks.
    pub parent_transcript_entries: u64,
    /// Frozen logical archive frontier, independent of retained replay rows.
    pub parent_transcript_high_water: u64,
    /// Actual typed source captured before a forked NoStore iteration binds.
    /// This in-memory value is never reconstructed from the numeric frontier.
    pub(crate) parent_frozen_replay: Option<crate::runtime::control::RuntimeFrozenReplayHistory>,
    /// Original legacy projection for isolated iterations, with no invented
    /// typed head and no subsequent reads of the parent's later archive.
    pub(crate) parent_legacy_history: Option<crate::runtime::commands::RuntimeLoopHistory>,
    /// Restoring an unsaved parent must preserve its policy and original source.
    pub(crate) parent_no_store_source: Option<RuntimeLoopNoStoreSource>,
    /// Immutable action catalog captured from the durable parent conversation.
    ///
    /// Ephemeral loop iterations clear their pane-local catalog as a new
    /// session boundary. The controller retains this parent snapshot so
    /// restoring the durable conversation never recaptures live configuration.
    pub parent_allowed_actions: mez_agent::AllowedActionSet,
    /// Frozen parent identity restored without allocating an ephemeral name.
    pub parent_display_name: Option<String>,
    /// Prompt-cache lineage to retain while rebinding forked loop iterations.
    pub parent_prompt_cache_lineage_id: Option<String>,
    /// One-based work iteration currently being evaluated or executed.
    pub iteration: usize,
    /// Whether the current work iteration has emitted any semantic
    /// `apply_patch` action before settling.
    pub emitted_apply_patch: bool,
    /// Maximum number of work iterations allowed before the loop stops.
    pub max_iterations: usize,
    /// Routed parent turn that owns final handoff and presentation, when any.
    pub routed_parent_turn_id: Option<String>,
    /// Routed worker profile pinned across internal loop iterations, when any.
    pub routed_worker_profile: Option<ModelProfile>,
    /// Parent macro action settled once when the controller terminates.
    pub completion: Option<RuntimeAgentLoopCompletion>,
}

/// Metadata attached to a loop-owned agent turn.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuntimeAgentLoopTurn {
    /// Stable identity of the logical loop that owns this turn.
    pub loop_id: String,
    /// Pane that executes this loop-owned turn.
    pub pane_id: String,
    /// Role this turn plays in the loop controller.
    pub kind: RuntimeAgentLoopTurnKind,
    /// One-based work iteration associated with this turn.
    pub iteration: usize,
}

/// One loop continuation awaiting its predecessor turn's settlement.
///
/// Terminal-result delivery settles a loop-owned work turn before the pane
/// shell releases its running-turn slot. Fork and new iterations bind a fresh
/// ephemeral conversation, and that lower binding refuses to switch while a
/// turn is still running, so the controller records the pending iteration here
/// and the authoritative completion path performs the transition.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuntimeAgentLoopContinuation {
    /// Stable identity of the logical loop that owns the pending iteration.
    pub loop_id: String,
    /// Pane that will execute the pending loop work turn.
    pub pane_id: String,
    /// One-based iteration the pending work turn will execute.
    pub iteration: usize,
}

/// Existing continuation custody while its original conversation settles.
/// The source pins ownership only: it has no permit and never executes a read.
/// Read inputs are recaptured after settlement, under the same immutable fences.
#[derive(Debug, Clone)]
pub(crate) struct RuntimeDeferredLoopContinuation {
    pub(crate) continuation: RuntimeAgentLoopContinuation,
    pub(crate) source: Option<crate::runtime::commands::LoopSourceWork>,
}

/// Result of consuming one terminal loop-owned work turn.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RuntimeAgentLoopSettlement {
    /// The terminal turn was not owned by a logical loop.
    NotOwned,
    /// Patch work scheduled the next iteration in the same logical loop.
    Continued,
    /// The logical loop terminated and released any parent completion join.
    Terminal {
        /// Parent macro completion retained until terminal result delivery.
        completion: Option<RuntimeAgentLoopCompletion>,
    },
}

/// Original publication store and imported source retained by one logical job.
/// An explicit missing store stays missing through retries and replacement.
#[derive(Debug, Clone)]
pub(crate) struct RuntimeCompactionSourceOwner {
    /// Original storage handle, never looked up again from installation state.
    pub(crate) store: Option<crate::storage::transcript::AgentTranscriptStore>,
    /// Original history read that supplied imported canonical occurrences.
    pub(crate) history: Option<std::sync::Arc<crate::runtime::control::RuntimeAgentHistorySource>>,
}

/// Provider-backed conversation compaction queued outside the actor.
///
/// The actor keeps pane state serialized while provider I/O runs in a worker.
/// This task carries the deterministic request and transcript-retention
/// metadata needed to finish compaction once a model response returns.
#[derive(Debug, Clone)]
pub struct RuntimeAgentCompactionTask {
    /// Original native budget subject, preserved across retries and rebinding.
    pub(crate) budget_capture:
        Option<super::agent::token_budget::auxiliary::RuntimeBudgetAuxiliaryCapture>,
    /// Original source/store capture; once present even missing storage is frozen.
    pub(crate) source_owner: Option<std::sync::Arc<RuntimeCompactionSourceOwner>>,
    /// Exact canonical prefix frozen before rendering the actual provider input.
    pub(crate) replay_source: Option<std::sync::Arc<crate::runtime::RuntimeCompactionReplaySource>>,
    /// Unique queued/claimed task generation used to reject stale worker outcomes.
    pub task_generation: u64,
    /// Transport retries consumed by this logical auxiliary operation.
    pub transport_retry_attempts: u64,
    /// Pending supervised backoff; a held task cannot be dispatched or claimed.
    pub transport_retry_delay_ms: Option<u64>,
    /// Frozen project provenance of this model request, retained across retries.
    pub(crate) accounting_origin: crate::storage::token_usage::AccountingOrigin,
    /// Logical compaction epoch retained across recursive and retry generations.
    pub compaction_epoch: u64,
    /// Pane whose visible status should remain `compacting`.
    pub pane_id: String,
    /// Conversation being summarized.
    pub conversation_id: String,
    /// User-visible source such as `manual` or `auto`.
    pub source: String,
    /// Active physical raw-row count before compaction, including pending rows.
    pub transcript_entries: u64,
    /// Physical transcript rows represented by the selected compactor source.
    pub summarized_entries: usize,
    /// Active model profile name used for the compactor request.
    pub model_profile_name: String,
    /// Active model profile copied for completion metadata.
    pub model_profile: ModelProfile,
    /// Summary inference only. Intentional raw omission constructs no model request.
    pub request: Option<ModelRequest>,
    /// Running turn to requeue after this compaction completes.
    pub resume_turn_id: Option<String>,
    /// Resolved wire shape captured at claim for context-limit retry sizing.
    pub compaction_request_shape: Option<(
        mez_agent::ProviderApiCompatibility,
        std::collections::BTreeMap<String, String>,
        bool,
    )>,
}

/// Identifies why one active-turn context compaction was requested.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RuntimeActiveTurnCompactionTrigger {
    /// Recovery after a provider authoritatively rejected the submitted request.
    ProviderContextLimit {
        /// Bounded provider retry attempt resumed after compaction.
        attempt: u32,
    },
    /// Proactive compaction after an execution response reports input at or
    /// above the configured threshold.
    ObservedInputLimit {
        /// Provider-reported total input tokens for the execution request.
        observed_input_tokens: u64,
        /// Explicit configured input-token cap.
        max_input_tokens: usize,
    },
}

/// Claimed model compaction dispatch owned by an async provider worker.
#[derive(Debug, Clone)]
pub struct RuntimeAgentCompactionDispatch {
    /// Original account and actual binding holder retained until request retirement.
    pub(crate) budget_owner: Option<super::RuntimeBudgetRequestOwner>,
    /// Actual reply-value custody, independent of the original expense owner.
    pub(crate) delivery: super::RuntimeCompactionDispatchDelivery,
    /// Compaction task metadata and provider request.
    pub task: RuntimeAgentCompactionTask,
    /// Provider used to execute the compaction request.
    pub provider: RuntimeAgentProviderDispatchProvider,
    /// Non-secret provider options used to estimate the exact retry request shape.
    pub provider_options: std::collections::BTreeMap<String, String>,
    /// Wire streaming choice used for the claimed request and its retry.
    pub stream: bool,
}

/// Provider-backed durable memory generation queued outside the actor.
///
/// The actor owns command validation and state mutation while provider I/O runs
/// in a worker. This task carries the deterministic request and memory metadata
/// needed to persist generated records once a model response returns.
#[derive(Debug, Clone)]
pub struct RuntimeAgentRememberTask {
    /// Original native budget subject, never borrowed from a later pane binding.
    pub(crate) budget_capture:
        Option<super::agent::token_budget::auxiliary::RuntimeBudgetAuxiliaryCapture>,
    /// Pane whose visible status should remain `memorizing`.
    pub pane_id: String,
    /// Original conversation, independent of later pane rebinding.
    pub(crate) conversation_id: String,
    /// Frozen project provenance of this model request.
    pub(crate) accounting_origin: crate::storage::token_usage::AccountingOrigin,
    /// Stable observation namespace for this memory request.
    pub(crate) observation_id: String,
    /// Active model profile name used for the memory request.
    pub model_profile_name: String,
    /// Active model profile copied for completion metadata.
    pub model_profile: ModelProfile,
    /// Durable scope selected when the command was queued.
    pub scope: MemoryScope,
    /// Provider request submitted by the async memory worker.
    pub request: ModelRequest,
}

/// Retains the exact proposal when the store cannot confirm its disposition.
#[derive(Debug)]
pub(crate) struct RuntimeUncertainRememberWrite {
    pub(crate) observation_id: String,
    pub(crate) conversation_id: String,
    pub(crate) store: PersistentMemoryStore,
    pub(crate) records: Vec<mez_agent::memory::MemoryRecord>,
    pub(crate) error: crate::MezError,
    pub(crate) rollback_error: Option<crate::MezError>,
}

/// Claimed model memory dispatch owned by an async provider worker.
#[derive(Debug, Clone)]
pub struct RuntimeAgentRememberDispatch {
    /// Original account and actual binding holder retained until request retirement.
    pub(crate) budget_owner: Option<super::RuntimeBudgetRequestOwner>,
    /// Original budgeted dispatch's pre-poll producer registration.
    pub(crate) delivery: Option<super::RuntimeCompactionDispatchDelivery>,
    /// Remember task metadata and provider request.
    pub task: RuntimeAgentRememberTask,
    /// Provider used to execute the memory-generation request.
    pub provider: RuntimeAgentProviderDispatchProvider,
}

/// Provider-backed generated session-title task queued outside the actor.
///
/// Title generation is a side channel: the actor owns admission, the attempt
/// limit, settlement, and cancellation while the bounded provider request runs
/// in an async worker. The task never references a turn, action, or transcript
/// entry, so generating a title cannot create or mutate turn machinery.
#[derive(Debug, Clone)]
pub struct RuntimeAgentSessionTitleTask {
    /// Original native budget subject, retained independently of title presentation.
    pub(crate) budget_capture:
        Option<super::agent::token_budget::auxiliary::RuntimeBudgetAuxiliaryCapture>,
    /// Exact pending dispatch, preserved on no-I/O rollback and renewed for retry.
    /// This is a source fence, never an accounting owner or execution authority.
    pub dispatch_id: String,
    /// Unique issued attempt; assigned only when a worker claims this request.
    pub attempt_id: String,
    /// Immutable origin captured with the frozen title request.
    pub(crate) accounting_origin: crate::storage::token_usage::AccountingOrigin,
    /// Original pane-root identity, preventing late expense from reaching a replacement.
    pub(crate) pane_process: Option<crate::runtime::processes::RuntimePaneProcessIdentity>,
    /// Conversation whose display title is being generated.
    pub conversation_id: String,
    /// Pane that owns the conversation, retained for status and trace output.
    pub pane_id: String,
    /// Agent identity copied into the bounded title request.
    pub agent_id: String,
    /// Model profile name selected for the title request.
    pub model_profile_name: String,
    /// Model profile used to build and report the bounded title request.
    pub model_profile: ModelProfile,
    /// Bounded, tool-free title request built by the mez-agent title builder.
    pub request: ModelRequest,
}

/// Claimed generated session-title dispatch owned by an async provider worker.
#[derive(Debug, Clone)]
pub struct RuntimeAgentSessionTitleDispatch {
    /// Original account and actual binding holder retained until request retirement.
    pub(crate) budget_owner: Option<super::RuntimeBudgetRequestOwner>,
    /// Title task metadata and bounded provider request.
    pub task: RuntimeAgentSessionTitleTask,
    /// Provider used to execute the title request.
    pub provider: RuntimeAgentProviderDispatchProvider,
}

/// One claimed generated session-title task together with its worker lease.
///
/// A claimed title task leaves the pending queue, so the lease is what makes a
/// lost worker observable: the provider poll timer reaps an expired claim, and an
/// expired claim would otherwise hold a concurrency slot for the life of the
/// process.
#[derive(Debug, Clone)]
pub struct RuntimeAgentSessionTitleClaim {
    /// Title task metadata and bounded provider request.
    pub task: RuntimeAgentSessionTitleTask,
    /// Original nonwriting hold; never a separate queued task or expense owner.
    pub(crate) budget_wait: Option<super::agent::token_budget::title_wait::TitleWait>,
    /// Revoked before removing this exact publication claim, including rollback.
    pub(crate) budget_fence: super::agent::token_budget::claim_fence::AuxiliaryClaimFence,
    /// Unix milliseconds at which this claim was installed.
    pub claimed_at_unix_ms: u64,
    /// Worker lease applied to this claim.
    pub timeout_ms: u64,
}
