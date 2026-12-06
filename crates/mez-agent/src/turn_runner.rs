//! Canonical provider-independent production turn orchestration.
//!
//! This module owns the async provider negotiation loop used by production.
//! Product request assembly, provider transport, MAAP validation, action
//! planning, and failure-summary I/O are injected through `AgentTurnEnvironment`.
//! The orchestrator owns recovery budgets, durable request promotion, response
//! accounting, terminal ledger transitions, and execution projection.

use std::collections::BTreeSet;
use std::error::Error;

use crate::action_recovery::capability_continuation_signature;
use crate::{
    ActionResult, AgentAction, AgentContext, AgentTurnExecution, AgentTurnLedger,
    AgentTurnLedgerError, AgentTurnNegotiation, AgentTurnProviderFailureDecision, AgentTurnRecord,
    AgentTurnResponseDecision, AgentTurnState, AllowedActionSet, BatchContinuationError,
    BatchContinuationInput, BatchContinuationPlan, BatchValidationFailure, MaapBatch,
    McpPromptTool, ModelInteractionKind, ModelMessage, ModelRequest, ModelResponse,
    ProviderErrorRetryClass, ProviderResponseAcceptance, append_maap_repair_evidence,
    apply_default_action_gates, maap_repair_request, plan_batch_continuation,
    plan_turn_execution_from_batch,
};

/// Default number of ephemeral repairs accepted during one provider negotiation phase.
pub const DEFAULT_MAAP_REPAIR_ATTEMPT_LIMIT: usize = 5;

/// Maximum provider interactions accepted during one canonical agent turn.
pub const DEFAULT_AGENT_TURN_INTERACTION_LIMIT: usize = 16;

/// Turn-wide bounds and the independent phase-local MAAP repair allowance.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AgentTurnLimits {
    /// Maximum provider requests sent during one turn.
    pub max_provider_interactions: usize,
    /// Corrective calls allowed per MAAP negotiation phase; zero disables them.
    pub maap_repair_attempt_limit: usize,
    /// Maximum elapsed time for the complete turn, enforced by async adapters.
    pub timeout_ms: u64,
    /// Finite replacement retry budget and backoff, captured at dispatch.
    /// Unlimited transport mode never extends incomplete inference retries.
    pub provider_retry_policy: crate::ProviderRetryPolicy,
    /// Reservations already spent by the same turn before this invocation.
    pub provider_retry_attempt_offset: u64,
    /// Provider calls consumed before this invocation; consulted when an
    /// incomplete sequence first activates the original turn-wide ceiling.
    pub provider_call_offset: usize,
    /// Whether an earlier invocation activated incomplete replacement bounds.
    pub incomplete_sequence_active: bool,
}

impl Default for AgentTurnLimits {
    fn default() -> Self {
        Self {
            max_provider_interactions: DEFAULT_AGENT_TURN_INTERACTION_LIMIT,
            maap_repair_attempt_limit: DEFAULT_MAAP_REPAIR_ATTEMPT_LIMIT,
            timeout_ms: crate::DEFAULT_AGENT_TURN_TIMEOUT_MS,
            provider_retry_policy: crate::DEFAULT_PROVIDER_RETRY_POLICY,
            provider_retry_attempt_offset: 0,
            provider_call_offset: 0,
            incomplete_sequence_active: false,
        }
    }
}

/// Normalized provider failure facts consumed by canonical recovery policy.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentTurnProviderFailure {
    /// Whether malformed provider output can be repaired with a corrective request.
    pub repairable_malformed_output: bool,
    /// Retry category used to distinguish runtime recovery from summarization.
    pub retry_class: ProviderErrorRetryClass,
    /// Secret-safe provider failure message.
    pub message: String,
    /// Secret-safe raw provider output used only for ephemeral repair context.
    pub raw_text: String,
}

/// Product effects and policy required by canonical turn orchestration.
#[allow(async_fn_in_trait)]
pub trait AgentTurnEnvironment {
    /// Product error projected by request, provider, validation, and planning adapters.
    type Error: Error + From<AgentTurnLedgerError>;

    /// Returns the provider identity expected on every response.
    fn provider_id(&self) -> &str;

    /// Assembles the initial provider-neutral request for one turn.
    fn assemble_request(
        &self,
        turn: &AgentTurnRecord,
        context: &AgentContext,
    ) -> Result<ModelRequest, Self::Error>;

    /// Returns the last concrete request emitted for this logical turn.
    fn previous_request(&self) -> Option<&ModelRequest> {
        None
    }

    /// Applies provider-specific request-chain invariants immediately before send.
    fn prepare_request(
        &self,
        _request: &mut ModelRequest,
        _previous: Option<&ModelRequest>,
    ) -> Result<(), Self::Error> {
        Ok(())
    }

    /// Returns MCP tools exposed to default action-gating policy.
    fn available_mcp_tools(&self) -> &[McpPromptTool];

    /// Reports whether persistent-memory actions may be exposed.
    fn memory_actions_enabled(&self) -> bool;

    /// Reports whether local issue actions may be exposed.
    fn issue_actions_enabled(&self) -> bool;

    /// Sends one provider request through the concrete transport.
    async fn send_request(&self, request: &ModelRequest) -> Result<ModelResponse, Self::Error>;

    /// Waits before an exact incomplete-inference replacement. Async product
    /// adapters sleep inside the existing deadline/cancellation-owned future;
    /// deterministic test adapters may complete immediately. No output from
    /// the rejected attempt may be promoted while this wait is in progress.
    async fn wait_provider_retry(&self, _delay_ms: u64) {}

    /// Classifies one provider failure for canonical recovery progression.
    fn provider_failure(&self, error: &Self::Error) -> AgentTurnProviderFailure;

    /// Retains canonical diagnostic facts on an error without changing its kind.
    fn with_recovery_facts(
        &self,
        error: Self::Error,
        _facts: crate::recovery_attribution::RecoveryFacts,
    ) -> Self::Error {
        error
    }

    /// Returns counters already observed before a provider/output failure.
    /// Defaults to no observation; never invents a successful model response.
    fn failed_response_usage(&self, _error: &Self::Error) -> crate::ModelTokenUsage {
        crate::ModelTokenUsage::default()
    }

    /// Retains cumulative observed expense across a returned or summarized error.
    /// Error classification, payload evidence and recovery authority stay intact.
    fn with_accumulated_response_usage(
        &self,
        error: Self::Error,
        _usage: crate::ModelTokenUsage,
    ) -> Self::Error {
        error
    }

    /// Validates one parsed action batch against product-owned policy facts.
    fn validate_batch(&self, turn: &AgentTurnRecord, batch: &MaapBatch) -> Result<(), Self::Error>;

    /// Plans the initial result state for one accepted action.
    fn plan_action_result(
        &self,
        turn: &AgentTurnRecord,
        action: &AgentAction,
    ) -> Result<ActionResult, Self::Error>;

    /// Reports whether one action-planning error is correctable by re-emitting.
    ///
    /// Planning runs before the turn executes, so a repairable planning failure
    /// spends the same bounded recovery budget a batch-validation failure does.
    /// Every other kind stays terminal, which keeps controller invariants
    /// (missing internal plan inputs, controller-owned payloads) out of the
    /// model's repair surface; environments that never repair planning keep the
    /// default.
    fn planning_error_is_repairable(&self, _error: &Self::Error) -> bool {
        false
    }

    /// Constructs a product invalid-argument error without coupling the lower crate to it.
    fn invalid_args(&self, message: String) -> Self::Error;

    /// Constructs a product invalid-state error without coupling the lower crate to it.
    fn invalid_state(&self, message: String) -> Self::Error;

    /// Returns the stable model-safe message for one product error.
    fn error_message<'a>(&self, error: &'a Self::Error) -> &'a str;

    /// Attempts a best-effort user-facing summary of a provider failure.
    async fn summarize_provider_failure(
        &self,
        turn: &AgentTurnRecord,
        previous_request: &ModelRequest,
        error: &Self::Error,
        latest_response_usage: crate::ModelTokenUsage,
    ) -> Option<AgentTurnExecution>;

    /// Attempts a best-effort user-facing summary of a controller failure.
    async fn summarize_controller_failure(
        &self,
        turn: &AgentTurnRecord,
        previous_request: &ModelRequest,
        failed_response: ModelResponse,
        error: &Self::Error,
        stage: &'static str,
    ) -> Option<AgentTurnExecution>;
}

/// Projects a canonical ledger result into the product environment error type.
fn project_ledger_result<T, E>(result: Result<T, AgentTurnLedgerError>) -> Result<T, E>
where
    E: From<AgentTurnLedgerError>,
{
    result.map_err(E::from)
}

/// Executes one production agent turn through injected product effects.
///
/// The returned execution is canonical and may be running when product action
/// adapters still need to dispatch approved work. Ledger failures and product
/// adapter failures are returned through `AgentTurnEnvironment::Error`.
pub async fn run_agent_turn_async<E: AgentTurnEnvironment>(
    environment: &E,
    ledger: &mut AgentTurnLedger,
    turn: AgentTurnRecord,
    context: &AgentContext,
    allowed_actions: Option<AllowedActionSet>,
    interaction_kind: Option<ModelInteractionKind>,
) -> Result<AgentTurnExecution, E::Error> {
    run_agent_turn_async_with_limits(
        environment,
        ledger,
        turn,
        context,
        allowed_actions,
        interaction_kind,
        AgentTurnLimits::default(),
    )
    .await
}

/// Executes one production agent turn with explicit turn-wide bounds.
#[allow(clippy::too_many_arguments)]
pub async fn run_agent_turn_async_with_limits<E: AgentTurnEnvironment>(
    environment: &E,
    ledger: &mut AgentTurnLedger,
    turn: AgentTurnRecord,
    context: &AgentContext,
    allowed_actions: Option<AllowedActionSet>,
    interaction_kind: Option<ModelInteractionKind>,
    limits: AgentTurnLimits,
) -> Result<AgentTurnExecution, E::Error> {
    let mut trace = crate::recovery_attribution::RecoveryTrace::default();
    let result = run_agent_turn_inner(
        environment,
        ledger,
        turn,
        context,
        allowed_actions,
        interaction_kind,
        limits,
        &mut trace,
    )
    .await;
    match result {
        Ok(mut execution) => {
            if let Some(facts) = trace.facts {
                execution.request.messages.set_recovery_facts(facts);
            }
            Ok(execution)
        }
        Err(error) => match trace.facts {
            Some(facts) => Err(environment.with_recovery_facts(error, facts)),
            None => Err(error),
        },
    }
}

/// Owns the unchanged negotiation policy while publishing request-local facts.
#[allow(clippy::too_many_arguments)]
async fn run_agent_turn_inner<E: AgentTurnEnvironment>(
    environment: &E,
    ledger: &mut AgentTurnLedger,
    turn: AgentTurnRecord,
    context: &AgentContext,
    allowed_actions: Option<AllowedActionSet>,
    interaction_kind: Option<ModelInteractionKind>,
    limits: AgentTurnLimits,
    trace: &mut crate::recovery_attribution::RecoveryTrace,
) -> Result<AgentTurnExecution, E::Error> {
    use crate::recovery_attribution::{RecoveryDisposition as Disposition, RecoveryStage as Stage};
    if limits.max_provider_interactions == 0 {
        return Err(environment.invalid_args(
            "agent turn provider interaction limit must be greater than zero".to_string(),
        ));
    }
    if limits.timeout_ms == 0 {
        return Err(
            environment.invalid_args("agent turn timeout must be greater than zero".to_string())
        );
    }
    project_ledger_result(ledger.start_turn(turn.clone()))?;
    let mut request = environment.assemble_request(&turn, context)?;
    apply_model_request_control(&mut request, allowed_actions, interaction_kind);
    apply_default_action_gates(
        &mut request,
        environment.available_mcp_tools(),
        environment.memory_actions_enabled(),
        environment.issue_actions_enabled(),
    );
    let mut negotiation =
        AgentTurnNegotiation::new(request.clone(), limits.maap_repair_attempt_limit);
    // Actor redispatch starts from canonical context; derive guidance only
    // after action gates, and keep it out of the durable request baseline.
    crate::action_recovery::append_missing_action_type_correction(&mut request);
    let mut provider_interactions = 0usize;
    let mut incomplete_retry_attempts = 0u64;
    let mut incomplete_sequence = limits.incomplete_sequence_active;
    let mut continuation_signatures = BTreeSet::new();
    let mut previous_request = environment.previous_request().cloned();

    let execution = loop {
        if provider_interactions >= limits.max_provider_interactions
            || (incomplete_sequence
                && provider_interactions.saturating_add(limits.provider_call_offset)
                    >= limits.max_provider_interactions)
        {
            trace.finish(None, Disposition::InteractionLimit, false);
            project_ledger_result(ledger.finish_turn(&turn.turn_id, AgentTurnState::Failed))?;
            let error = environment.invalid_state(format!(
                "agent turn exceeded provider interaction limit of {}",
                limits.max_provider_interactions
            ));
            return Err(environment
                .with_accumulated_response_usage(error, negotiation.cumulative_response_usage()));
        }
        append_request_state_transition(&mut request);
        if let Err(error) = environment.prepare_request(&mut request, previous_request.as_ref()) {
            trace.finish(
                Some(Stage::ControllerInvariant),
                if request.interaction_kind == ModelInteractionKind::MaapRepair {
                    Disposition::RepairUnavailable
                } else {
                    Disposition::Rejected
                },
                false,
            );
            return Err(error);
        }
        let response_request = request.clone();
        previous_request = Some(response_request.clone());
        let provider_result = loop {
            provider_interactions = provider_interactions.saturating_add(1);
            trace.start_request(
                &response_request,
                provider_interactions,
                limits.max_provider_interactions,
                negotiation.recovery_phase(),
                negotiation.recovery_attempts(),
                negotiation.recovery_limit(),
            );
            let result = environment.send_request(&response_request).await;
            let Err(error) = result else { break result };
            if environment.provider_failure(&error).retry_class
                != ProviderErrorRetryClass::RetryableIncomplete
            {
                break Err(error);
            }
            incomplete_sequence = true;
            // Incomplete native items and plausible action JSON are expense,
            // not accepted model output. Observe only counters, preserving the
            // durable negotiation and the exact prepared request unchanged.
            negotiation.observe_response(environment.failed_response_usage(&error), None, &[]);
            let error = environment
                .with_accumulated_response_usage(error, negotiation.cumulative_response_usage());
            if provider_interactions.saturating_add(limits.provider_call_offset)
                >= limits.max_provider_interactions
            {
                trace.finish(
                    Some(Stage::ProviderOutput),
                    Disposition::InteractionLimit,
                    false,
                );
                return Err(error);
            }
            if !limits.provider_retry_policy.should_retry(
                incomplete_retry_attempts.saturating_add(limits.provider_retry_attempt_offset),
                ProviderErrorRetryClass::RetryableIncomplete,
            ) {
                trace.finish(
                    Some(Stage::ProviderOutput),
                    Disposition::BudgetExhausted,
                    false,
                );
                return Err(error);
            }
            incomplete_retry_attempts = incomplete_retry_attempts.saturating_add(1);
            if let Some(facts) = &mut trace.facts {
                facts.incomplete_retries_reserved = incomplete_retry_attempts;
            }
            environment
                .wait_provider_retry(limits.provider_retry_policy.delay_ms(
                    incomplete_retry_attempts.saturating_add(limits.provider_retry_attempt_offset),
                    None,
                    None,
                ))
                .await;
        };
        let mut response = match provider_result {
            Ok(response) => response,
            Err(error) => {
                negotiation.observe_response(environment.failed_response_usage(&error), None, &[]);
                let error = environment.with_accumulated_response_usage(
                    error,
                    negotiation.cumulative_response_usage(),
                );
                let failure = environment.provider_failure(&error);
                match negotiation.advance_provider_failure(
                    failure.repairable_malformed_output,
                    failure.retry_class,
                ) {
                    AgentTurnProviderFailureDecision::RecoverMalformedOutput { attempt } => {
                        trace.observe_budget(
                            negotiation.recovery_phase(),
                            attempt,
                            negotiation.recovery_limit(),
                        );
                        trace.finish(Some(Stage::ProviderOutput), Disposition::Unknown, false);
                        negotiation.update_durable_request(|durable_request| {
                            append_maap_repair_evidence(durable_request, &failure.message, attempt);
                        });
                        request = maap_repair_request(
                            &response_request,
                            &failure.message,
                            &failure.raw_text,
                            attempt,
                        );
                        continue;
                    }
                    AgentTurnProviderFailureDecision::ReturnToRuntime => {
                        trace.finish(
                            Some(Stage::ProviderOutput),
                            Disposition::ReturnedToRuntime,
                            false,
                        );
                        return Err(error);
                    }
                    AgentTurnProviderFailureDecision::Summarize => {
                        trace.observe_budget(
                            negotiation.recovery_phase(),
                            negotiation.recovery_attempts(),
                            negotiation.recovery_limit(),
                        );
                        trace.finish(
                            Some(Stage::ProviderOutput),
                            if failure.repairable_malformed_output {
                                Disposition::BudgetExhausted
                            } else if response_request.interaction_kind
                                == ModelInteractionKind::MaapRepair
                            {
                                Disposition::RepairRequestFailed
                            } else {
                                Disposition::Rejected
                            },
                            false,
                        );
                    }
                }
                if let Some(execution) = environment
                    .summarize_provider_failure(
                        &turn,
                        &response_request,
                        &error,
                        negotiation.latest_response_usage(),
                    )
                    .await
                {
                    project_ledger_result(
                        ledger.finish_turn(&turn.turn_id, AgentTurnState::Failed),
                    )?;
                    return Ok(execution);
                }
                project_ledger_result(ledger.finish_turn(&turn.turn_id, AgentTurnState::Failed))?;
                return Err(error);
            }
        };

        let response_decision = negotiation.advance_provider_response(
            &response_request,
            environment.provider_id(),
            &response.provider,
            response_request.interaction_kind == ModelInteractionKind::MaapRepair,
            response.action_batch.is_some()
                || response_request.interaction_kind.expects_structured_json(),
            response.usage,
            response.latest_request_usage,
            &response.quota_usage,
        );
        if let AgentTurnResponseDecision::Reject(
            response_acceptance @ ProviderResponseAcceptance::ProviderIdentityMismatch,
        ) = response_decision
        {
            trace.finish(
                Some(Stage::ControllerInvariant),
                Disposition::Rejected,
                false,
            );
            let error = environment.invalid_state(
                response_acceptance
                    .rejection_message()
                    .unwrap_or("provider response identity does not match the active provider")
                    .to_string(),
            );
            let stage = response_acceptance
                .rejection_stage()
                .unwrap_or("provider_identity");
            if let Some(execution) = environment
                .summarize_controller_failure(
                    &turn,
                    &response_request,
                    response.clone(),
                    &error,
                    stage,
                )
                .await
            {
                project_ledger_result(ledger.finish_turn(&turn.turn_id, AgentTurnState::Failed))?;
                return Ok(execution);
            }
            project_ledger_result(ledger.finish_turn(&turn.turn_id, AgentTurnState::Failed))?;
            return Err(error);
        }

        if response_request.interaction_kind.expects_structured_json() {
            trace.finish(None, Disposition::NotRequired, false);
            response.usage = negotiation.cumulative_response_usage();
            response.quota_usage = negotiation.latest_quota_usage().to_vec();
            project_ledger_result(ledger.finish_turn(&turn.turn_id, AgentTurnState::Completed))?;
            return Ok(AgentTurnExecution {
                request: negotiation.durable_request().clone(),
                response,
                latest_response_usage: negotiation.latest_response_usage(),
                routing_token_usage_by_model: std::collections::BTreeMap::new(),
                action_results: Vec::new(),
                final_turn: true,
                terminal_state: AgentTurnState::Completed,
            });
        }

        let Some(batch) = &response.action_batch else {
            let error = environment.invalid_args(
                "provider response did not include a parsed MAAP action_batch".to_string(),
            );
            if let AgentTurnResponseDecision::RecoverMissingActionBatch { attempt } =
                response_decision
            {
                trace.observe_budget(
                    negotiation.recovery_phase(),
                    attempt,
                    negotiation.recovery_limit(),
                );
                trace.finish(Some(Stage::MissingBatch), Disposition::Unknown, false);
                negotiation.update_durable_request(|durable_request| {
                    append_maap_repair_evidence(
                        durable_request,
                        environment.error_message(&error),
                        attempt,
                    );
                });
                request = maap_repair_request(
                    &response_request,
                    environment.error_message(&error),
                    &response.raw_text,
                    attempt,
                );
                continue;
            }
            trace.finish(
                Some(Stage::MissingBatch),
                Disposition::BudgetExhausted,
                false,
            );
            project_ledger_result(ledger.finish_turn(&turn.turn_id, AgentTurnState::Failed))?;
            response.usage = negotiation.cumulative_response_usage();
            response.quota_usage = negotiation.latest_quota_usage().to_vec();
            return Ok(failed_validation_execution_with_summary(
                environment,
                &turn,
                negotiation.durable_request().clone(),
                response,
                negotiation.latest_response_usage(),
                &error,
                "maap_missing_action_batch",
            )
            .await);
        };

        let continuation = plan_batch_continuation(
            BatchContinuationInput {
                response_request: &response_request,
                response_raw_text: &response.raw_text,
                batch,
                active_request: &request,
            },
            &mut negotiation,
            || {
                environment.validate_batch(&turn, batch).map_err(|error| {
                    let message = environment.error_message(&error).to_string();
                    BatchValidationFailure::new(error, message)
                })
            },
        );
        match continuation {
            Ok(BatchContinuationPlan::Continue(next_request)) => {
                trace.observe_budget(
                    negotiation.recovery_phase(),
                    negotiation.recovery_attempts(),
                    negotiation.recovery_limit(),
                );
                if next_request.interaction_kind == ModelInteractionKind::MaapRepair {
                    trace.finish(negotiation.recovery_stage(), Disposition::Unknown, false);
                }
                if let Some(signature) = capability_continuation_signature(batch, &next_request)
                    && !continuation_signatures.insert(signature.clone())
                {
                    let error = environment.invalid_args(format!(
                        "capability continuation made no progress: {}",
                        signature.diagnostic()
                    ));
                    trace.finish(
                        Some(Stage::ControllerInvariant),
                        Disposition::Rejected,
                        false,
                    );
                    project_ledger_result(
                        ledger.finish_turn(&turn.turn_id, AgentTurnState::Failed),
                    )?;
                    response.usage = negotiation.cumulative_response_usage();
                    response.quota_usage = negotiation.latest_quota_usage().to_vec();
                    return Ok(failed_validation_execution_with_summary(
                        environment,
                        &turn,
                        negotiation.durable_request().clone(),
                        response,
                        negotiation.latest_response_usage(),
                        &error,
                        "capability_no_progress",
                    )
                    .await);
                }
                if provider_interactions >= limits.max_provider_interactions {
                    trace.finish(None, Disposition::InteractionLimit, false);
                    let error = environment.invalid_state(format!(
                        "agent turn exceeded provider interaction limit of {}",
                        limits.max_provider_interactions
                    ));
                    project_ledger_result(
                        ledger.finish_turn(&turn.turn_id, AgentTurnState::Failed),
                    )?;
                    response.usage = negotiation.cumulative_response_usage();
                    response.quota_usage = negotiation.latest_quota_usage().to_vec();
                    return Ok(failed_validation_execution_with_summary(
                        environment,
                        &turn,
                        negotiation.durable_request().clone(),
                        response,
                        negotiation.latest_response_usage(),
                        &error,
                        "turn_interaction_limit",
                    )
                    .await);
                }
                request = *next_request;
                continue;
            }
            Ok(BatchContinuationPlan::Execute) => {
                response.usage = negotiation.cumulative_response_usage();
                response.quota_usage = negotiation.latest_quota_usage().to_vec();
                // Planning is the last step before execution, and the model can
                // correct a repairable planning failure by re-emitting the batch:
                // route it through the same bounded recovery budget the validation
                // failures spend. Every other kind keeps its terminal error.
                match plan_turn_execution_from_batch(
                    &turn,
                    context,
                    negotiation.durable_request().clone(),
                    response.clone(),
                    negotiation.latest_response_usage(),
                    batch,
                    |action| environment.plan_action_result(&turn, action),
                ) {
                    Ok(execution) => {
                        trace.finish(
                            None,
                            if trace
                                .facts
                                .as_ref()
                                .is_some_and(|facts| facts.attempts_reserved > 0)
                            {
                                Disposition::CorrectedBatchAccepted
                            } else {
                                Disposition::NotRequired
                            },
                            true,
                        );
                        break execution;
                    }
                    Err(error) => {
                        let repairable = environment.planning_error_is_repairable(&error);
                        if repairable && negotiation.record_recovery_attempt() {
                            let attempt = negotiation.recovery_attempts();
                            trace.observe_budget(
                                negotiation.recovery_phase(),
                                attempt,
                                negotiation.recovery_limit(),
                            );
                            trace.finish(Some(Stage::ActionPlanning), Disposition::Unknown, false);
                            negotiation.update_durable_request(|durable_request| {
                                append_maap_repair_evidence(
                                    durable_request,
                                    environment.error_message(&error),
                                    attempt,
                                );
                            });
                            request = maap_repair_request(
                                &response_request,
                                environment.error_message(&error),
                                &response.raw_text,
                                attempt,
                            );
                            continue;
                        }
                        trace.finish(
                            Some(Stage::ActionPlanning),
                            if repairable {
                                Disposition::BudgetExhausted
                            } else {
                                Disposition::Rejected
                            },
                            false,
                        );
                        project_ledger_result(
                            ledger.finish_turn(&turn.turn_id, AgentTurnState::Failed),
                        )?;
                        return Err(error);
                    }
                }
            }
            Err(rejection) => {
                trace.observe_budget(
                    negotiation.recovery_phase(),
                    negotiation.recovery_attempts(),
                    negotiation.recovery_limit(),
                );
                let stage = match rejection.stage {
                    "allowed_actions" => Stage::AllowedActions,
                    "maap_validation" => Stage::BatchValidation,
                    _ => Stage::ControllerInvariant,
                };
                trace.finish(
                    Some(stage),
                    if matches!(stage, Stage::AllowedActions | Stage::BatchValidation) {
                        Disposition::BudgetExhausted
                    } else {
                        Disposition::Rejected
                    },
                    false,
                );
                let error = match rejection.error {
                    BatchContinuationError::Recovery(error) => {
                        environment.invalid_args(error.message().to_string())
                    }
                    BatchContinuationError::Product(error) => error,
                };
                project_ledger_result(ledger.finish_turn(&turn.turn_id, AgentTurnState::Failed))?;
                response.usage = negotiation.cumulative_response_usage();
                response.quota_usage = negotiation.latest_quota_usage().to_vec();
                return Ok(failed_validation_execution_with_summary(
                    environment,
                    &turn,
                    negotiation.durable_request().clone(),
                    response,
                    negotiation.latest_response_usage(),
                    &error,
                    rejection.stage,
                )
                .await);
            }
        }
    };

    if execution.terminal_state != AgentTurnState::Running {
        project_ledger_result(ledger.finish_turn(&turn.turn_id, execution.terminal_state))?;
    }
    Ok(execution)
}

/// Applies actor-owned action-surface and interaction state to one assembled
/// provider request.
///
/// An explicit interaction kind always wins. Supplying only an allowed action
/// surface selects ordinary action execution, matching the provider runner's
/// historical behavior for pre-authorized turns. Product diagnostics and
/// external worker dispatches use this helper so the traced request cannot
/// diverge from the request the provider receives.
pub fn apply_model_request_control(
    request: &mut ModelRequest,
    allowed_actions: Option<AllowedActionSet>,
    interaction_kind: Option<ModelInteractionKind>,
) {
    if let Some(allowed_actions) = allowed_actions {
        if interaction_kind.is_none() {
            request.interaction_kind = ModelInteractionKind::ActionExecution;
        }
        request.allowed_actions = allowed_actions;
    }
    if let Some(interaction_kind) = interaction_kind {
        select_model_interaction_kind(request, interaction_kind);
    }
}

/// Appends the authoritative interaction and action surface only when it
/// differs from the latest state already present in request chronology.
///
/// Accepted request state is promoted into durable chronology, so rebuilt
/// continuations and later ordinary turns retain the original block in place.
/// A changed controller state appends one new immutable transition.
pub fn append_request_state_transition(request: &mut ModelRequest) {
    const REQUEST_STATE_HEADER: &str = "[Mezzanine request state]";

    if !request.interaction_kind.expects_maap_batch() {
        return;
    }
    let state = format!(
        "interaction_kind={}\nallowed_actions={}",
        request.interaction_kind.as_str(),
        request.allowed_actions.action_type_names().join(",")
    );
    let latest_state = request.messages.iter().rev().find(|message| {
        matches!(
            message.source,
            crate::ContextSourceKind::RuntimeHint | crate::ContextSourceKind::CommittedEvidence
        ) && message.placement == crate::ContextPlacement::ConversationAppend
            && message.content.starts_with(REQUEST_STATE_HEADER)
    });
    if latest_state.is_some_and(|message| message.content.ends_with(&state)) {
        return;
    }
    let insert_at = request.messages.len();
    request.messages.insert(
        insert_at,
        ModelMessage {
            role: crate::ModelMessageRole::Context,
            source: crate::ContextSourceKind::RuntimeHint,
            placement: crate::ContextPlacement::ConversationAppend,
            content: format!("{REQUEST_STATE_HEADER}\n{state}"),
        },
    );
}

/// Applies one controller-owned exceptional interaction before provider gates
/// or recovery progression can clone the active request.
pub fn select_model_interaction_kind(
    request: &mut ModelRequest,
    interaction_kind: ModelInteractionKind,
) {
    request.messages.retain(|message| {
        !(message.source == crate::ContextSourceKind::System
            && message.content.starts_with("[Mezzanine interaction mode:"))
            && !(message.source == crate::ContextSourceKind::RuntimeHint
                && message
                    .content
                    .starts_with(crate::action_recovery::MAAP_REPAIR_GUIDANCE_PREFIX))
    });
    request.interaction_kind = interaction_kind;
    let Some(instruction) = interaction_kind.system_instruction() else {
        return;
    };
    let insert_at = request
        .messages
        .iter()
        .position(|message| message.placement != crate::ContextPlacement::StablePrefix)
        .unwrap_or(request.messages.len());
    request.messages.insert(
        insert_at,
        ModelMessage {
            role: crate::ModelMessageRole::System,
            source: crate::ContextSourceKind::System,
            placement: crate::ContextPlacement::StablePrefix,
            content: format!(
                "[Mezzanine interaction mode: {}]\n{instruction}",
                interaction_kind.as_str()
            ),
        },
    );
}

/// Builds a terminal validation failure and lets the product adapter summarize it.
async fn failed_validation_execution_with_summary<E: AgentTurnEnvironment>(
    environment: &E,
    turn: &AgentTurnRecord,
    request: ModelRequest,
    mut response: ModelResponse,
    latest_response_usage: crate::ModelTokenUsage,
    error: &E::Error,
    stage: &'static str,
) -> AgentTurnExecution {
    response.latest_request_usage =
        (latest_response_usage.input_tokens > 0).then_some(latest_response_usage);
    response.raw_text = format!(
        "{}\nmaap_validation_error: {}",
        response.raw_text,
        environment.error_message(error)
    );
    let failed = AgentTurnExecution {
        request: request.clone(),
        response,
        latest_response_usage,
        routing_token_usage_by_model: std::collections::BTreeMap::new(),
        action_results: Vec::new(),
        final_turn: true,
        terminal_state: AgentTurnState::Failed,
    };
    environment
        .summarize_controller_failure(turn, &request, failed.response.clone(), error, stage)
        .await
        .unwrap_or(failed)
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::collections::VecDeque;
    use std::fmt;
    use std::future::Future;
    use std::pin::pin;
    use std::task::{Context, Poll, Waker};

    use super::*;
    use crate::{
        AgentActionPayload, AgentCapability, AgentTurnTrigger, ContextBlock, ContextSourceKind,
        ModelMessage, ModelMessageRole, ModelTokenUsage, SayStatus,
    };

    /// Product-shaped test error used by every fake environment boundary.
    #[derive(Debug, Clone)]
    struct TestError(String);

    impl fmt::Display for TestError {
        fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            formatter.write_str(&self.0)
        }
    }

    impl Error for TestError {}

    impl From<AgentTurnLedgerError> for TestError {
        fn from(error: AgentTurnLedgerError) -> Self {
            Self(error.to_string())
        }
    }

    /// Fake product environment that records canonical provider requests.
    struct FakeEnvironment {
        responses: RefCell<VecDeque<ModelResponse>>,
        requests: RefCell<Vec<ModelRequest>>,
    }

    thread_local! {
        /// Planning failure injected into the fake environment for one regression.
        ///
        /// Every turn regression shares the same fake environment struct, so the
        /// injection is kept beside the tests instead of widening each literal: the
        /// value carries the model-facing message and whether the environment
        /// classifies that failure as repairable. The fake environment reports the
        /// failure only until the first repair request is recorded, so a repaired
        /// turn can then complete.
        static INJECTED_PLANNING_FAILURE: RefCell<Option<(String, bool)>> =
            const { RefCell::new(None) };
        /// One synchronous fixture rejects only corrective preparation; guarded
        /// cleanup prevents leakage to another test on the same worker thread.
        static INJECTED_REPAIR_PREPARATION_FAILURE: RefCell<bool> = const { RefCell::new(false) };
    }

    /// Clears corrective-preparation injection even if its regression panics.
    struct InjectedRepairPreparationFailure;

    impl Drop for InjectedRepairPreparationFailure {
        fn drop(&mut self) {
            INJECTED_REPAIR_PREPARATION_FAILURE.with(|slot| *slot.borrow_mut() = false);
        }
    }

    /// Clears the injected planning failure when one regression ends.
    ///
    /// The injection is thread-local state shared by every turn regression, so it
    /// is set through a guard that clears on drop: a panic anywhere between the
    /// injection and the test's last assertion - including a runner invariant or
    /// the `Pending` panic in `run_ready` - must not leave the next test scheduled
    /// on the same worker thread with an injected planning failure.
    struct InjectedPlanningFailure;

    impl InjectedPlanningFailure {
        /// Injects one planning failure until the returned guard drops.
        fn inject(message: &str, repairable: bool) -> Self {
            INJECTED_PLANNING_FAILURE.with(|slot| {
                *slot.borrow_mut() = Some((message.to_string(), repairable));
            });
            Self
        }
    }

    impl Drop for InjectedPlanningFailure {
        fn drop(&mut self) {
            INJECTED_PLANNING_FAILURE.with(|slot| *slot.borrow_mut() = None);
        }
    }

    impl AgentTurnEnvironment for FakeEnvironment {
        type Error = TestError;

        fn provider_id(&self) -> &str {
            "test"
        }

        fn assemble_request(
            &self,
            turn: &AgentTurnRecord,
            _context: &AgentContext,
        ) -> Result<ModelRequest, Self::Error> {
            Ok(ModelRequest {
                provider: "test".to_string(),
                model: "test-model".to_string(),
                model_capabilities: Default::default(),
                max_input_tokens: None,
                reasoning_effort: None,
                thinking_enabled: None,
                latency_preference: None,
                prompt_cache_retention: None,
                max_output_tokens: None,
                temperature: None,
                prompt_cache_session_id: None,
                prompt_cache_lineage_id: None,
                turn_id: turn.turn_id.clone(),
                agent_id: turn.agent_id.clone(),
                available_mcp_tools: Vec::new(),
                memory_actions_enabled: false,
                issue_actions_enabled: false,
                interaction_kind: ModelInteractionKind::ActionExecution,
                allowed_actions: AllowedActionSet::say_only(),
                stop: None,
                messages: vec![ModelMessage {
                    role: ModelMessageRole::User,
                    source: ContextSourceKind::UserInstruction,
                    placement: crate::ContextPlacement::ConversationAppend,
                    content: "finish the task".to_string(),
                }]
                .into(),
            })
        }

        fn available_mcp_tools(&self) -> &[McpPromptTool] {
            &[]
        }

        fn prepare_request(
            &self,
            request: &mut ModelRequest,
            _previous: Option<&ModelRequest>,
        ) -> Result<(), Self::Error> {
            if request.interaction_kind == ModelInteractionKind::MaapRepair
                && INJECTED_REPAIR_PREPARATION_FAILURE.with(|slot| *slot.borrow())
            {
                return Err(TestError("corrective request preparation failed".into()));
            }
            Ok(())
        }

        fn memory_actions_enabled(&self) -> bool {
            false
        }

        fn issue_actions_enabled(&self) -> bool {
            false
        }

        async fn send_request(&self, request: &ModelRequest) -> Result<ModelResponse, Self::Error> {
            self.requests.borrow_mut().push(request.clone());
            self.responses
                .borrow_mut()
                .pop_front()
                .ok_or_else(|| TestError("fake provider response queue is empty".to_string()))
        }

        fn provider_failure(&self, error: &Self::Error) -> AgentTurnProviderFailure {
            AgentTurnProviderFailure {
                repairable_malformed_output: false,
                retry_class: ProviderErrorRetryClass::NonRetryable,
                message: error.to_string(),
                raw_text: String::new(),
            }
        }

        fn validate_batch(
            &self,
            _turn: &AgentTurnRecord,
            _batch: &MaapBatch,
        ) -> Result<(), Self::Error> {
            Ok(())
        }

        fn plan_action_result(
            &self,
            turn: &AgentTurnRecord,
            action: &AgentAction,
        ) -> Result<ActionResult, Self::Error> {
            let injected = INJECTED_PLANNING_FAILURE.with(|slot| slot.borrow().clone());
            if let Some((message, _)) = injected
                && self.requests.borrow().len() < 2
            {
                return Err(TestError(message));
            }
            Ok(ActionResult::succeeded(
                turn,
                action,
                vec!["completed".to_string()],
                None,
            ))
        }

        fn planning_error_is_repairable(&self, _error: &Self::Error) -> bool {
            INJECTED_PLANNING_FAILURE.with(|slot| {
                slot.borrow()
                    .as_ref()
                    .is_some_and(|(_, repairable)| *repairable)
            })
        }

        fn invalid_args(&self, message: String) -> Self::Error {
            TestError(message)
        }

        fn invalid_state(&self, message: String) -> Self::Error {
            TestError(message)
        }

        fn error_message<'a>(&self, error: &'a Self::Error) -> &'a str {
            &error.0
        }

        async fn summarize_provider_failure(
            &self,
            _turn: &AgentTurnRecord,
            _previous_request: &ModelRequest,
            _error: &Self::Error,
            _latest_response_usage: crate::ModelTokenUsage,
        ) -> Option<AgentTurnExecution> {
            None
        }

        async fn summarize_controller_failure(
            &self,
            _turn: &AgentTurnRecord,
            _previous_request: &ModelRequest,
            _failed_response: ModelResponse,
            _error: &Self::Error,
            _stage: &'static str,
        ) -> Option<AgentTurnExecution> {
            None
        }
    }

    /// Polls a fake-environment future that must never wait on external I/O.
    fn run_ready<T>(future: impl Future<Output = T>) -> T {
        let mut future = pin!(future);
        let waker = Waker::noop();
        let mut context = Context::from_waker(waker);
        match future.as_mut().poll(&mut context) {
            Poll::Ready(output) => output,
            Poll::Pending => panic!("fake turn environment unexpectedly returned pending"),
        }
    }

    /// Builds the stable turn identity shared by canonical runner regressions.
    fn test_turn() -> AgentTurnRecord {
        AgentTurnRecord {
            turn_id: "turn-1".to_string(),
            conversation_id: "conversation-1".to_string(),
            agent_id: "agent-1".to_string(),
            pane_id: "pane-1".to_string(),
            trigger: AgentTurnTrigger::UserPrompt,
            started_at_unix_seconds: 1,
            deadline_at_unix_millis: 0,
            policy_profile: "default".to_string(),
            model_profile: "default".to_string(),
            parent_turn_id: None,
            state: AgentTurnState::Queued,
            cooperation_mode: None,
            initial_capability: None,
        }
    }

    /// Builds the minimal user context shared by canonical runner regressions.
    fn test_context() -> AgentContext {
        AgentContext::new(vec![ContextBlock {
            source: ContextSourceKind::UserInstruction,
            placement: crate::ContextPlacement::ConversationAppend,
            label: "request".to_string(),
            content: "finish the task".to_string(),
        }])
        .expect("test context should be valid")
    }

    /// Verifies request state contains only model-relevant controller fields
    /// and appends a new transition only when either field changes.
    #[test]
    fn request_state_transition_is_initial_and_change_only() {
        let environment = FakeEnvironment {
            responses: RefCell::new(VecDeque::new()),
            requests: RefCell::new(Vec::new()),
        };
        let turn = test_turn();
        let mut request = environment
            .assemble_request(&turn, &test_context())
            .expect("test request should assemble");
        request.interaction_kind = ModelInteractionKind::ActionExecution;
        request.allowed_actions = AllowedActionSet::say_only();

        append_request_state_transition(&mut request);
        append_request_state_transition(&mut request);

        let request_states = request
            .messages
            .iter()
            .filter(|message| message.content.starts_with("[Mezzanine request state]"))
            .collect::<Vec<_>>();
        assert_eq!(request_states.len(), 1);
        assert_eq!(
            request_states[0].content,
            "[Mezzanine request state]\ninteraction_kind=action_execution\nallowed_actions=say"
        );
        assert!(!request_states[0].content.contains("generation="));

        request.allowed_actions = AllowedActionSet::action_execution_base();
        append_request_state_transition(&mut request);

        let request_states = request
            .messages
            .iter()
            .filter(|message| message.content.starts_with("[Mezzanine request state]"))
            .collect::<Vec<_>>();
        assert_eq!(request_states.len(), 2);
        assert!(request_states[1].content.ends_with(&format!(
            "interaction_kind=action_execution\nallowed_actions={}",
            request.allowed_actions.action_type_names().join(",")
        )));
    }

    /// Builds one provider response containing a single capability request.
    fn capability_response(
        _turn: &AgentTurnRecord,
        action_id: &str,
        capability: AgentCapability,
        reason: &str,
    ) -> ModelResponse {
        ModelResponse {
            provider: "test".to_string(),
            model: "test-model".to_string(),
            raw_text: format!("request {}", capability.as_str()),
            usage: ModelTokenUsage::default(),
            latest_request_usage: None,
            quota_usage: Vec::new(),
            action_batch: Some(MaapBatch {
                rationale: "request capability".to_string(),

                actions: vec![AgentAction {
                    id: action_id.to_string(),

                    payload: AgentActionPayload::RequestCapability {
                        capability,
                        reason: reason.to_string(),
                    },
                }],
            }),
            provider_transcript_events: Vec::new(),
        }
    }

    /// Builds one final response-only action for a successfully bounded turn.
    fn final_response(_turn: &AgentTurnRecord) -> ModelResponse {
        ModelResponse {
            provider: "test".to_string(),
            model: "test-model".to_string(),
            raw_text: "done".to_string(),
            usage: ModelTokenUsage::default(),
            latest_request_usage: None,
            quota_usage: Vec::new(),
            action_batch: Some(MaapBatch {
                rationale: "finish the task".to_string(),

                actions: vec![AgentAction {
                    id: "say-final".to_string(),

                    payload: AgentActionPayload::Say {
                        status: SayStatus::Final,
                        text: "Done.".to_string(),
                        content_type: "text/plain".to_string(),
                    },
                }],
            }),
            provider_transcript_events: Vec::new(),
        }
    }

    /// Fault-injecting environment used only by incomplete-inference tests.
    /// Successful negotiation remains owned by the ordinary fake environment;
    /// injected failures consume neither its responses nor executable output.
    struct IncompleteEnvironment {
        inner: FakeEnvironment,
        failures: std::collections::BTreeSet<usize>,
        waits: RefCell<Vec<u64>>,
    }

    impl AgentTurnEnvironment for IncompleteEnvironment {
        type Error = TestError;
        fn provider_id(&self) -> &str {
            "test"
        }
        fn assemble_request(
            &self,
            turn: &AgentTurnRecord,
            context: &AgentContext,
        ) -> Result<ModelRequest, TestError> {
            self.inner.assemble_request(turn, context)
        }
        fn available_mcp_tools(&self) -> &[McpPromptTool] {
            &[]
        }
        fn memory_actions_enabled(&self) -> bool {
            false
        }
        fn issue_actions_enabled(&self) -> bool {
            false
        }
        async fn send_request(&self, request: &ModelRequest) -> Result<ModelResponse, TestError> {
            if self
                .failures
                .contains(&(self.inner.requests.borrow().len() + 1))
            {
                self.inner.requests.borrow_mut().push(request.clone());
                return Err(TestError("authoritative incomplete max_messages".into()));
            }
            self.inner.send_request(request).await
        }
        async fn wait_provider_retry(&self, delay_ms: u64) {
            self.waits.borrow_mut().push(delay_ms);
        }
        fn provider_failure(&self, error: &TestError) -> AgentTurnProviderFailure {
            AgentTurnProviderFailure {
                repairable_malformed_output: false,
                retry_class: ProviderErrorRetryClass::RetryableIncomplete,
                message: error.to_string(),
                raw_text: String::new(),
            }
        }
        fn failed_response_usage(&self, _error: &TestError) -> ModelTokenUsage {
            ModelTokenUsage {
                input_tokens: 17,
                output_tokens: 3,
                ..Default::default()
            }
        }
        fn validate_batch(
            &self,
            turn: &AgentTurnRecord,
            batch: &MaapBatch,
        ) -> Result<(), TestError> {
            self.inner.validate_batch(turn, batch)
        }
        fn plan_action_result(
            &self,
            turn: &AgentTurnRecord,
            action: &AgentAction,
        ) -> Result<ActionResult, TestError> {
            self.inner.plan_action_result(turn, action)
        }
        fn invalid_args(&self, message: String) -> TestError {
            TestError(message)
        }
        fn invalid_state(&self, message: String) -> TestError {
            TestError(message)
        }
        fn error_message<'a>(&self, error: &'a TestError) -> &'a str {
            &error.0
        }
        async fn summarize_provider_failure(
            &self,
            _turn: &AgentTurnRecord,
            _request: &ModelRequest,
            _error: &TestError,
            _usage: ModelTokenUsage,
        ) -> Option<AgentTurnExecution> {
            panic!("incomplete exhaustion must not request a summary")
        }
        async fn summarize_controller_failure(
            &self,
            _turn: &AgentTurnRecord,
            _request: &ModelRequest,
            _response: ModelResponse,
            _error: &TestError,
            _stage: &'static str,
        ) -> Option<AgentTurnExecution> {
            None
        }
    }

    /// A max_messages failure on a later repair or capability continuation
    /// retries byte-identical prepared input, not the initial invocation. Known
    /// expense is conserved while only the final complete batch is planned.
    #[test]
    fn max_messages_retries_exact_repair_and_capability_request() {
        for capability in [false, true] {
            let turn = test_turn();
            let mut first = if capability {
                capability_response(
                    &turn,
                    "request-shell",
                    AgentCapability::Shell,
                    "inspect once",
                )
            } else {
                final_response(&turn)
            };
            if !capability {
                first.action_batch = None;
            }
            let environment = IncompleteEnvironment {
                inner: FakeEnvironment {
                    responses: RefCell::new(VecDeque::from([first, final_response(&turn)])),
                    requests: RefCell::new(Vec::new()),
                },
                failures: [2].into_iter().collect(),
                waits: RefCell::new(Vec::new()),
            };
            let mut ledger = AgentTurnLedger::new(false);
            let execution = run_ready(run_agent_turn_async_with_limits(
                &environment,
                &mut ledger,
                turn,
                &test_context(),
                capability.then(AllowedActionSet::capability_decision),
                capability.then_some(ModelInteractionKind::CapabilityDecision),
                AgentTurnLimits::default(),
            ))
            .unwrap();
            let requests = environment.inner.requests.borrow();
            assert_eq!(requests.len(), 3);
            assert_eq!(requests[1], requests[2]);
            assert_ne!(requests[0], requests[1]);
            assert_eq!(*environment.waits.borrow(), vec![1000]);
            assert_eq!(execution.response.usage.input_tokens, 17);
            assert_eq!(execution.response.usage.output_tokens, 3);
            assert_eq!(execution.action_results.len(), 1);
            let facts = execution.recovery_facts().unwrap();
            assert_eq!(facts.provider_calls_started, 3);
            assert_eq!(facts.incomplete_retries_reserved, 1);
        }
    }

    /// Repeated incompletes stop at the shared finite error count even with
    /// unlimited transport enabled; all replacements also spend the original
    /// provider-call ceiling, which can stop recovery before that error count.
    #[test]
    fn max_messages_repeated_exhaustion_and_original_interaction_bound() {
        for (calls, retries, offset, expected_calls, expected_waits) in [
            (16, 2, 0, 3, 2),
            (16, 2, 1, 2, 1),
            (16, 2, 2, 1, 0),
            (16, 100, 0, 16, 15),
        ] {
            let environment = IncompleteEnvironment {
                inner: FakeEnvironment {
                    responses: RefCell::new(VecDeque::new()),
                    requests: RefCell::new(Vec::new()),
                },
                failures: (1..=32).collect(),
                waits: RefCell::new(Vec::new()),
            };
            let mut ledger = AgentTurnLedger::new(false);
            let mut trace = crate::recovery_attribution::RecoveryTrace::default();
            let result = run_ready(run_agent_turn_inner(
                &environment,
                &mut ledger,
                test_turn(),
                &test_context(),
                None,
                None,
                AgentTurnLimits {
                    max_provider_interactions: calls,
                    provider_retry_attempt_offset: offset,
                    provider_retry_policy: crate::ProviderRetryPolicy {
                        max_attempts: retries,
                        unlimited: true,
                        ..crate::DEFAULT_PROVIDER_RETRY_POLICY
                    },
                    ..Default::default()
                },
                &mut trace,
            ));
            assert!(result.is_err());
            assert_eq!(environment.inner.requests.borrow().len(), expected_calls);
            assert_eq!(environment.waits.borrow().len(), expected_waits);
            let facts = trace.facts.unwrap();
            assert_eq!(facts.provider_calls_started, expected_calls);
            assert!(!facts.batch_planned);
            assert_eq!(
                facts.disposition,
                if expected_calls == calls {
                    crate::recovery_attribution::RecoveryDisposition::InteractionLimit
                } else {
                    crate::recovery_attribution::RecoveryDisposition::BudgetExhausted
                }
            );
        }
    }

    /// First incomplete activation includes provider calls spent by earlier
    /// actor attempts, even if those attempts were ordinary transport outages.
    /// A fresh canonical invocation cannot reopen the original sixteen calls.
    #[test]
    fn max_messages_first_activation_conserves_prior_provider_calls() {
        let environment = IncompleteEnvironment {
            inner: FakeEnvironment {
                responses: RefCell::new(VecDeque::new()),
                requests: RefCell::new(Vec::new()),
            },
            failures: (1..=32).collect(),
            waits: RefCell::new(Vec::new()),
        };
        let mut ledger = AgentTurnLedger::new(false);
        let mut trace = crate::recovery_attribution::RecoveryTrace::default();
        let result = run_ready(run_agent_turn_inner(
            &environment,
            &mut ledger,
            test_turn(),
            &test_context(),
            None,
            None,
            AgentTurnLimits {
                provider_call_offset: 15,
                provider_retry_policy: crate::ProviderRetryPolicy {
                    max_attempts: 100,
                    ..crate::DEFAULT_PROVIDER_RETRY_POLICY
                },
                ..Default::default()
            },
            &mut trace,
        ));
        assert!(result.is_err());
        assert_eq!(environment.inner.requests.borrow().len(), 1);
        assert!(environment.waits.borrow().is_empty());
        assert_eq!(
            trace.facts.unwrap().disposition,
            crate::recovery_attribution::RecoveryDisposition::InteractionLimit
        );
    }

    /// A previously activated incomplete sequence retains its original call
    /// ceiling even when the replacement invocation produces only successful
    /// capability/repair steps. Pure transport-only history remains unchanged.
    #[test]
    fn max_messages_inherited_activation_bounds_successful_negotiation() {
        for active in [false, true] {
            let turn = test_turn();
            let environment = IncompleteEnvironment {
                inner: FakeEnvironment {
                    responses: RefCell::new(VecDeque::from([
                        capability_response(&turn, "shell", AgentCapability::Shell, "inspect once"),
                        final_response(&turn),
                    ])),
                    requests: RefCell::new(Vec::new()),
                },
                failures: Default::default(),
                waits: Default::default(),
            };
            let mut ledger = AgentTurnLedger::new(false);
            let result = run_ready(run_agent_turn_async_with_limits(
                &environment,
                &mut ledger,
                turn,
                &test_context(),
                Some(AllowedActionSet::capability_decision()),
                Some(ModelInteractionKind::CapabilityDecision),
                AgentTurnLimits {
                    provider_call_offset: 15,
                    incomplete_sequence_active: active,
                    ..Default::default()
                },
            ));
            assert_eq!(result.is_err(), active);
            assert_eq!(
                environment.inner.requests.borrow().len(),
                if active { 1 } else { 2 }
            );
        }
    }

    /// A repair followed by a valid capability continuation starts a clean
    /// phase. Earlier rejection stages cannot be relabelled as current-phase
    /// canonical evidence, even though the invocation's repair-call count stays.
    #[test]
    fn repaired_capability_continuation_clears_previous_phase_stage() {
        let turn = test_turn();
        let mut missing = final_response(&turn);
        missing.action_batch = None;
        let environment = FakeEnvironment {
            responses: RefCell::new(VecDeque::from([
                missing,
                capability_response(
                    &turn,
                    "shell-after-repair",
                    AgentCapability::Shell,
                    "inspect once",
                ),
                final_response(&turn),
            ])),
            requests: RefCell::new(Vec::new()),
        };
        let mut ledger = AgentTurnLedger::new(false);
        let execution = run_ready(run_agent_turn_async(
            &environment,
            &mut ledger,
            turn,
            &test_context(),
            Some(AllowedActionSet::capability_decision()),
            Some(ModelInteractionKind::CapabilityDecision),
        ))
        .unwrap();
        let facts = execution.recovery_facts().unwrap();
        assert_eq!(facts.phase, 1);
        assert_eq!(facts.attempts_reserved, 0);
        assert_eq!(facts.repair_calls_started, 1);
        assert_eq!(
            facts.disposition,
            crate::recovery_attribution::RecoveryDisposition::NotRequired
        );
        assert_eq!(facts.stage, None);
    }

    /// Verifies repeated capability requests terminate once their normalized
    /// request and resulting controller surface repeat without progress.
    #[test]
    fn repeated_capability_continuation_terminates_without_progress() {
        let turn = test_turn();
        let environment = FakeEnvironment {
            responses: RefCell::new(VecDeque::from([
                capability_response(
                    &turn,
                    "shell-1",
                    AgentCapability::Shell,
                    "inspect repository state",
                ),
                capability_response(
                    &turn,
                    "shell-2",
                    AgentCapability::Shell,
                    "different prose cannot create progress",
                ),
            ])),
            requests: RefCell::new(Vec::new()),
        };
        let mut ledger = AgentTurnLedger::new(false);

        let execution = run_ready(run_agent_turn_async(
            &environment,
            &mut ledger,
            turn,
            &test_context(),
            Some(AllowedActionSet::capability_decision()),
            Some(ModelInteractionKind::CapabilityDecision),
        ))
        .expect("no-progress continuation should return a failed execution");

        assert_eq!(execution.terminal_state, AgentTurnState::Failed);
        assert!(
            execution
                .response
                .raw_text
                .contains("capability continuation made no progress")
        );
        assert_eq!(environment.requests.borrow().len(), 2);
    }

    /// Verifies a repair round cannot reset continuation progress and permit
    /// the same capability request to repeat after the action surface stopped
    /// changing.
    #[test]
    fn alternating_repair_and_capability_rounds_terminate_without_progress() {
        let turn = test_turn();
        let missing_batch = ModelResponse {
            provider: "test".to_string(),
            model: "test-model".to_string(),
            raw_text: "missing action batch".to_string(),
            usage: ModelTokenUsage::default(),
            latest_request_usage: None,
            quota_usage: Vec::new(),
            action_batch: None,
            provider_transcript_events: Vec::new(),
        };
        let environment = FakeEnvironment {
            responses: RefCell::new(VecDeque::from([
                capability_response(
                    &turn,
                    "shell-1",
                    AgentCapability::Shell,
                    "inspect repository state",
                ),
                missing_batch,
                capability_response(
                    &turn,
                    "shell-2",
                    AgentCapability::Shell,
                    "retry the same capability after repair",
                ),
            ])),
            requests: RefCell::new(Vec::new()),
        };
        let mut ledger = AgentTurnLedger::new(false);

        let execution = run_ready(run_agent_turn_async(
            &environment,
            &mut ledger,
            turn,
            &test_context(),
            Some(AllowedActionSet::capability_decision()),
            Some(ModelInteractionKind::CapabilityDecision),
        ))
        .expect("alternating no-progress rounds should return a failed execution");

        assert_eq!(execution.terminal_state, AgentTurnState::Failed);
        assert!(
            execution
                .response
                .raw_text
                .contains("capability continuation made no progress")
        );
        assert_eq!(environment.requests.borrow().len(), 3);
    }

    /// Corrective preparation rejects before the provider-send boundary. The
    /// canonical trace retains the original issued identity, one reservation,
    /// zero corrective calls and RepairUnavailable, never budget exhaustion or
    /// claimed execution. No best-effort summary or second scheduler is entered.
    #[test]
    fn corrective_preparation_failure_reports_unsent_reserved_repair() {
        INJECTED_REPAIR_PREPARATION_FAILURE.with(|slot| *slot.borrow_mut() = true);
        let _guard = InjectedRepairPreparationFailure;
        let mut missing = final_response(&test_turn());
        missing.action_batch = None;
        let environment = FakeEnvironment {
            responses: RefCell::new(VecDeque::from([missing])),
            requests: RefCell::new(Vec::new()),
        };
        let mut ledger = AgentTurnLedger::new(false);
        let mut trace = crate::recovery_attribution::RecoveryTrace::default();
        let error = run_ready(run_agent_turn_inner(
            &environment,
            &mut ledger,
            test_turn(),
            &test_context(),
            None,
            Some(ModelInteractionKind::ActionExecution),
            AgentTurnLimits::default(),
            &mut trace,
        ))
        .unwrap_err();
        assert_eq!(error.to_string(), "corrective request preparation failed");
        assert_eq!(environment.requests.borrow().len(), 1);
        let facts = trace.facts.unwrap();
        assert_eq!(facts.attempts_reserved, 1);
        assert_eq!(facts.provider_calls_started, 1);
        assert_eq!(facts.repair_calls_started, 0);
        assert_eq!(
            facts.disposition,
            crate::recovery_attribution::RecoveryDisposition::RepairUnavailable
        );
        assert_eq!(
            facts.stage,
            Some(crate::recovery_attribution::RecoveryStage::ControllerInvariant)
        );
        assert!(!facts.batch_planned);
    }

    /// A missing batch reserves one correction but the global bound prevents
    /// sending it. Counts must distinguish a reservation from an actual repair
    /// call and must not report phase-budget exhaustion or executed actions.
    #[test]
    fn interaction_limit_reports_reserved_but_unsent_correction() {
        let environment = FakeEnvironment {
            responses: RefCell::new(VecDeque::from([ModelResponse {
                provider: "test".into(),
                model: "test-model".into(),
                raw_text: "missing batch".into(),
                usage: Default::default(),
                latest_request_usage: None,
                quota_usage: Vec::new(),
                action_batch: None,
                provider_transcript_events: Vec::new(),
            }])),
            requests: RefCell::new(Vec::new()),
        };
        let mut ledger = AgentTurnLedger::new(false);
        let mut trace = crate::recovery_attribution::RecoveryTrace::default();
        let error = run_ready(run_agent_turn_inner(
            &environment,
            &mut ledger,
            test_turn(),
            &test_context(),
            None,
            Some(ModelInteractionKind::ActionExecution),
            AgentTurnLimits {
                max_provider_interactions: 1,
                timeout_ms: 1000,
                ..AgentTurnLimits::default()
            },
            &mut trace,
        ))
        .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("provider interaction limit of 1")
        );
        assert_eq!(environment.requests.borrow().len(), 1);
        assert_eq!(ledger.turns()[0].state, AgentTurnState::Failed);
        let facts = trace.facts.unwrap();
        assert_eq!(
            facts.disposition,
            crate::recovery_attribution::RecoveryDisposition::InteractionLimit
        );
        assert_eq!(facts.attempts_reserved, 1);
        assert_eq!(facts.repair_calls_started, 0);
        assert_eq!(facts.provider_calls_started, 1);
        assert!(!facts.batch_planned);
    }

    /// Verifies the turn-wide interaction budget terminates alternating valid
    /// continuations independently of phase-local MAAP repair resets.
    #[test]
    fn turn_wide_interaction_limit_bounds_distinct_continuations() {
        let turn = test_turn();
        let environment = FakeEnvironment {
            responses: RefCell::new(VecDeque::from([
                capability_response(
                    &turn,
                    "shell",
                    AgentCapability::Shell,
                    "inspect repository state",
                ),
                capability_response(
                    &turn,
                    "network",
                    AgentCapability::NetworkSearch,
                    "check current documentation",
                ),
            ])),
            requests: RefCell::new(Vec::new()),
        };
        let mut ledger = AgentTurnLedger::new(false);

        let execution = run_ready(run_agent_turn_async_with_limits(
            &environment,
            &mut ledger,
            turn,
            &test_context(),
            Some(AllowedActionSet::capability_decision()),
            Some(ModelInteractionKind::CapabilityDecision),
            AgentTurnLimits {
                max_provider_interactions: 2,
                timeout_ms: 1_000,
                ..AgentTurnLimits::default()
            },
        ))
        .expect("interaction exhaustion should return a failed execution");

        assert_eq!(execution.terminal_state, AgentTurnState::Failed);
        let facts = execution.recovery_facts().unwrap();
        assert_eq!(
            facts.disposition,
            crate::recovery_attribution::RecoveryDisposition::InteractionLimit
        );
        assert_eq!(facts.provider_calls_started, 2);
        assert_eq!(facts.repair_calls_started, 0);
        assert_eq!(facts.attempts_reserved, 0);
        assert!(!facts.batch_planned);
        assert!(
            execution
                .response
                .raw_text
                .contains("agent turn exceeded provider interaction limit of 2")
        );
        assert_eq!(environment.requests.borrow().len(), 2);
    }

    /// Verifies distinct capability decisions retain the initial request
    /// catalog while controller chronology records each decision.
    #[test]
    fn distinct_capability_continuations_make_progress_and_complete() {
        let turn = test_turn();
        let environment = FakeEnvironment {
            responses: RefCell::new(VecDeque::from([
                capability_response(
                    &turn,
                    "shell",
                    AgentCapability::Shell,
                    "inspect repository state",
                ),
                capability_response(
                    &turn,
                    "network",
                    AgentCapability::NetworkSearch,
                    "check current documentation",
                ),
                final_response(&turn),
            ])),
            requests: RefCell::new(Vec::new()),
        };
        let mut ledger = AgentTurnLedger::new(false);

        let execution = run_ready(run_agent_turn_async(
            &environment,
            &mut ledger,
            turn,
            &test_context(),
            Some(AllowedActionSet::capability_decision()),
            Some(ModelInteractionKind::CapabilityDecision),
        ))
        .expect("distinct capability progression should complete");

        assert_eq!(execution.terminal_state, AgentTurnState::Completed);
        let requests = environment.requests.borrow();
        assert_eq!(requests.len(), 3);
        assert_eq!(requests[1].allowed_actions, requests[0].allowed_actions);
        assert_eq!(requests[2].allowed_actions, requests[0].allowed_actions);
    }

    /// Verifies fake provider and product ports execute the same canonical
    /// async state machine invoked by the production root adapter.
    #[test]
    fn fake_provider_and_ports_complete_one_agent_turn() {
        let turn = AgentTurnRecord {
            turn_id: "turn-1".to_string(),
            conversation_id: "conversation-1".to_string(),
            agent_id: "agent-1".to_string(),
            pane_id: "pane-1".to_string(),
            trigger: AgentTurnTrigger::UserPrompt,
            started_at_unix_seconds: 1,
            deadline_at_unix_millis: 0,
            policy_profile: "default".to_string(),
            model_profile: "default".to_string(),
            parent_turn_id: None,
            state: AgentTurnState::Queued,
            cooperation_mode: None,
            initial_capability: None,
        };
        let action = AgentAction {
            id: "say-1".to_string(),

            payload: AgentActionPayload::Say {
                status: SayStatus::Final,
                text: "Done.".to_string(),
                content_type: "text/plain".to_string(),
            },
        };
        let environment = FakeEnvironment {
            responses: RefCell::new(VecDeque::from([ModelResponse {
                provider: "test".to_string(),
                model: "test-model".to_string(),
                raw_text: "done".to_string(),
                usage: ModelTokenUsage::default(),
                latest_request_usage: None,
                quota_usage: Vec::new(),
                action_batch: Some(MaapBatch {
                    rationale: "finish the task".to_string(),

                    actions: vec![action],
                }),
                provider_transcript_events: Vec::new(),
            }])),
            requests: RefCell::new(Vec::new()),
        };
        let context = AgentContext::new(vec![ContextBlock {
            source: ContextSourceKind::UserInstruction,
            placement: crate::ContextPlacement::ConversationAppend,
            label: "request".to_string(),
            content: "finish the task".to_string(),
        }])
        .expect("test context should be valid");
        let mut ledger = AgentTurnLedger::new(false);

        let execution = run_ready(run_agent_turn_async(
            &environment,
            &mut ledger,
            turn,
            &context,
            None,
            None,
        ))
        .expect("canonical turn should complete");

        assert_eq!(execution.terminal_state, AgentTurnState::Completed);
        assert_eq!(execution.action_results[0].action_id, "say-1");
        assert_eq!(environment.requests.borrow().len(), 1);
    }

    /// Verifies a routed handoff accepts provider-native structured JSON without
    /// requiring a second MAAP envelope whose text would need another JSON parse.
    #[test]
    fn routed_handoff_completes_from_structured_json_without_a_maap_batch() {
        let turn = AgentTurnRecord {
            turn_id: "turn-1".to_string(),
            conversation_id: "conversation-1".to_string(),
            agent_id: "agent-1".to_string(),
            pane_id: "pane-1".to_string(),
            trigger: AgentTurnTrigger::UserPrompt,
            started_at_unix_seconds: 1,
            deadline_at_unix_millis: 0,
            policy_profile: "default".to_string(),
            model_profile: "default".to_string(),
            parent_turn_id: None,
            state: AgentTurnState::Queued,
            cooperation_mode: None,
            initial_capability: None,
        };
        let handoff = r#"{"version":1,"result_summary":"done","decisions":[],"evidence":[],"changes":[],"validation":[],"assumptions":[],"unresolved_risks":[],"follow_up_context":[]}"#;
        let environment = FakeEnvironment {
            responses: RefCell::new(VecDeque::from([ModelResponse {
                provider: "test".to_string(),
                model: "test-model".to_string(),
                raw_text: handoff.to_string(),
                usage: ModelTokenUsage::default(),
                latest_request_usage: None,
                quota_usage: Vec::new(),
                action_batch: None,
                provider_transcript_events: Vec::new(),
            }])),
            requests: RefCell::new(Vec::new()),
        };
        let context = AgentContext::new(vec![ContextBlock {
            source: ContextSourceKind::UserInstruction,
            placement: crate::ContextPlacement::ConversationAppend,
            label: "request".to_string(),
            content: "summarize the result".to_string(),
        }])
        .expect("test context should be valid");
        let mut ledger = AgentTurnLedger::new(false);

        let execution = run_ready(run_agent_turn_async(
            &environment,
            &mut ledger,
            turn,
            &context,
            Some(AllowedActionSet::say_only()),
            Some(ModelInteractionKind::RoutedHandoff),
        ))
        .expect("structured routed handoff should complete");

        assert_eq!(execution.terminal_state, AgentTurnState::Completed);
        assert!(execution.response.action_batch.is_none());
        assert_eq!(execution.response.raw_text, handoff);
        assert_eq!(environment.requests.borrow().len(), 1);
    }

    /// Verifies a repairable planning failure spends one bounded repair round.
    ///
    /// Planning runs before any action executes, so a failure the model can
    /// correct by re-emitting the batch must produce a second provider request
    /// carrying the repair evidence instead of ending the turn with a terminal
    /// error, and the repaired turn must then be able to complete.
    #[test]
    fn repairable_planning_failure_repairs_before_execution() {
        let turn = test_turn();
        let environment = FakeEnvironment {
            responses: RefCell::new(VecDeque::from([
                final_response(&turn),
                final_response(&turn),
            ])),
            requests: RefCell::new(Vec::new()),
        };
        let _injection = InjectedPlanningFailure::inject("the batch cannot be planned yet", true);
        let mut ledger = AgentTurnLedger::new(false);

        let execution = run_ready(run_agent_turn_async(
            &environment,
            &mut ledger,
            turn,
            &test_context(),
            None,
            None,
        ));
        let execution = execution.expect("a repaired planning failure should complete the turn");

        assert_eq!(execution.terminal_state, AgentTurnState::Completed);
        let requests = environment.requests.borrow();
        assert_eq!(
            requests.len(),
            2,
            "the repairable planning failure re-asks the provider once"
        );
        assert!(
            requests[1]
                .messages
                .iter()
                .any(|message| message.content.contains("MAAP repair evidence")),
            "the repaired request carries the planning diagnostic"
        );
    }

    /// Verifies a controller-invariant planning failure stays terminal.
    ///
    /// Only failures the model can fix by re-emitting the batch may spend a
    /// repair round; a failure the environment does not classify as repairable
    /// must end the turn with its own diagnostic and no second request.
    #[test]
    fn non_repairable_planning_failure_terminates_without_repair() {
        let turn = test_turn();
        let environment = FakeEnvironment {
            responses: RefCell::new(VecDeque::from([final_response(&turn)])),
            requests: RefCell::new(Vec::new()),
        };
        let _injection = InjectedPlanningFailure::inject("planning inputs are missing", false);
        let mut ledger = AgentTurnLedger::new(false);

        let error = run_ready(run_agent_turn_async(
            &environment,
            &mut ledger,
            turn,
            &test_context(),
            None,
            None,
        ))
        .expect_err("a terminal planning failure returns the product error unchanged");

        assert_eq!(error.0, "planning inputs are missing");
        assert_eq!(environment.requests.borrow().len(), 1);
    }
}
