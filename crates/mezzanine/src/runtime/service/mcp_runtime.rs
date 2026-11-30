//! MCP registry access, retry, discovery, and initialization event handling.

use super::mcp_helpers::{
    RuntimeMcpInitializationCounts, runtime_mcp_discovery_message,
    runtime_mcp_pending_discovery_server_ids, runtime_mcp_server_has_live_auth_recovery,
    runtime_mcp_server_needs_live_auth_rediscovery, runtime_mcp_server_word,
    runtime_mcp_service_status_name, runtime_mcp_tool_word,
};
use super::{
    BTreeMap, EventKind, McpRegistry, McpServerStatus, McpStartupTransportPlan, MezError, Result,
    RuntimeHttpMcpTransportState, RuntimeMcpRetryReport, RuntimeSessionService,
    current_unix_seconds, discover_streamable_http_mcp_server_with_auth_token, json_escape,
    spawn_stdio_mcp_connection,
};
use crate::integrations::mcp::{McpToolDiscoveryDeadline, combine_mcp_discovery_retirement_error};
use crate::runtime::{
    RuntimeAgentProviderPreparationOutcome, RuntimeAgentProviderPreparationWork,
    RuntimeMcpDiscoveryOutcome, RuntimeMcpDiscoverySuccess, RuntimeMcpTransport,
};

/// Resolves the credential record that one configured provider contributes to
/// proactive ChatGPT refresh work.
fn provider_auth_refresh_identity(provider: &mez_agent::ProviderConfig) -> String {
    if provider.auth_profile == "default" {
        provider.provider_id.clone()
    } else {
        provider.auth_profile.clone()
    }
}

impl RuntimeSessionService {
    /// Executes provider preparation I/O outside the serialized runtime actor.
    ///
    /// Every successful MCP connection is retained in the returned outcome so
    /// the actor can restore exclusive transport ownership before claiming the
    /// provider task. Discovery failures are isolated to their server.
    pub(crate) async fn execute_agent_provider_preparation(
        mut work: RuntimeAgentProviderPreparationWork,
    ) -> RuntimeAgentProviderPreparationOutcome {
        if let Some(claim) = work.budget_readiness.take() {
            let budget_preparation_worker = work.budget_preparation_worker.take();
            let failure = claim.failure_capture();
            let (result, worker) = match tokio::task::spawn_blocking(move || {
                (claim.execute(), budget_preparation_worker)
            })
            .await
            {
                Ok((claim, worker)) => (Ok(claim), worker),
                Err(_) => (Err(failure), None),
            };
            return RuntimeAgentProviderPreparationOutcome {
                budget_membership: None,
                budget_readiness: Some(result),
                accounting_projects: None,
                mcp: Vec::new(),
                provider_refresh_error: None,
                attempted_mcp_servers: 0,
                _budget_preparation_observer: work.budget_preparation_observer.take(),
                _budget_preparation_worker: worker,
            };
        }
        // MCP and auth have large adapter futures. Do not embed them in the
        // readiness writer future or in its callers' retained state.
        Box::pin(Self::execute_ordinary_agent_provider_preparation(work)).await
    }

    async fn execute_ordinary_agent_provider_preparation(
        work: RuntimeAgentProviderPreparationWork,
    ) -> RuntimeAgentProviderPreparationOutcome {
        let RuntimeAgentProviderPreparationWork {
            budget_membership,
            budget_readiness: _,
            accounting_projects,
            mcp_plans,
            allow_stdio,
            environment,
            auth_store,
            provider_auth_refresh_leeway_seconds,
            provider_auth_refresh_profiles,
            refresh_provider_credential,
            attempted_mcp_servers,
            budget_preparation_observer,
            budget_preparation_worker,
            #[cfg(test)]
            budget_test_worker_started,
        } = work;
        let budget_membership = if let Some(work) = budget_membership {
            Some(
                tokio::task::spawn_blocking(move || {
                    #[cfg(test)]
                    if let Some(started) = budget_test_worker_started {
                        let _ = started.send(());
                    }
                    (work.execute(), budget_preparation_worker)
                })
                .await,
            )
        } else {
            None
        };
        // A join failure is surfaced as preparation failure below, never as a
        // manufactured membership acknowledgement.
        let budget_join_failed = budget_membership
            .as_ref()
            .is_some_and(|result| result.is_err());
        let (budget_membership, budget_preparation_worker) = budget_membership
            .and_then(|result| result.ok())
            .map_or((None, None), |(membership, worker)| {
                (Some(membership), worker)
            });
        let accounting_projects = if let Some((store, records)) = accounting_projects {
            let worker_store = store.clone();
            let worker_records = records.clone();
            let result = tokio::task::spawn_blocking(move || {
                worker_store.prepare_accounting_projects(&worker_records)
            })
            .await
            .map_err(|_| MezError::invalid_state("accounting project preparation worker failed"))
            .and_then(|result| result);
            Some((store, records, result))
        } else {
            None
        };
        let mut mcp = Vec::with_capacity(mcp_plans.len());
        for plan in mcp_plans {
            let server_id = plan.server_id.clone();
            let result = match &plan.transport {
                McpStartupTransportPlan::Stdio { .. } if !allow_stdio => Err(MezError::forbidden(
                    "native provider preparation cannot start stdio MCP; use explicit MCP discovery",
                )),
                McpStartupTransportPlan::Stdio { .. } => {
                    async {
                        let mut connection = spawn_stdio_mcp_connection(&plan, &environment)
                            .await
                            .map_err(MezError::from)?;
                        let discovery = async {
                            let initialize = connection
                                .initialize("mezzanine", env!("CARGO_PKG_VERSION"), plan.timeout_ms)
                                .await?;
                            connection.send_initialized_notification().await?;
                            let mut tools = Vec::new();
                            if initialize.supports_tools {
                                let mut cursor = None;
                                let mut pagination =
                                    mez_agent::mcp::McpToolListPagination::default();
                                let mut budget = mez_agent::mcp::McpToolDiscoveryBudget::default();
                                let deadline = McpToolDiscoveryDeadline::new(plan.timeout_ms);
                                loop {
                                    let timeout_ms =
                                        deadline.remaining_timeout_ms(&plan.server_id)?;
                                    let (response, response_bytes) = connection
                                        .list_tools_page(cursor.as_deref(), timeout_ms)
                                        .await
                                        .map_err(MezError::from)?;
                                    budget.accept_page(
                                        &plan.server_id,
                                        response_bytes,
                                        &response.tools,
                                    )?;
                                    tools.extend(response.tools);
                                    let Some(next_cursor) = pagination
                                        .advance(&plan.server_id, response.next_cursor)?
                                    else {
                                        break;
                                    };
                                    cursor = Some(next_cursor);
                                }
                            }
                            Ok::<_, MezError>((initialize, tools))
                        }
                        .await;
                        let (initialize, tools) = match discovery {
                            Ok(discovered) => discovered,
                            Err(error) => {
                                return Err(match connection.retire().await {
                                    Ok(()) => error,
                                    Err(retirement_error) => {
                                        combine_mcp_discovery_retirement_error(
                                            error,
                                            MezError::from(retirement_error),
                                        )
                                    }
                                });
                            }
                        };
                        Ok(RuntimeMcpDiscoverySuccess {
                            tools,
                            instructions: initialize.instructions,
                            transport: RuntimeMcpTransport::Stdio(connection),
                        })
                    }
                    .await
                }
                McpStartupTransportPlan::StreamableHttp {
                    url,
                    bearer_token_env,
                    ..
                } => {
                    async {
                        let oauth_token = if bearer_token_env.is_none() {
                            auth_store
                                .as_ref()
                                .map(|store| {
                                    store.mcp_access_token_for_url_if_configured(&server_id, url)
                                })
                                .transpose()?
                                .flatten()
                        } else {
                            None
                        };
                        let discovery = match discover_streamable_http_mcp_server_with_auth_token(
                            &plan,
                            &environment,
                            "mezzanine",
                            env!("CARGO_PKG_VERSION"),
                            oauth_token
                                .as_ref()
                                .map(secrecy::ExposeSecret::expose_secret),
                        )
                        .await
                        {
                            Ok(discovery) => discovery,
                            Err(error)
                                if error.kind() == crate::error::MezErrorKind::Forbidden
                                    && bearer_token_env.is_none() =>
                            {
                                let Some(auth_store) = auth_store.as_ref() else {
                                    return Err(error);
                                };
                                if auth_store.mcp_refresh_token(&server_id)?.is_none() {
                                    return Err(error);
                                }
                                auth_store
                                    .refresh_mcp_oauth_credential_for_server_async(&server_id)
                                    .await?;
                                let refreshed_token = auth_store
                                .mcp_access_token_for_url_if_configured(&server_id, url)?
                                .ok_or_else(|| {
                                    MezError::invalid_state(
                                        "MCP OAuth refresh completed without stored auth metadata",
                                    )
                                })?;
                                discover_streamable_http_mcp_server_with_auth_token(
                                    &plan,
                                    &environment,
                                    "mezzanine",
                                    env!("CARGO_PKG_VERSION"),
                                    Some(secrecy::ExposeSecret::expose_secret(&refreshed_token)),
                                )
                                .await?
                            }
                            Err(error) => return Err(error),
                        };
                        Ok(RuntimeMcpDiscoverySuccess {
                            tools: discovery.tools,
                            instructions: discovery.initialize.instructions,
                            transport: RuntimeMcpTransport::StreamableHttp(
                                RuntimeHttpMcpTransportState {
                                    startup_plan: plan.clone(),
                                    session_id: discovery.session_id,
                                    next_request_id: 1000,
                                },
                            ),
                        })
                    }
                    .await
                }
            };
            mcp.push(RuntimeMcpDiscoveryOutcome { server_id, result });
        }
        let provider_refresh_error = if refresh_provider_credential {
            if let Some(auth_store) = auth_store {
                let mut error = None;
                for auth_profile in provider_auth_refresh_profiles {
                    if let Err(refresh_error) = auth_store
                        .refresh_provider_credential_if_needed_with_leeway_async(
                            &auth_profile,
                            provider_auth_refresh_leeway_seconds,
                        )
                        .await
                    {
                        error = Some(refresh_error);
                        break;
                    }
                }
                error
            } else {
                None
            }
        } else {
            None
        };
        RuntimeAgentProviderPreparationOutcome {
            budget_membership,
            budget_readiness: None,
            accounting_projects,
            mcp,
            provider_refresh_error: if budget_join_failed {
                Some(MezError::invalid_state(
                    "budget membership preparation worker failed",
                ))
            } else {
                provider_refresh_error
            },
            attempted_mcp_servers,
            _budget_preparation_observer: budget_preparation_observer,
            _budget_preparation_worker: budget_preparation_worker,
        }
    }

    /// Admits external preparation only for a currently dispatchable turn.
    ///
    /// The same lifecycle gate runs again when the worker returns. Stale or
    /// deferred dispatches return no work before reading retained model state
    /// or marking MCP plans as starting; live preparation faults remain errors
    /// for the actor to settle on the owning turn.
    pub(crate) fn prepare_pending_agent_provider_work(
        &mut self,
        agent_id: &mez_core::ids::AgentId,
        turn_id: &str,
    ) -> Result<Option<RuntimeAgentProviderPreparationWork>> {
        let Some(turn) = self.ready_agent_provider_turn(agent_id, turn_id)? else {
            return Ok(None);
        };
        if self.provider_needs_budget_readiness_probe(&turn)? {
            let observer = std::sync::Arc::new(());
            return Ok(self
                .prepare_budget_provider_readiness_claim(&turn, &observer)?
                .map(|claim| {
                    RuntimeAgentProviderPreparationWork::readiness_only(claim, observer)
                }));
        }
        self.prepare_agent_provider_work(turn_id).map(Some)
    }

    /// Extracts immutable provider preparation work from actor-owned state.
    ///
    /// MCP startup plans are marked as starting before they cross the actor
    /// boundary. Network and subprocess I/O is performed later by an async
    /// worker, while the actor remains available for lifecycle requests.
    pub(crate) fn prepare_agent_provider_work(
        &mut self,
        turn_id: &str,
    ) -> Result<RuntimeAgentProviderPreparationWork> {
        let pane_id = self
            .agent_turn_ledger()
            .turns()
            .iter()
            .find(|turn| turn.turn_id == turn_id)
            .map(|turn| turn.pane_id.clone())
            .ok_or_else(|| MezError::invalid_state("provider preparation turn is unavailable"))?;
        let allow_stdio = self.effective_agent_shell_mode_for_pane(&pane_id)
            != crate::runtime::config::ShellMode::Native;
        let profile = self.agent_turn_model_profile(turn_id).ok_or_else(|| {
            MezError::invalid_state("provider preparation model profile is unavailable")
        })?;
        let provider = self
            .provider_registry()
            .provider(&profile.provider)
            .ok_or_else(|| MezError::config("provider preparation provider is not configured"))?;
        let identity = provider_auth_refresh_identity(provider);
        let budget_membership = self.prepare_runtime_budget_membership(turn_id)?;
        let mut work = self.prepare_external_provider_work(true, allow_stdio)?;
        work.budget_membership = budget_membership;
        work.provider_auth_refresh_profiles = vec![identity];
        Ok(work)
    }

    /// Extracts MCP-only discovery work for commands that do not need provider auth refresh.
    pub(crate) fn prepare_runtime_mcp_discovery_work(
        &mut self,
    ) -> Result<RuntimeAgentProviderPreparationWork> {
        self.prepare_external_provider_work(false, true)
    }

    /// Extracts one immutable external-preparation snapshot from actor state.
    fn prepare_external_provider_work(
        &mut self,
        refresh_provider_credential: bool,
        allow_stdio: bool,
    ) -> Result<RuntimeAgentProviderPreparationWork> {
        let environment = std::env::vars().collect::<BTreeMap<_, _>>();
        let auth_store = self.integration.auth_store().cloned();
        let leeway_seconds = self.provider_auth_refresh_leeway_seconds();
        // Provider preparation fills only the selected turn identity. MCP-only
        // discovery must never refresh unrelated provider credentials.
        let provider_auth_refresh_profiles = Vec::new();
        let mut registry = std::mem::take(self.integration.mcp_registry_mut());
        let result = (|| {
            let server_ids = runtime_mcp_pending_discovery_server_ids(&registry, |server| {
                runtime_mcp_server_has_live_auth_recovery(server, auth_store.as_ref())
            })
            .into_iter()
            .filter(|server_id| {
                allow_stdio
                    || registry.list_servers().iter().any(|server| {
                        server.configured.id == *server_id
                            && server.configured.kind == mez_agent::mcp::McpServerKind::Http
                    })
            })
            .collect::<Vec<_>>();
            if !server_ids.is_empty() {
                self.append_runtime_mcp_initialization_started_event(
                    "runtime-mcp-ensure",
                    server_ids.len(),
                )?;
            }
            let mut plans = Vec::with_capacity(server_ids.len());
            for server_id in &server_ids {
                let should_reset = registry
                    .list_servers()
                    .into_iter()
                    .find(|server| server.configured.id == *server_id)
                    .is_some_and(|server| {
                        runtime_mcp_server_needs_live_auth_rediscovery(
                            server,
                            runtime_mcp_server_has_live_auth_recovery(server, auth_store.as_ref()),
                        )
                    });
                if should_reset {
                    registry.retry_server(server_id)?;
                }
                match registry.startup_plan(server_id, &environment, current_unix_seconds()) {
                    Ok(plan) => plans.push(plan),
                    Err(error) => {
                        let reason = error.message().to_string();
                        let _ = registry.blacklist_for_session(
                            server_id,
                            reason.clone(),
                            current_unix_seconds(),
                        );
                        self.append_runtime_mcp_discovery_event(
                            server_id,
                            McpServerStatus::Blacklisted,
                            0,
                            Some(&reason),
                            "runtime-mcp-discovery",
                        )?;
                    }
                }
            }
            Ok(RuntimeAgentProviderPreparationWork {
                budget_membership: None,
                budget_readiness: None,
                accounting_projects: self.persistence.cloned_token_usage_store().zip(
                    self.integration
                        .project_trust_store()
                        .map(|store| store.records().cloned().collect()),
                ),
                mcp_plans: plans,
                allow_stdio,
                environment,
                auth_store,
                provider_auth_refresh_leeway_seconds: leeway_seconds,
                provider_auth_refresh_profiles,
                refresh_provider_credential,
                attempted_mcp_servers: server_ids.len(),
                budget_preparation_observer: None,
                budget_preparation_worker: None,
                #[cfg(test)]
                budget_test_worker_started: None,
            })
        })();
        *self.integration.mcp_registry_mut() = registry;
        result
    }

    /// Applies externally prepared MCP state and returns provider refresh errors.
    ///
    /// Outcomes are accepted only while the corresponding server remains in
    /// the starting state. A config replacement during discovery therefore
    /// makes the stale worker result a no-op instead of restoring old state.
    pub(crate) fn apply_agent_provider_preparation(
        &mut self,
        outcome: RuntimeAgentProviderPreparationOutcome,
    ) -> Result<()> {
        // Independent prepared transports must return to their original owner
        // even when membership publication refused this conversation.
        let budget_result = outcome.budget_membership.map_or(Ok(()), |membership| {
            self.apply_runtime_budget_membership(membership)
        });
        if let Some((store, records, result)) = outcome.accounting_projects {
            let current = self
                .integration
                .project_trust_store()
                .map(|trust| trust.records().cloned().collect::<Vec<_>>());
            if current.as_ref() == Some(&records) {
                self.persistence
                    .install_accounting_projects(&store, result.ok());
            }
        }
        let mut registry = std::mem::take(self.integration.mcp_registry_mut());
        let result: Result<()> = (|| {
            for discovery in outcome.mcp {
                let still_starting = registry
                    .list_servers()
                    .into_iter()
                    .find(|server| server.configured.id == discovery.server_id)
                    .is_some_and(|server| server.status == McpServerStatus::Starting);
                if !still_starting {
                    continue;
                }
                match discovery.result {
                    Ok(success) => {
                        let tool_count = success.tools.len();
                        registry.mark_available_from_discovery(
                            &discovery.server_id,
                            success.tools,
                            success.instructions.as_deref(),
                            current_unix_seconds(),
                        )?;
                        self.integration
                            .mcp_transports_mut()
                            .insert(discovery.server_id.clone(), success.transport);
                        self.append_runtime_mcp_discovery_event(
                            &discovery.server_id,
                            McpServerStatus::Available,
                            tool_count,
                            None,
                            "runtime-mcp-discovery",
                        )?;
                    }
                    Err(error) => {
                        let reason = error.message().to_string();
                        let _ = registry.blacklist_for_session(
                            &discovery.server_id,
                            reason.clone(),
                            current_unix_seconds(),
                        );
                        self.integration
                            .mcp_transports_mut()
                            .remove(&discovery.server_id);
                        self.append_runtime_mcp_discovery_event(
                            &discovery.server_id,
                            McpServerStatus::Blacklisted,
                            0,
                            Some(&reason),
                            "runtime-mcp-discovery",
                        )?;
                    }
                }
            }
            if outcome.attempted_mcp_servers > 0 {
                self.append_runtime_mcp_initialization_completed_event(
                    &registry,
                    "runtime-mcp-ensure",
                    outcome.attempted_mcp_servers,
                )?;
            }
            Ok(())
        })();
        *self.integration.mcp_registry_mut() = registry;
        result?;
        let _ = self.persist_registry_update_plan(&self.registry_update_plan());
        budget_result?;
        if let Some(error) = outcome.provider_refresh_error {
            return Err(error);
        }
        Ok(())
    }

    /// Runs the mcp registry operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    pub fn mcp_registry(&self) -> &McpRegistry {
        self.integration.mcp_registry()
    }

    /// Runs the mcp registry mut operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    pub(crate) fn mcp_registry_mut(&mut self) -> &mut McpRegistry {
        self.integration.mcp_registry_mut()
    }

    /// Clears all runtime-owned MCP transports and returns the number dropped.
    pub(crate) fn clear_runtime_mcp_transports(&mut self) -> usize {
        self.integration.mcp_transports_mut().clear_counted()
    }

    /// Runs the retry runtime mcp server operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    pub(crate) fn retry_runtime_mcp_server(
        &mut self,
        server_id: &str,
    ) -> Result<RuntimeMcpRetryReport> {
        let previous = self
            .integration
            .mcp_registry()
            .list_servers()
            .into_iter()
            .find(|server| server.configured.id == server_id)
            .cloned()
            .ok_or_else(|| {
                MezError::new(crate::error::MezErrorKind::NotFound, "MCP server not found")
            })?;
        if !previous.configured.enabled {
            return Err(MezError::forbidden(
                "MCP server is disabled; enable it before retrying",
            ));
        }
        let retryable_before_retry = matches!(
            previous.status,
            McpServerStatus::Unavailable | McpServerStatus::Blacklisted | McpServerStatus::Failed
        );

        let mut registry = std::mem::take(self.integration.mcp_registry_mut());
        let result = self.retry_runtime_mcp_server_with_registry(
            &mut registry,
            server_id,
            previous.status,
            retryable_before_retry,
        );
        *self.integration.mcp_registry_mut() = registry;
        result
    }

    /// Runs the retry runtime mcp server with registry operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    pub(super) fn retry_runtime_mcp_server_with_registry(
        &mut self,
        registry: &mut McpRegistry,
        server_id: &str,
        previous_status: McpServerStatus,
        retryable_before_retry: bool,
    ) -> Result<RuntimeMcpRetryReport> {
        registry.retry_server(server_id)?;
        self.integration.mcp_transports_mut().remove(server_id);
        let environment = std::env::vars().collect::<BTreeMap<_, _>>();
        let mut rediscovered = true;
        let mut reason = None;
        if let Err(error) = self.discover_runtime_mcp_transport(registry, server_id, &environment) {
            rediscovered = false;
            let message = error.message().to_string();
            let _ =
                registry.blacklist_for_session(server_id, message.clone(), current_unix_seconds());
            self.integration.mcp_transports_mut().remove(server_id);
            reason = Some(message);
        }

        let current = registry
            .list_servers()
            .into_iter()
            .find(|server| server.configured.id == server_id)
            .ok_or_else(|| {
                MezError::new(crate::error::MezErrorKind::NotFound, "MCP server not found")
            })?;
        Ok(RuntimeMcpRetryReport {
            server_id: server_id.to_string(),
            previous_status,
            status: current.status,
            retryable_before_retry,
            rediscovered,
            tools: current.tools.len(),
            reason,
        })
    }

    /// Runs the discover runtime mcp transports async operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    pub(crate) async fn discover_runtime_mcp_transports_async(
        &mut self,
        registry: &mut McpRegistry,
        environment: &BTreeMap<String, String>,
    ) -> Result<Vec<String>> {
        let server_ids = runtime_mcp_pending_discovery_server_ids(registry, |server| {
            runtime_mcp_server_has_live_auth_recovery(server, self.integration.auth_store())
        });
        let mut blacklisted = Vec::new();
        for server_id in server_ids {
            let should_reset = registry
                .list_servers()
                .into_iter()
                .find(|server| server.configured.id == server_id)
                .is_some_and(|server| {
                    runtime_mcp_server_needs_live_auth_rediscovery(
                        server,
                        runtime_mcp_server_has_live_auth_recovery(
                            server,
                            self.integration.auth_store(),
                        ),
                    )
                });
            if should_reset {
                registry.retry_server(&server_id)?;
            }
            match self
                .discover_runtime_mcp_transport_async(registry, &server_id, environment)
                .await
            {
                Ok(()) => {
                    if let Some(server) = registry
                        .list_servers()
                        .into_iter()
                        .find(|server| server.configured.id == server_id)
                    {
                        self.append_runtime_mcp_discovery_event(
                            &server_id,
                            server.status,
                            server.tools.len(),
                            None,
                            "runtime-mcp-discovery",
                        )?;
                    }
                }
                Err(error) => {
                    let reason = error.message().to_string();
                    let _ = registry.blacklist_for_session(
                        &server_id,
                        reason.clone(),
                        current_unix_seconds(),
                    );
                    self.integration.mcp_transports_mut().remove(&server_id);
                    self.append_runtime_mcp_discovery_event(
                        &server_id,
                        McpServerStatus::Blacklisted,
                        0,
                        Some(&reason),
                        "runtime-mcp-discovery",
                    )?;
                    blacklisted.push(server_id);
                }
            }
        }
        Ok(blacklisted)
    }

    /// Runs the discover runtime mcp transport operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    pub(crate) fn discover_runtime_mcp_transport(
        &mut self,
        registry: &mut McpRegistry,
        server_id: &str,
        environment: &BTreeMap<String, String>,
    ) -> Result<()> {
        let _ = (registry, environment);
        Err(MezError::invalid_state(format!(
            "MCP server `{server_id}` requires async runtime discovery"
        )))
    }

    /// Runs the discover runtime mcp transport async operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    pub(crate) async fn discover_runtime_mcp_transport_async(
        &mut self,
        registry: &mut McpRegistry,
        server_id: &str,
        environment: &BTreeMap<String, String>,
    ) -> Result<()> {
        let checked_at = current_unix_seconds();
        let plan = registry.startup_plan(server_id, environment, checked_at)?;
        match &plan.transport {
            McpStartupTransportPlan::Stdio { .. } => {
                let mut connection = spawn_stdio_mcp_connection(&plan, environment).await?;
                let discovery = async {
                    let initialize = connection
                        .initialize("mezzanine", env!("CARGO_PKG_VERSION"), plan.timeout_ms)
                        .await?;
                    connection.send_initialized_notification().await?;
                    let mut tools = Vec::new();
                    if initialize.supports_tools {
                        let mut cursor = None;
                        let mut pagination = mez_agent::mcp::McpToolListPagination::default();
                        let mut budget = mez_agent::mcp::McpToolDiscoveryBudget::default();
                        let deadline = McpToolDiscoveryDeadline::new(plan.timeout_ms);
                        loop {
                            let timeout_ms = deadline.remaining_timeout_ms(&plan.server_id)?;
                            let (response, response_bytes) = connection
                                .list_tools_page(cursor.as_deref(), timeout_ms)
                                .await?;
                            budget.accept_page(&plan.server_id, response_bytes, &response.tools)?;
                            tools.extend(response.tools);
                            let Some(next_cursor) =
                                pagination.advance(&plan.server_id, response.next_cursor)?
                            else {
                                break;
                            };
                            cursor = Some(next_cursor);
                        }
                    }
                    Ok::<_, MezError>((initialize, tools))
                }
                .await;
                let (initialize, tools) = match discovery {
                    Ok(discovered) => discovered,
                    Err(error) => {
                        return Err(match connection.retire().await {
                            Ok(()) => error,
                            Err(retirement_error) => combine_mcp_discovery_retirement_error(
                                error,
                                MezError::from(retirement_error),
                            ),
                        });
                    }
                };
                if let Err(error) = registry.mark_available_from_discovery(
                    server_id,
                    tools,
                    initialize.instructions.as_deref(),
                    checked_at,
                ) {
                    let error: MezError = error.into();
                    return Err(match connection.retire().await {
                        Ok(()) => error,
                        Err(retirement_error) => combine_mcp_discovery_retirement_error(
                            error,
                            MezError::from(retirement_error),
                        ),
                    });
                }
                self.integration
                    .mcp_transports_mut()
                    .insert_stdio(server_id.to_string(), connection);
            }
            McpStartupTransportPlan::StreamableHttp {
                url,
                bearer_token_env,
                ..
            } => {
                let oauth_token = if bearer_token_env.is_none() {
                    self.integration
                        .auth_store()
                        .map(|store| store.mcp_access_token_for_url_if_configured(server_id, url))
                        .transpose()?
                        .flatten()
                } else {
                    None
                };
                let discovery = match discover_streamable_http_mcp_server_with_auth_token(
                    &plan,
                    environment,
                    "mezzanine",
                    env!("CARGO_PKG_VERSION"),
                    oauth_token
                        .as_ref()
                        .map(secrecy::ExposeSecret::expose_secret),
                )
                .await
                {
                    Ok(discovery) => discovery,
                    Err(error)
                        if error.kind() == crate::error::MezErrorKind::Forbidden
                            && bearer_token_env.is_none() =>
                    {
                        let Some(auth_store) = self.integration.auth_store() else {
                            return Err(error);
                        };
                        if auth_store.mcp_refresh_token(server_id)?.is_none() {
                            return Err(error);
                        }
                        auth_store
                            .refresh_mcp_oauth_credential_for_server_async(server_id)
                            .await?;
                        let refreshed_token = auth_store
                            .mcp_access_token_for_url_if_configured(server_id, url)?
                            .ok_or_else(|| {
                                MezError::invalid_state(
                                    "MCP OAuth refresh completed without stored auth metadata",
                                )
                            })?;
                        discover_streamable_http_mcp_server_with_auth_token(
                            &plan,
                            environment,
                            "mezzanine",
                            env!("CARGO_PKG_VERSION"),
                            Some(secrecy::ExposeSecret::expose_secret(&refreshed_token)),
                        )
                        .await?
                    }
                    Err(error) => return Err(error),
                };
                registry.mark_available_from_discovery(
                    server_id,
                    discovery.tools.clone(),
                    discovery.initialize.instructions.as_deref(),
                    checked_at,
                )?;
                self.integration
                    .mcp_transports_mut()
                    .insert_streamable_http(
                        server_id.to_string(),
                        RuntimeHttpMcpTransportState {
                            startup_plan: plan,
                            session_id: discovery.session_id,
                            next_request_id: 1000,
                        },
                    );
            }
        }
        Ok(())
    }

    /// Appends a lifecycle event for one MCP server discovery result.
    pub(super) fn append_runtime_mcp_discovery_event(
        &mut self,
        server_id: &str,
        status: McpServerStatus,
        tools: usize,
        reason: Option<&str>,
        source: &str,
    ) -> Result<()> {
        let reason_json = reason
            .map(|reason| format!(r#""{}""#, json_escape(reason)))
            .unwrap_or_else(|| "null".to_string());
        self.append_lifecycle_event(
            EventKind::McpServerChanged,
            format!(
                r#"{{"server_id":"{}","status":"{}","tools":{},"reason":{},"source":"{}","message":"{}"}}"#,
                json_escape(server_id),
                runtime_mcp_service_status_name(status),
                tools,
                reason_json,
                json_escape(source),
                json_escape(&runtime_mcp_discovery_message(
                    server_id, status, tools, reason
                ))
            ),
        )
    }

    /// Appends readable server status events for pre-discovery unavailable MCP servers.
    pub(super) fn append_runtime_mcp_prechecked_status_events(
        &mut self,
        registry: &McpRegistry,
        source: &str,
    ) -> Result<()> {
        let statuses = registry
            .list_servers()
            .into_iter()
            .filter(|server| {
                server.configured.enabled
                    && matches!(
                        server.status,
                        McpServerStatus::Unavailable
                            | McpServerStatus::Blacklisted
                            | McpServerStatus::Failed
                    )
            })
            .map(|server| {
                (
                    server.configured.id.clone(),
                    server.status,
                    server.tools.len(),
                    server.blacklist_reason.clone(),
                )
            })
            .collect::<Vec<_>>();
        for (server_id, status, tools, reason) in statuses {
            self.append_runtime_mcp_discovery_event(
                &server_id,
                status,
                tools,
                reason.as_deref(),
                source,
            )?;
        }
        Ok(())
    }

    /// Appends a readable lifecycle event before a batch MCP initialization run.
    pub(super) fn append_runtime_mcp_initialization_started_event(
        &mut self,
        source: &str,
        pending_servers: usize,
    ) -> Result<()> {
        self.append_lifecycle_event(
            EventKind::McpServerChanged,
            format!(
                r#"{{"phase":"started","pending_servers":{},"source":"{}","message":"{}"}}"#,
                pending_servers,
                json_escape(source),
                json_escape(&format!(
                    "Starting MCP initialization for {} configured {}.",
                    pending_servers,
                    runtime_mcp_server_word(pending_servers)
                ))
            ),
        )
    }

    /// Appends a readable lifecycle event after a batch MCP initialization run.
    pub(super) fn append_runtime_mcp_initialization_completed_event(
        &mut self,
        registry: &McpRegistry,
        source: &str,
        attempted_servers: usize,
    ) -> Result<()> {
        let counts = RuntimeMcpInitializationCounts::from_registry(registry);
        self.append_lifecycle_event(
            EventKind::McpServerChanged,
            format!(
                r#"{{"phase":"completed","attempted_servers":{},"enabled_servers":{},"available_servers":{},"unavailable_servers":{},"pending_servers":{},"tools":{},"source":"{}","message":"{}"}}"#,
                attempted_servers,
                counts.enabled_servers,
                counts.available_servers,
                counts.unavailable_servers(),
                counts.pending_servers(),
                counts.available_tools,
                json_escape(source),
                json_escape(&format!(
                    "MCP initialization complete: {} enabled {} ready to field requests, {} unavailable, {} pending, {} available {}.",
                    counts.available_servers,
                    runtime_mcp_server_word(counts.available_servers),
                    counts.unavailable_servers(),
                    counts.pending_servers(),
                    counts.available_tools,
                    runtime_mcp_tool_word(counts.available_tools)
                ))
            ),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::provider_auth_refresh_identity;

    /// Verifies default profiles preserve provider-keyed credential refresh
    /// while explicit profiles remain shareable across provider identities.
    #[test]
    fn provider_auth_refresh_identity_preserves_default_and_shared_profiles() {
        let default = mez_agent::ProviderConfig {
            provider_id: "named-openai".to_string(),
            auth_profile: "default".to_string(),
            ..Default::default()
        };
        let shared = mez_agent::ProviderConfig {
            provider_id: "other-openai".to_string(),
            auth_profile: "shared-chatgpt".to_string(),
            ..Default::default()
        };

        assert_eq!(provider_auth_refresh_identity(&default), "named-openai");
        assert_eq!(provider_auth_refresh_identity(&shared), "shared-chatgpt");
    }
}
