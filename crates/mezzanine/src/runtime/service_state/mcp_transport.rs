//! Runtime-owned MCP transport state and retry reporting.

use super::{
    AuthStore, HookEvent, HookFailureKind, McpServerStatus, McpStartupPlan, McpStdioConnection,
    McpToolCallPlan, McpToolCallResponse, MezError, Result, execute_streamable_http_exchange,
    mcp_tools_call_operation,
};
use secrecy::ExposeSecret;
use std::collections::BTreeMap;

/// Immutable external I/O needed before an agent provider task can be claimed.
///
/// The runtime actor prepares this value from serialized state, then an async
/// worker performs credential refresh and MCP discovery without holding the
/// actor. The resulting outcome returns every live transport to actor ownership.
pub(crate) struct RuntimeAgentProviderPreparationWork {
    /// Original membership publication in the existing external preparation lane.
    pub(crate) budget_membership:
        Option<crate::runtime::agent::token_budget::RuntimeBudgetMembershipWork>,
    /// Exclusive writer work for one provider-side readiness probe.
    pub(crate) budget_readiness: Option<Box<crate::runtime::RuntimeBudgetNativeClaimWork>>,
    /// Registered project snapshot to qualify on the blocking worker, not the actor.
    pub(crate) accounting_projects: Option<(
        crate::storage::token_usage::TokenUsageStore,
        Vec<crate::security::project::ProjectTrustRecord>,
    )>,
    /// Configured MCP startup plans that still require discovery.
    pub(crate) mcp_plans: Vec<McpStartupPlan>,
    /// Whether this explicit preparation path admits stdio process startup.
    pub(crate) allow_stdio: bool,
    /// Environment used to resolve configured MCP transport inputs.
    pub(crate) environment: BTreeMap<String, String>,
    /// Optional credential store shared by provider and authenticated MCP setup.
    pub(crate) auth_store: Option<AuthStore>,
    /// Proactive OpenAI credential refresh leeway.
    pub(crate) provider_auth_refresh_leeway_seconds: u64,
    /// Deduplicated configured auth profiles eligible for ChatGPT credential refresh.
    pub(crate) provider_auth_refresh_profiles: Vec<String>,
    /// Whether this preparation pass should refresh provider credentials.
    pub(crate) refresh_provider_credential: bool,
    /// Number of MCP servers considered by this preparation pass.
    pub(crate) attempted_mcp_servers: usize,
    /// Sole caller witness; cancellation releases this independently of work.
    pub(crate) budget_preparation_observer: Option<std::sync::Arc<()>>,
    /// Sole physical work/result witness, moved through the blocking closure.
    pub(crate) budget_preparation_worker: Option<std::sync::Arc<()>>,
    /// Deterministic fixture notification from inside the actual blocking job.
    #[cfg(test)]
    pub(crate) budget_test_worker_started: Option<tokio::sync::oneshot::Sender<()>>,
}

impl RuntimeAgentProviderPreparationWork {
    /// Auxiliary membership uses the same supervised preparation operation,
    /// without credential refresh, MCP discovery or unrelated executable work.
    pub(crate) fn budget_only(
        membership: crate::runtime::agent::token_budget::RuntimeBudgetMembershipWork,
    ) -> Self {
        let mut work = Self::without_external_io();
        work.budget_membership = Some(membership);
        work
    }

    /// A readiness claim is not permission to start credential or MCP work.
    pub(crate) fn readiness_only(
        claim: Box<crate::runtime::RuntimeBudgetNativeClaimWork>,
        observer: std::sync::Arc<()>,
    ) -> Self {
        let mut work = Self::without_external_io();
        work.budget_readiness = Some(claim);
        work.budget_preparation_observer = Some(observer);
        work
    }

    fn without_external_io() -> Self {
        Self {
            budget_membership: None,
            budget_readiness: None,
            accounting_projects: None,
            mcp_plans: Vec::new(),
            allow_stdio: false,
            environment: BTreeMap::new(),
            auth_store: None,
            provider_auth_refresh_leeway_seconds: 0,
            provider_auth_refresh_profiles: Vec::new(),
            refresh_provider_credential: false,
            attempted_mcp_servers: 0,
            budget_preparation_observer: None,
            budget_preparation_worker: None,
            #[cfg(test)]
            budget_test_worker_started: None,
        }
    }
}

/// External preparation result returned to the serialized runtime actor.
pub(crate) struct RuntimeAgentProviderPreparationOutcome {
    /// Exact returned accounting publication owner and outcome.
    pub(crate) budget_membership:
        Option<crate::runtime::agent::token_budget::RuntimeBudgetMembershipOutcome>,
    /// A probe-only outcome must never fall through to inference admission.
    pub(crate) budget_readiness: Option<
        std::result::Result<
            Box<crate::runtime::RuntimeBudgetNativeClaim>,
            crate::runtime::RuntimeBudgetActivityFailure,
        >,
    >,
    /// Mapping result retains exact repository ownership; failure means unavailable.
    pub(crate) accounting_projects: Option<(
        crate::storage::token_usage::TokenUsageStore,
        Vec<crate::security::project::ProjectTrustRecord>,
        Result<Vec<crate::storage::token_usage::AccountingProjectRecord>>,
    )>,
    /// Per-server MCP discovery results, including successful live transports.
    pub(crate) mcp: Vec<RuntimeMcpDiscoveryOutcome>,
    /// Provider credential refresh failure, if refresh could not complete.
    pub(crate) provider_refresh_error: Option<MezError>,
    /// Number of MCP servers considered by this preparation pass.
    pub(crate) attempted_mcp_servers: usize,
    /// Drop after membership: losing an outcome is not an acknowledgement.
    pub(crate) _budget_preparation_observer: Option<std::sync::Arc<()>>,
    /// Last field: all returned publication holders retire before this witness.
    pub(crate) _budget_preparation_worker: Option<std::sync::Arc<()>>,
}

/// Result of discovering one configured MCP server outside the runtime actor.
pub(crate) struct RuntimeMcpDiscoveryOutcome {
    /// Stable configured server identity.
    pub(crate) server_id: String,
    /// Successful discovered tools and transport, or the discovery failure.
    pub(crate) result: Result<RuntimeMcpDiscoverySuccess>,
}

/// Successful MCP discovery state ready to return to actor ownership.
pub(crate) struct RuntimeMcpDiscoverySuccess {
    /// Tools advertised by the server during initialization.
    pub(crate) tools: Vec<mez_agent::mcp::McpDiscoveredTool>,
    /// Optional model-safe server guidance returned during initialization.
    pub(crate) instructions: Option<String>,
    /// Live transport retained for subsequent actor-approved MCP calls.
    pub(crate) transport: RuntimeMcpTransport,
}

/// Carries Runtime Mcp Transport Set state for this subsystem.
///
/// The type keeps related data explicit so callers can inspect and move
/// structured runtime state without parsing display text.
#[derive(Default)]
pub(crate) struct RuntimeMcpTransportSet {
    /// Stores the transports value for this data structure.
    ///
    /// The field is part of the structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub(crate) transports: BTreeMap<String, RuntimeMcpTransport>,
}

/// Carries Runtime Mcp Retry Report state for this subsystem.
///
/// The type keeps related data explicit so callers can inspect and move
/// structured runtime state without parsing display text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RuntimeMcpRetryReport {
    /// Stores the server id value for this data structure.
    ///
    /// The field is part of the structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub(crate) server_id: String,
    /// Stores the previous status value for this data structure.
    ///
    /// The field is part of structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub(crate) previous_status: McpServerStatus,
    /// Stores the status value for this data structure.
    ///
    /// The field is part of the structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub(crate) status: McpServerStatus,
    /// Stores the retryable before retry value for this data structure.
    ///
    /// The field is part of structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub(crate) retryable_before_retry: bool,
    /// Stores the rediscovered value for this data structure.
    ///
    /// The field is part of the structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub(crate) rediscovered: bool,
    /// Stores the tools value for this data structure.
    ///
    /// The field is part of structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub(crate) tools: usize,
    /// Stores the reason value for this data structure.
    ///
    /// The field is part of the structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub(crate) reason: Option<String>,
}

impl RuntimeMcpRetryReport {
    /// Runs the previous status name operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    pub(crate) fn previous_status_name(&self) -> &'static str {
        runtime_mcp_status_name(self.previous_status)
    }

    /// Runs the status name operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    pub(crate) fn status_name(&self) -> &'static str {
        runtime_mcp_status_name(self.status)
    }
}

/// Carries Runtime Mcp Transport state for this subsystem.
///
/// The type keeps related data explicit so callers can inspect and move
/// structured runtime state without parsing display text.
pub(crate) enum RuntimeMcpTransport {
    /// Represents the Stdio case for this enumeration.
    ///
    /// Callers use this variant to describe one explicit state or command path
    /// without relying on stringly typed status values.
    Stdio(McpStdioConnection),
    /// Represents the Streamable Http case for this enumeration.
    ///
    /// Callers use this variant to describe one explicit state or command path
    /// without relying on stringly typed status values.
    StreamableHttp(RuntimeHttpMcpTransportState),
}

/// Carries Runtime Http Mcp Transport State state for this subsystem.
///
/// The type keeps related data explicit so callers can inspect and move
/// structured runtime state without parsing display text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RuntimeHttpMcpTransportState {
    /// Stores the startup plan value for this data structure.
    ///
    /// The field is part of the structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub(crate) startup_plan: McpStartupPlan,
    /// Stores the session id value for this data structure.
    ///
    /// The field is part of structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub(crate) session_id: Option<String>,
    /// Stores the next request id value for this data structure.
    ///
    /// The field is part of the structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub(crate) next_request_id: u64,
}

/// Carries Runtime Hook Pipeline Block state for this subsystem.
///
/// The type keeps related data explicit so callers can inspect and move
/// structured runtime state without parsing display text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RuntimeHookPipelineBlock {
    /// Stores the hook id value for this data structure.
    ///
    /// The field is part of the structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub(crate) hook_id: String,
    /// Stores the event value for this data structure.
    ///
    /// The field is part of structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub(crate) event: HookEvent,
    /// Stores the failure kind value for this data structure.
    ///
    /// The field is part of the structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub(crate) failure_kind: HookFailureKind,
    /// Stores the message value for this data structure.
    ///
    /// The field is part of structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub(crate) message: String,
}

impl RuntimeMcpTransportSet {
    /// Runs the clear operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    pub(crate) fn clear(&mut self) {
        self.transports.clear();
    }

    /// Runs the clear counted operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    pub(crate) fn clear_counted(&mut self) -> usize {
        let count = self.transports.len();
        self.clear();
        count
    }

    /// Runs the insert stdio operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    pub(crate) fn insert_stdio(&mut self, server_id: String, connection: McpStdioConnection) {
        self.transports
            .insert(server_id, RuntimeMcpTransport::Stdio(connection));
    }

    /// Runs the insert streamable http operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    pub(crate) fn insert_streamable_http(
        &mut self,
        server_id: String,
        state: RuntimeHttpMcpTransportState,
    ) {
        self.transports
            .insert(server_id, RuntimeMcpTransport::StreamableHttp(state));
    }

    /// Runs the remove operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    pub(crate) fn remove(&mut self, server_id: &str) {
        self.transports.remove(server_id);
    }

    /// Transfers one server transport to an external worker.
    pub(crate) fn take(&mut self, server_id: &str) -> Option<RuntimeMcpTransport> {
        self.transports.remove(server_id)
    }

    /// Restores one server transport after external worker completion.
    pub(crate) fn insert(&mut self, server_id: String, transport: RuntimeMcpTransport) {
        self.transports.insert(server_id, transport);
    }

    /// Runs the call tool operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    #[allow(
        dead_code,
        reason = "retained for direct synchronous MCP service adapters"
    )]
    pub(crate) fn call_tool(
        &mut self,
        plan: &McpToolCallPlan,
        _environment: &BTreeMap<String, String>,
    ) -> Result<McpToolCallResponse> {
        Err(MezError::invalid_state(format!(
            "MCP server `{}` requires the async runtime tool execution path",
            plan.server_id
        )))
    }

    /// Runs the call tool async operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    pub(crate) async fn call_tool_async(
        &mut self,
        plan: &McpToolCallPlan,
        environment: &BTreeMap<String, String>,
        auth_store: Option<&AuthStore>,
    ) -> Result<McpToolCallResponse> {
        let transport = self.transports.get_mut(&plan.server_id).ok_or_else(|| {
            MezError::invalid_state(format!(
                "MCP server `{}` has no owned runtime transport",
                plan.server_id
            ))
        })?;
        match transport {
            RuntimeMcpTransport::Stdio(connection) => {
                connection.call_tool(plan).await.map_err(MezError::from)
            }
            RuntimeMcpTransport::StreamableHttp(state) => {
                let request_id = state.next_request_id;
                state.next_request_id = state.next_request_id.saturating_add(1);
                let operation = mcp_tools_call_operation(request_id, plan)?;
                let oauth_token = match &state.startup_plan.transport {
                    mez_agent::mcp::McpStartupTransportPlan::StreamableHttp {
                        url,
                        bearer_token_env,
                        ..
                    } if bearer_token_env.is_none() => auth_store
                        .map(|store| {
                            store.mcp_access_token_for_url_if_configured(&plan.server_id, url)
                        })
                        .transpose()?
                        .flatten(),
                    _ => None,
                };
                let response = match execute_streamable_http_exchange(
                    &state.startup_plan,
                    environment,
                    operation.request_body(),
                    Some(operation.request_id()),
                    operation.timeout_ms(),
                    state.session_id.as_deref(),
                    oauth_token.as_ref().map(ExposeSecret::expose_secret),
                )
                .await
                {
                    Ok(response) => response,
                    Err(error)
                        if error.kind() == mez_mcp_transport::McpTransportErrorKind::Forbidden
                            && oauth_token.is_some() =>
                    {
                        let Some(auth_store) = auth_store else {
                            return Err(MezError::from(error));
                        };
                        if auth_store.mcp_refresh_token(&plan.server_id)?.is_none() {
                            return Err(MezError::from(error));
                        }
                        auth_store
                            .refresh_mcp_oauth_credential_for_server_async(&plan.server_id)
                            .await?;
                        let url = match &state.startup_plan.transport {
                            mez_agent::mcp::McpStartupTransportPlan::StreamableHttp {
                                url, ..
                            } => url,
                            _ => {
                                return Err(MezError::invalid_state(
                                    "MCP OAuth refresh requires an HTTP transport",
                                ));
                            }
                        };
                        let refreshed_token = auth_store
                            .mcp_access_token_for_url_if_configured(&plan.server_id, url)?
                            .ok_or_else(|| {
                                MezError::invalid_state(
                                    "MCP OAuth refresh completed without stored auth metadata",
                                )
                            })?;
                        execute_streamable_http_exchange(
                            &state.startup_plan,
                            environment,
                            operation.request_body(),
                            Some(operation.request_id()),
                            operation.timeout_ms(),
                            state.session_id.as_deref(),
                            Some(refreshed_token.expose_secret()),
                        )
                        .await
                        .map_err(MezError::from)?
                    }
                    Err(error) => return Err(MezError::from(error)),
                };
                if response.session_id.is_some() {
                    state.session_id = response.session_id.clone();
                }
                Ok(operation.parse_response(&response.protocol_body)?)
            }
        }
    }
}

/// Runs the runtime mcp status name operation for this subsystem.
///
/// The function keeps parsing, state changes, and error propagation in
/// the owning module so callers receive typed results instead of relying
/// on duplicated control-flow logic.
pub(super) fn runtime_mcp_status_name(status: McpServerStatus) -> &'static str {
    match status {
        McpServerStatus::Configured => "configured",
        McpServerStatus::Starting => "starting",
        McpServerStatus::Available => "available",
        McpServerStatus::Unavailable => "unavailable",
        McpServerStatus::Blacklisted => "blacklisted",
        McpServerStatus::Failed => "failed",
    }
}

impl std::fmt::Debug for RuntimeMcpTransportSet {
    /// Runs the fmt operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RuntimeMcpTransportSet")
            .field("server_count", &self.transports.len())
            .finish()
    }
}
