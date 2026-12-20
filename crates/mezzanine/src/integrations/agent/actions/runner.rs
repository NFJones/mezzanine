//! Agent turn runner.
//!
//! This module owns provider negotiation for one agent turn. It keeps MAAP
//! repair loops, capability negotiation, provider failure summarization, and
//! initial action planning together while leaving shell/MCP execution and
//! transcript persistence to sibling modules.

use super::super::AsyncModelProvider;
#[cfg(test)]
use super::super::{ActionStatus, AgentAction, local_action_plan};
use super::super::{
    AgentContext, AgentTurnLedger, AgentTurnRecord, AllowedActionSet, McpPromptTool, MezError,
    ModelProfile, ModelRequest, Result, assemble_model_request, provider_error_retry_class,
};
#[cfg(test)]
use super::super::{AgentTurnState, MarkerToken, McpExecutionRequest, Path};
#[cfg(test)]
use super::execution::{
    PaneShellLocalExecutor, execute_local_action, execute_mcp_action_through_runtime,
};
use super::recovery::{
    FailureSummaryInput, FailureSummaryScope, maap_provider_error_is_repairable,
    summarize_controller_failure_execution_async, summarize_provider_failure_execution_async,
};
#[cfg(test)]
use super::recovery::{
    summarize_controller_failure_execution, summarize_provider_failure_execution,
};
use crate::error::MezErrorKind;
#[cfg(test)]
use crate::integrations::agent::provider::ModelProvider;
#[cfg(test)]
use mez_agent::turn_state_from_action_results;
use mez_agent::{
    AgentTurnEnvironment, AgentTurnExecution, AgentTurnLimits, AgentTurnProviderFailure,
    SubagentScopeDeclaration,
};
#[cfg(test)]
use mez_agent::{LocalActionExecutor, McpActionExecutor, PaneShellExecutor};

/// Carries agent turn runner state for this subsystem.
///
/// The fields are kept explicit so callers can inspect and move structured
/// runtime data without parsing display text.
pub struct AgentTurnRunner<'a, P> {
    /// Structured `provider` value carried by this API type.
    pub provider: &'a P,
    /// Structured `model_profile` value carried by this API type.
    pub model_profile: ModelProfile,
    /// Structured `permissions` value carried by this API type.
    pub permissions: &'a dyn mez_agent::PermissionPlanning,
    /// Structured `subagent_scope` value carried by this API type.
    pub subagent_scope: Option<&'a SubagentScopeDeclaration>,
    /// Product adapter for shell and patch scope classification.
    pub subagent_scope_enforcement: &'a dyn mez_agent::SubagentScopeEnforcement,
    /// Structured `available_mcp_servers` value carried by this API type.
    pub available_mcp_servers: Vec<String>,
    /// Structured `available_mcp_tools` value carried by this API type.
    pub available_mcp_tools: &'a [McpPromptTool],
    /// Whether persistent-memory MAAP actions may be exposed for this turn.
    pub memory_actions_enabled: bool,
    /// Whether local issue-tracking MAAP actions may be exposed for this turn.
    pub issue_actions_enabled: bool,
}

/// Synchronous fake-provider adapter for canonical lower turn orchestration.
#[cfg(test)]
struct SyncProductAgentTurnEnvironment<'runner, 'config, P> {
    runner: &'runner AgentTurnRunner<'config, P>,
    summary_stopped: std::sync::atomic::AtomicBool,
}

#[cfg(test)]
impl<P: ModelProvider> AgentTurnEnvironment for SyncProductAgentTurnEnvironment<'_, '_, P> {
    type Error = MezError;

    fn provider_id(&self) -> &str {
        self.runner.provider.provider_id()
    }

    fn assemble_request(
        &self,
        turn: &AgentTurnRecord,
        context: &AgentContext,
    ) -> Result<ModelRequest> {
        Ok(assemble_model_request(
            &self.runner.model_profile,
            self.runner.provider.api_compatibility(),
            turn,
            context,
        )?)
    }

    fn available_mcp_tools(&self) -> &[McpPromptTool] {
        self.runner.available_mcp_tools
    }

    fn memory_actions_enabled(&self) -> bool {
        self.runner.memory_actions_enabled
    }

    fn issue_actions_enabled(&self) -> bool {
        self.runner.issue_actions_enabled
    }

    async fn send_request(&self, request: &ModelRequest) -> Result<super::super::ModelResponse> {
        self.runner.provider.send_request(request)
    }

    fn with_recovery_facts(
        &self,
        error: MezError,
        facts: mez_agent::recovery_attribution::RecoveryFacts,
    ) -> MezError {
        error.with_recovery_facts(facts)
    }

    fn failed_response_usage(&self, error: &MezError) -> mez_agent::ModelTokenUsage {
        error.provider_incurred_usage()
    }

    fn with_accumulated_response_usage(
        &self,
        error: MezError,
        usage: mez_agent::ModelTokenUsage,
    ) -> MezError {
        error.with_provider_incurred_usage(usage)
    }

    fn provider_failure(&self, error: &MezError) -> AgentTurnProviderFailure {
        AgentTurnProviderFailure {
            repairable_malformed_output: maap_provider_error_is_repairable(error),
            retry_class: provider_error_retry_class(error),
            message: error.message().to_string(),
            raw_text: error.provider_raw_text().unwrap_or("").to_string(),
        }
    }

    fn validate_batch(
        &self,
        _turn: &AgentTurnRecord,
        batch: &super::super::MaapBatch,
    ) -> Result<()> {
        Ok(batch.validate_harness_contract(
            &self.runner.available_mcp_servers,
            self.runner.available_mcp_tools,
        )?)
    }

    /// Routes a product-repairable planning failure into the recovery budget.
    ///
    /// The product planner reports model-correctable planning failures as invalid
    /// arguments - the agent-authored shell-command policy, apply-patch planning,
    /// and the subagent scope enforcer own that classification - while controller
    /// invariants keep their invalid state, so only the model's own re-emittable
    /// mistakes reach the repair path.
    fn planning_error_is_repairable(&self, error: &MezError) -> bool {
        error.kind() == MezErrorKind::InvalidArgs
    }

    fn plan_action_result(
        &self,
        turn: &AgentTurnRecord,
        action: &super::super::AgentAction,
    ) -> Result<super::super::ActionResult> {
        self.runner.plan_action_result(turn, action)
    }

    fn invalid_args(&self, message: String) -> MezError {
        MezError::invalid_args(message)
    }

    fn invalid_state(&self, message: String) -> MezError {
        MezError::invalid_state(message)
    }

    fn error_message<'a>(&self, error: &'a MezError) -> &'a str {
        error.message()
    }

    async fn summarize_provider_failure(
        &self,
        turn: &AgentTurnRecord,
        previous_request: &ModelRequest,
        error: &MezError,
        latest_response_usage: mez_agent::ModelTokenUsage,
    ) -> Option<AgentTurnExecution> {
        summarize_provider_failure_execution(
            self.runner.provider,
            turn,
            previous_request,
            error,
            latest_response_usage,
            &self.summary_stopped,
        )
    }

    async fn summarize_controller_failure(
        &self,
        turn: &AgentTurnRecord,
        previous_request: &ModelRequest,
        failed_response: super::super::ModelResponse,
        error: &MezError,
        stage: &'static str,
    ) -> Option<AgentTurnExecution> {
        summarize_controller_failure_execution(
            self.runner.provider,
            turn,
            previous_request,
            FailureSummaryInput {
                failed_response,
                error,
                stopped: &self.summary_stopped,
                scope: FailureSummaryScope {
                    stage,
                    available_mcp_servers: &self.runner.available_mcp_servers,
                    available_mcp_tools: self.runner.available_mcp_tools,
                },
            },
        )
    }
}

/// Polls a synchronous fake-provider turn future that must not wait on I/O.
#[cfg(test)]
fn run_ready_turn<T>(future: impl std::future::Future<Output = T>) -> T {
    use std::pin::pin;
    use std::task::{Context, Poll, Waker};

    let mut future = pin!(future);
    let waker = Waker::noop();
    let mut context = Context::from_waker(waker);
    match future.as_mut().poll(&mut context) {
        Poll::Ready(output) => output,
        Poll::Pending => panic!("synchronous test provider unexpectedly returned pending"),
    }
}

#[cfg(test)]
impl<'a, P: ModelProvider> AgentTurnRunner<'a, P> {
    /// Executes the `run_turn` operation for the owning subsystem.
    ///
    /// Callers receive a typed result or error with context from the underlying
    /// runtime operation.
    pub fn run_turn(
        &self,
        ledger: &mut AgentTurnLedger,
        turn: AgentTurnRecord,
        context: AgentContext,
    ) -> Result<AgentTurnExecution> {
        self.run_turn_ref(ledger, turn, &context)
    }

    /// Executes the `run_turn` operation with a borrowed context.
    ///
    /// Callers that keep large active-turn contexts in runtime storage can
    /// avoid cloning those blocks before request assembly.
    pub fn run_turn_ref(
        &self,
        ledger: &mut AgentTurnLedger,
        turn: AgentTurnRecord,
        context: &AgentContext,
    ) -> Result<AgentTurnExecution> {
        self.run_turn_ref_with_allowed_actions(
            ledger,
            turn,
            context,
            None,
            None,
            AgentTurnLimits::default(),
        )
    }

    /// Executes a borrowed-context turn with an optional controller-selected
    /// initial action surface.
    pub fn run_turn_ref_with_allowed_actions(
        &self,
        ledger: &mut AgentTurnLedger,
        turn: AgentTurnRecord,
        context: &AgentContext,
        allowed_actions: Option<AllowedActionSet>,
        interaction_kind: Option<mez_agent::ModelInteractionKind>,
        limits: AgentTurnLimits,
    ) -> Result<AgentTurnExecution> {
        let environment = SyncProductAgentTurnEnvironment {
            runner: self,
            summary_stopped: Default::default(),
        };
        let result = run_ready_turn(mez_agent::run_agent_turn_async_with_limits(
            &environment,
            ledger,
            turn,
            context,
            allowed_actions,
            interaction_kind,
            limits,
        ));
        retain_summary_stop(result, &environment.summary_stopped)
    }

    /// Executes the `run_turn_with_shell_executor` operation for the owning subsystem.
    ///
    /// Callers receive a typed result or error with context from the underlying
    /// runtime operation.
    pub fn run_turn_with_shell_executor<M>(
        &self,
        ledger: &mut AgentTurnLedger,
        turn: AgentTurnRecord,
        context: AgentContext,
        shell_path: &Path,
        executor: &mut impl PaneShellExecutor<Error = MezError>,
        marker_for_action: M,
    ) -> Result<AgentTurnExecution>
    where
        M: FnMut(&AgentAction) -> Result<MarkerToken>,
    {
        let mut local_executor = PaneShellLocalExecutor::new(shell_path, executor);
        self.run_turn_with_local_executor(
            ledger,
            turn,
            context,
            &mut local_executor,
            marker_for_action,
        )
    }

    /// Executes local actions through a transport-neutral executor.
    ///
    /// Callers receive a typed result or error with context from the underlying
    /// runtime operation.
    pub fn run_turn_with_local_executor<M>(
        &self,
        ledger: &mut AgentTurnLedger,
        turn: AgentTurnRecord,
        context: AgentContext,
        executor: &mut impl LocalActionExecutor<Error = MezError>,
        mut marker_for_action: M,
    ) -> Result<AgentTurnExecution>
    where
        M: FnMut(&AgentAction) -> Result<MarkerToken>,
    {
        let mut execution = self.run_turn(ledger, turn.clone(), context)?;
        if execution.terminal_state != AgentTurnState::Running {
            return Ok(execution);
        }

        let Some(batch) = &execution.response.action_batch else {
            return Ok(execution);
        };
        for result in &mut execution.action_results {
            if result.status != ActionStatus::Running {
                continue;
            }
            let action = batch
                .actions
                .iter()
                .find(|action| action.id == result.action_id)
                .ok_or_else(|| {
                    MezError::invalid_state("running shell result does not match an action")
                })?;
            if local_action_plan(action)?.is_none() {
                continue;
            }
            let marker = marker_for_action(action)?;
            *result = execute_local_action(&turn, action, marker, executor)?;
        }

        execution.terminal_state =
            turn_state_from_action_results(&execution.action_results, execution.final_turn);
        if execution.terminal_state != AgentTurnState::Running {
            ledger.finish_turn(&turn.turn_id, execution.terminal_state)?;
        }
        Ok(execution)
    }

    /// Executes the `run_turn_with_mcp_executor` operation for the owning subsystem.
    ///
    /// Callers receive a typed result or error with context from the underlying
    /// runtime operation.
    pub fn run_turn_with_mcp_executor<F>(
        &self,
        ledger: &mut AgentTurnLedger,
        turn: AgentTurnRecord,
        context: AgentContext,
        executor: &mut impl McpActionExecutor<Error = MezError>,
        mut plan_for_action: F,
    ) -> Result<AgentTurnExecution>
    where
        F: FnMut(&AgentAction) -> Result<McpExecutionRequest>,
    {
        let mut execution = self.run_turn(ledger, turn.clone(), context)?;
        if execution.terminal_state != AgentTurnState::Running {
            return Ok(execution);
        }

        let Some(batch) = &execution.response.action_batch else {
            return Ok(execution);
        };
        for result in &mut execution.action_results {
            if result.status != ActionStatus::Running || result.action_type != "mcp_call" {
                continue;
            }
            let action = batch
                .actions
                .iter()
                .find(|action| action.id == result.action_id)
                .ok_or_else(|| {
                    MezError::invalid_state("running MCP result does not match an action")
                })?;
            let plan = plan_for_action(action)?;
            *result = execute_mcp_action_through_runtime(&turn, action, &plan, executor)?;
        }

        execution.terminal_state =
            turn_state_from_action_results(&execution.action_results, execution.final_turn);
        if execution.terminal_state != AgentTurnState::Running {
            ledger.finish_turn(&turn.turn_id, execution.terminal_state)?;
        }
        Ok(execution)
    }
}

/// Stopping the summary inhibits further work without changing the original
/// result type, recovery facts, or accounting path.
fn retain_summary_stop(
    result: Result<AgentTurnExecution>,
    stopped: &std::sync::atomic::AtomicBool,
) -> Result<AgentTurnExecution> {
    if !stopped.load(std::sync::atomic::Ordering::Relaxed) {
        return result;
    }
    match result {
        Ok(mut execution) => {
            execution
                .request
                .messages
                .inhibit_new_work_after_provider_failure();
            Ok(execution)
        }
        Err(error) => Err(error.with_provider_summary_stop()),
    }
}

/// Product effects supplied to the canonical lower production turn loop.
struct ProductAgentTurnEnvironment<'runner, 'config, P> {
    runner: &'runner AgentTurnRunner<'config, P>,
    previous_request: Option<&'runner ModelRequest>,
    progress: Option<tokio::sync::mpsc::Sender<mez_agent::StreamingSayEvent>>,
    provider_interaction_index: std::sync::atomic::AtomicUsize,
    summary_stopped: std::sync::atomic::AtomicBool,
}

impl<P: AsyncModelProvider> AgentTurnEnvironment for ProductAgentTurnEnvironment<'_, '_, P> {
    type Error = MezError;

    fn provider_id(&self) -> &str {
        self.runner.provider.provider_id()
    }

    fn assemble_request(
        &self,
        turn: &AgentTurnRecord,
        context: &AgentContext,
    ) -> Result<ModelRequest> {
        Ok(assemble_model_request(
            &self.runner.model_profile,
            self.runner.provider.api_compatibility(),
            turn,
            context,
        )?)
    }

    fn previous_request(&self) -> Option<&ModelRequest> {
        self.previous_request
    }

    fn prepare_request(
        &self,
        request: &mut ModelRequest,
        previous: Option<&ModelRequest>,
    ) -> Result<()> {
        self.runner
            .provider
            .prepare_request_prefix_extension(request, previous)
    }

    fn available_mcp_tools(&self) -> &[McpPromptTool] {
        self.runner.available_mcp_tools
    }

    fn memory_actions_enabled(&self) -> bool {
        self.runner.memory_actions_enabled
    }

    fn issue_actions_enabled(&self) -> bool {
        self.runner.issue_actions_enabled
    }

    async fn send_request(&self, request: &ModelRequest) -> Result<super::super::ModelResponse> {
        let response_index = self
            .provider_interaction_index
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        if let Some(progress) = &self.progress {
            let _ = progress
                .send(mez_agent::StreamingSayEvent::ResponseStarted { response_index })
                .await;
        }
        let result = self
            .runner
            .provider
            .send_request_async_with_progress(request, self.progress.clone())
            .await;
        if result.as_ref().err().is_some_and(|error| {
            provider_error_retry_class(error)
                == mez_agent::ProviderErrorRetryClass::RetryableIncomplete
        }) && let Some(progress) = &self.progress
        {
            let _ = progress
                .send(mez_agent::StreamingSayEvent::ResponseRejected { response_index })
                .await;
        }
        result
    }

    async fn wait_provider_retry(&self, delay_ms: u64) {
        tokio::time::sleep(std::time::Duration::from_millis(delay_ms)).await;
    }

    fn with_recovery_facts(
        &self,
        error: MezError,
        facts: mez_agent::recovery_attribution::RecoveryFacts,
    ) -> MezError {
        error.with_recovery_facts(facts)
    }

    fn failed_response_usage(&self, error: &MezError) -> mez_agent::ModelTokenUsage {
        error.provider_incurred_usage()
    }

    fn with_accumulated_response_usage(
        &self,
        error: MezError,
        usage: mez_agent::ModelTokenUsage,
    ) -> MezError {
        error.with_provider_incurred_usage(usage)
    }

    fn provider_failure(&self, error: &MezError) -> AgentTurnProviderFailure {
        AgentTurnProviderFailure {
            repairable_malformed_output: maap_provider_error_is_repairable(error),
            retry_class: provider_error_retry_class(error),
            message: error.message().to_string(),
            raw_text: error.provider_raw_text().unwrap_or("").to_string(),
        }
    }

    fn validate_batch(
        &self,
        _turn: &AgentTurnRecord,
        batch: &super::super::MaapBatch,
    ) -> Result<()> {
        Ok(batch.validate_harness_contract(
            &self.runner.available_mcp_servers,
            self.runner.available_mcp_tools,
        )?)
    }

    /// Routes a product-repairable planning failure into the recovery budget.
    ///
    /// The product planner reports model-correctable planning failures as invalid
    /// arguments - the agent-authored shell-command policy, apply-patch planning,
    /// and the subagent scope enforcer own that classification - while controller
    /// invariants keep their invalid state, so only the model's own re-emittable
    /// mistakes reach the repair path.
    fn planning_error_is_repairable(&self, error: &MezError) -> bool {
        error.kind() == MezErrorKind::InvalidArgs
    }

    fn plan_action_result(
        &self,
        turn: &AgentTurnRecord,
        action: &super::super::AgentAction,
    ) -> Result<super::super::ActionResult> {
        self.runner.plan_action_result(turn, action)
    }

    fn invalid_args(&self, message: String) -> MezError {
        MezError::invalid_args(message)
    }

    fn invalid_state(&self, message: String) -> MezError {
        MezError::invalid_state(message)
    }

    fn error_message<'a>(&self, error: &'a MezError) -> &'a str {
        error.message()
    }

    async fn summarize_provider_failure(
        &self,
        turn: &AgentTurnRecord,
        previous_request: &ModelRequest,
        error: &MezError,
        latest_response_usage: mez_agent::ModelTokenUsage,
    ) -> Option<AgentTurnExecution> {
        summarize_provider_failure_execution_async(
            self.runner.provider,
            turn,
            previous_request,
            error,
            latest_response_usage,
            &self.summary_stopped,
        )
        .await
    }

    async fn summarize_controller_failure(
        &self,
        turn: &AgentTurnRecord,
        previous_request: &ModelRequest,
        failed_response: super::super::ModelResponse,
        error: &MezError,
        stage: &'static str,
    ) -> Option<AgentTurnExecution> {
        summarize_controller_failure_execution_async(
            self.runner.provider,
            turn,
            previous_request,
            FailureSummaryInput {
                failed_response,
                error,
                stopped: &self.summary_stopped,
                scope: FailureSummaryScope {
                    stage,
                    available_mcp_servers: &self.runner.available_mcp_servers,
                    available_mcp_tools: self.runner.available_mcp_tools,
                },
            },
        )
        .await
    }
}

impl<'a, P: AsyncModelProvider> AgentTurnRunner<'a, P> {
    /// Executes the `run_turn_async` operation for the owning subsystem.
    ///
    /// Callers receive a typed result or error with context from the underlying
    /// runtime operation.
    #[cfg(test)]
    pub async fn run_turn_async(
        &self,
        ledger: &mut AgentTurnLedger,
        turn: AgentTurnRecord,
        context: AgentContext,
    ) -> Result<AgentTurnExecution> {
        self.run_turn_async_ref(ledger, turn, &context).await
    }

    /// Executes the `run_turn_async` operation with a borrowed context.
    ///
    /// Provider workers use this entry point so queued dispatches do not clone
    /// large prompt contexts again immediately before request assembly.
    #[cfg(test)]
    pub async fn run_turn_async_ref(
        &self,
        ledger: &mut AgentTurnLedger,
        turn: AgentTurnRecord,
        context: &AgentContext,
    ) -> Result<AgentTurnExecution> {
        self.run_turn_async_ref_with_previous_request_and_progress(
            ledger,
            turn,
            context,
            None,
            None,
            None,
            None,
            AgentTurnLimits::default(),
        )
        .await
    }

    /// Executes a borrowed-context turn against the exact prior provider request.
    ///
    /// OpenAI Responses uses the prior request to preserve every already sent
    /// input item across actor-separated action continuations. Other providers
    /// ignore the optional baseline through their default preparation hook.
    #[allow(clippy::too_many_arguments)]
    #[cfg(test)]
    pub async fn run_turn_async_ref_with_previous_request_and_progress(
        &self,
        ledger: &mut AgentTurnLedger,
        turn: AgentTurnRecord,
        context: &AgentContext,
        allowed_actions: Option<AllowedActionSet>,
        interaction_kind: Option<mez_agent::ModelInteractionKind>,
        previous_request: Option<&ModelRequest>,
        progress: Option<tokio::sync::mpsc::Sender<mez_agent::StreamingSayEvent>>,
        limits: AgentTurnLimits,
    ) -> Result<AgentTurnExecution> {
        let environment = ProductAgentTurnEnvironment {
            runner: self,
            previous_request,
            progress,
            provider_interaction_index: std::sync::atomic::AtomicUsize::new(0),
            summary_stopped: Default::default(),
        };
        self.run_turn_with_deadline(
            ledger,
            turn,
            context,
            allowed_actions,
            interaction_kind,
            limits,
            environment,
            None,
        )
        .await
    }

    /// Original monitored worker's active deadline; no policy or fresh allowance
    /// comes from the clock. Ordinary callers retain the fixed timeout above.
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn run_turn_with_budget_deadline(
        &self,
        ledger: &mut AgentTurnLedger,
        turn: AgentTurnRecord,
        context: &AgentContext,
        allowed_actions: Option<AllowedActionSet>,
        interaction_kind: Option<mez_agent::ModelInteractionKind>,
        previous_request: Option<&ModelRequest>,
        progress: Option<tokio::sync::mpsc::Sender<mez_agent::StreamingSayEvent>>,
        limits: AgentTurnLimits,
        clock: Option<
            &crate::integrations::agent::provider::budget_deadline::ProviderBudgetDeadline,
        >,
    ) -> Result<AgentTurnExecution> {
        let environment = ProductAgentTurnEnvironment {
            runner: self,
            previous_request,
            progress,
            provider_interaction_index: std::sync::atomic::AtomicUsize::new(0),
            summary_stopped: Default::default(),
        };
        self.run_turn_with_deadline(
            ledger,
            turn,
            context,
            allowed_actions,
            interaction_kind,
            limits,
            environment,
            clock,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn run_turn_with_deadline(
        &self,
        ledger: &mut AgentTurnLedger,
        turn: AgentTurnRecord,
        context: &AgentContext,
        allowed_actions: Option<AllowedActionSet>,
        interaction_kind: Option<mez_agent::ModelInteractionKind>,
        limits: AgentTurnLimits,
        environment: ProductAgentTurnEnvironment<'_, '_, P>,
        clock: Option<
            &crate::integrations::agent::provider::budget_deadline::ProviderBudgetDeadline,
        >,
    ) -> Result<AgentTurnExecution> {
        let now_unix_millis = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|duration| duration.as_millis().min(u128::from(u64::MAX)) as u64)
            .unwrap_or(0);
        let timeout_ms = mez_agent::agent_turn_remaining_timeout_ms(
            turn.started_at_unix_seconds,
            turn.deadline_at_unix_millis,
            now_unix_millis,
        )
        .ok_or_else(|| {
            MezError::invalid_state("agent turn deadline expired before provider dispatch")
        })?;
        let limits = AgentTurnLimits {
            timeout_ms,
            ..limits
        };
        let turn_id = turn.turn_id.clone();
        // Keep the large lower state machine off each enclosing adapter frame;
        // adding a deadline projection must not multiply stack storage.
        let future = Box::pin(mez_agent::run_agent_turn_async_with_limits(
            &environment,
            ledger,
            turn,
            context,
            allowed_actions,
            interaction_kind,
            limits,
        ));
        let allowance = std::time::Duration::from_millis(limits.timeout_ms);
        let result = match clock {
            Some(clock) => clock.timeout(allowance, future).await,
            None => tokio::time::timeout(allowance, future)
                .await
                .map_err(|_| ()),
        };
        match result {
            Ok(result) => retain_summary_stop(result, &environment.summary_stopped),
            Err(_) => {
                ledger.finish_turn(&turn_id, mez_agent::AgentTurnState::Failed)?;
                Err(MezError::invalid_state(format!(
                    "agent turn exceeded total deadline of {} ms",
                    limits.timeout_ms
                )))
            }
        }
    }
}
