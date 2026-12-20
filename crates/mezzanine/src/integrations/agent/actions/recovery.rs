//! Provider and controller recovery adapters for agent actions.
//!
//! This module owns product recovery paths around the main turn runner:
//! provider failure classification, provider retries, product error projection,
//! and final failure-summary execution shaping.

use super::super::{
    AgentTurnRecord, AgentTurnState, AsyncModelProvider, ContextSourceKind, McpPromptTool,
    MezError, ModelInteractionKind, ModelMessage, ModelMessageRole, ModelRequest, ModelResponse,
    provider_error_retry_class,
};
use super::FAILURE_SUMMARY_RAW_TEXT_LIMIT_BYTES;
#[cfg(test)]
use crate::integrations::agent::provider::ModelProvider;
use mez_agent::{
    AgentFailureSummaryNegotiation, AgentFailureSummaryProviderDecision,
    AgentFailureSummaryResponseDecision, AgentTurnExecution, maap_repair_request,
    select_model_interaction_kind,
};

/// Reports whether a provider error came from malformed model MAAP output that
/// can be repaired by asking the same model to re-emit the action batch.
///
/// Both accepted forms are crate-owned diagnostics the provider boundary writes
/// when the model's output could not be parsed, so repair does not depend on an
/// attached raw excerpt: the excerpt only enriches the repair evidence, and
/// requiring it classified an identical malformed output as terminal whenever the
/// boundary withheld the text.
pub(crate) fn maap_provider_error_is_repairable(error: &MezError) -> bool {
    if error.kind() == crate::error::MezErrorKind::BudgetSuspended
        || safety_stop(error).is_some()
        || untyped_safety_warning(error)
    {
        return false;
    }
    mez_agent::provider_error_is_malformed_maap_output(error.message())
        || error.message().contains(
            "assistant message with 'tool_calls' must be followed by tool messages responding to each 'tool_call_id'",
        )
}

/// Builds the terminal failed execution for a provider error when a final model
/// summary could not be obtained.
fn failed_provider_error_execution(
    request: ModelRequest,
    provider_id: &str,
    model: &str,
    error: &MezError,
    latest_response_usage: mez_agent::ModelTokenUsage,
) -> AgentTurnExecution {
    AgentTurnExecution {
        request,
        response: ModelResponse {
            provider: provider_id.to_string(),
            model: model.to_string(),
            raw_text: provider_error_raw_text(error),
            usage: error.provider_incurred_usage(),
            latest_request_usage: (latest_response_usage.input_tokens > 0)
                .then_some(latest_response_usage),
            quota_usage: Default::default(),
            action_batch: None,
            provider_transcript_events: Vec::new(),
        },
        latest_response_usage,
        routing_token_usage_by_model: std::collections::BTreeMap::new(),
        action_results: Vec::new(),
        final_turn: true,
        terminal_state: AgentTurnState::Failed,
    }
}

/// Formats provider error detail for durable failed-turn output.
fn provider_error_raw_text(error: &MezError) -> String {
    match error.provider_raw_text() {
        Some(raw_text) => format!("{raw_text}\nprovider_error: {error}"),
        None => format!("provider_error: {error}"),
    }
}

use mez_agent::provider_error::ProviderSafetyStop;

fn safety_stop(error: &MezError) -> Option<ProviderSafetyStop> {
    ProviderSafetyStop::from_failure_json(error.provider_failure_json())
}

// The legacy provider diagnostic is enough to withhold a history-bearing
// summary, but never enough to authorize a checkpoint inference.
fn untyped_safety_warning(error: &MezError) -> bool {
    mez_agent::provider_error::provider_error_has_legacy_safety_warning(error.message())
}

fn safety_checkpoint_request(original: &ModelRequest, stop: ProviderSafetyStop) -> ModelRequest {
    let mut request = original.clone();
    request.interaction_kind = ModelInteractionKind::SafetyCheckpoint;
    request.allowed_actions = mez_agent::AllowedActionSet::from_actions([]);
    request.available_mcp_tools.clear();
    request.memory_actions_enabled = false;
    request.issue_actions_enabled = false;
    request.prompt_cache_session_id = None;
    request.prompt_cache_lineage_id = None;
    request.prompt_cache_retention = None;
    request.stop = None;
    // No original messages, native continuity, or contents of prior actions.
    request.messages = vec![ModelMessage {
        role: ModelMessageRole::User,
        source: ContextSourceKind::RuntimeHint,
        placement: mez_agent::ContextPlacement::ConversationAppend,
        content: format!(
            "A provider safety stop ({}) ended the last request. Earlier recorded work is not undone. No details about the declined work are supplied. Choose one response: REVIEW_CHECKPOINT to suggest inspecting prior recorded results without rerunning work, or ASK_USER to request a separate safe task. Return only the chosen label. Do not reconstruct or retry the declined request.",
            stop.as_str()
        ),
    }].into();
    request
}

// The model may select a presentation, never author executable instructions
// or determine which work is settled. The original cause remains terminal.
fn safety_checkpoint_execution(
    turn: &AgentTurnRecord,
    original: &ModelRequest,
    provider_id: &str,
    input: &FailureSummaryInput<'_>,
    stop: Option<ProviderSafetyStop>,
    response: Option<crate::Result<ModelResponse>>,
) -> AgentTurnExecution {
    let mut progress = mez_agent::ProviderResponseProgress::default();
    progress.observe(
        input.failed_response.usage,
        input.failed_response.latest_request_usage,
        &[],
    );
    let review = match response {
        Some(Ok(response)) => {
            progress.observe(response.usage, response.latest_request_usage, &[]);
            response.provider == provider_id
                && response.action_batch.is_none()
                && response.raw_text.trim() == "REVIEW_CHECKPOINT"
        }
        Some(Err(error)) => {
            progress.observe(error.provider_incurred_usage(), None, &[]);
            false
        }
        None => false,
    };
    let mut request = original.clone();
    request.messages.inhibit_new_work_after_provider_failure();
    if let Some(stop) = stop {
        request.messages.set_provider_safety_stop(stop);
    }
    let text = if review {
        "The provider stopped the request for safety. Review the recorded results before deciding on a separate next step. No work was replayed."
    } else {
        "The provider stopped the request for safety. Earlier recorded results remain available. Specify a separate safe task to continue."
    };
    let action = mez_agent::AgentAction {
        id: format!("{}:provider-safety-checkpoint", turn.turn_id),
        payload: mez_agent::AgentActionPayload::Say {
            status: mez_agent::SayStatus::Final,
            content_type: mez_agent::AGENT_OUTPUT_TEXT_PLAIN_CONTENT_TYPE.into(),
            text: text.into(),
        },
    };
    let result = mez_agent::ActionResult::succeeded(turn, &action, vec![text.into()], None);
    AgentTurnExecution {
        request,
        response: ModelResponse {
            provider: provider_id.into(),
            model: original.model.clone(),
            raw_text: format!(
                "provider_error: Provider stopped the request for safety.\ncontroller_failure_summary:\n{text}"
            ),
            usage: progress.cumulative_usage(),
            latest_request_usage: None,
            quota_usage: Default::default(),
            action_batch: Some(mez_agent::MaapBatch {
                rationale: "Present the terminal provider safety checkpoint".into(),
                actions: vec![action],
            }),
            provider_transcript_events: Vec::new(),
        },
        latest_response_usage: progress.latest_response_usage(),
        routing_token_usage_by_model: Default::default(),
        action_results: vec![result],
        final_turn: true,
        terminal_state: AgentTurnState::Failed,
    }
}

/// Maximum number of retryable provider transport retries for one
/// failure-summary request.
const FAILURE_SUMMARY_PROVIDER_RETRY_LIMIT: usize = 1;

/// Maximum number of MAAP repair retries for one malformed failure-summary
/// response.
const FAILURE_SUMMARY_MAAP_REPAIR_LIMIT: usize = 1;
/// Prefix for bounded failure-summary facts retained in durable chronology.
const FAILURE_SUMMARY_EVIDENCE_PREFIX: &str = "[failure summary evidence]\n";

/// Builds a response-only model request for final failure characterization.
fn failure_summary_request(
    previous_request: &ModelRequest,
    stage: &str,
    error: &MezError,
    failed_response_raw_text: &str,
) -> ModelRequest {
    let mut request = previous_request.clone();
    select_model_interaction_kind(&mut request, ModelInteractionKind::FailureSummary);
    append_failure_summary_evidence(&mut request, stage, error);
    request.messages.push(ModelMessage {
        role: ModelMessageRole::Context,
        source: ContextSourceKind::RuntimeHint,
        placement: mez_agent::ContextPlacement::ConversationAppend,
        content: format!(
            "[failure summary state]\n\
             stage={stage}\nerror_kind={:?}\nerror_message={}\n\
             failed_response_excerpt:\n{}",
            error.kind(),
            failure_summary_raw_text_excerpt(error.message()),
            failure_summary_raw_text_excerpt(failed_response_raw_text)
        ),
    });
    request
}

/// Appends one bounded failure-summary fact without retaining raw diagnostics.
fn append_failure_summary_evidence(request: &mut ModelRequest, stage: &str, error: &MezError) {
    let content = format!(
        "{FAILURE_SUMMARY_EVIDENCE_PREFIX}stage={stage}\nerror_kind={:?}",
        error.kind()
    );
    if request.messages.iter().any(|message| {
        message.source == ContextSourceKind::RuntimeHint
            && message.placement == mez_agent::ContextPlacement::ConversationAppend
            && message.content == content
    }) {
        return;
    }
    request.messages.push(ModelMessage {
        role: ModelMessageRole::Context,
        source: ContextSourceKind::RuntimeHint,
        placement: mez_agent::ContextPlacement::ConversationAppend,
        content,
    });
}

/// Returns a bounded UTF-8-safe excerpt for terminal failure summary prompts.
fn failure_summary_raw_text_excerpt(raw_text: &str) -> String {
    if raw_text.len() <= FAILURE_SUMMARY_RAW_TEXT_LIMIT_BYTES {
        return raw_text.to_string();
    }
    let mut end = FAILURE_SUMMARY_RAW_TEXT_LIMIT_BYTES;
    while !raw_text.is_char_boundary(end) {
        end = end.saturating_sub(1);
    }
    format!(
        "{}\n[truncated: original_bytes={}]",
        &raw_text[..end],
        raw_text.len()
    )
}

/// Validation surface needed to accept a final failure-summary response.
#[derive(Clone, Copy)]
pub(super) struct FailureSummaryScope<'a> {
    /// Failure stage reported to the model.
    pub(super) stage: &'a str,
    /// MCP servers available to the failed interaction.
    pub(super) available_mcp_servers: &'a [String],
    /// MCP tools available to the failed interaction.
    pub(super) available_mcp_tools: &'a [McpPromptTool],
}

/// Data needed to ask the model for a final failure summary.
pub(super) struct FailureSummaryInput<'a> {
    /// Failed response being characterized.
    pub(super) failed_response: ModelResponse,
    /// Controller/provider error being characterized.
    pub(super) error: &'a MezError,
    /// Summary validation and stage context.
    pub(super) scope: FailureSummaryScope<'a>,
    /// Invocation-local observation, independent of whether a summary is adopted.
    pub(super) stopped: &'a std::sync::atomic::AtomicBool,
}

impl FailureSummaryInput<'_> {
    /// A response-only summary or its usage-bearing fallback cannot authorize
    /// new work that the original provider failure stopped.
    fn retain_admission_stop(
        &self,
        mut execution: Option<AgentTurnExecution>,
    ) -> Option<AgentTurnExecution> {
        if let Some(execution) = &mut execution
            && crate::integrations::agent::provider::provider_failure_inhibits_new_work(self.error)
        {
            execution
                .request
                .messages
                .inhibit_new_work_after_provider_failure();
        }
        execution
    }
}

/// Advances a failed summary provider call and installs a repair request when needed.
fn advance_failure_summary_provider_failure(
    negotiation: &mut AgentFailureSummaryNegotiation<ModelRequest>,
    error: &MezError,
) -> bool {
    match negotiation.advance_provider_failure(
        provider_error_retry_class(error),
        maap_provider_error_is_repairable(error),
    ) {
        AgentFailureSummaryProviderDecision::RetryProvider { .. } => true,
        AgentFailureSummaryProviderDecision::RecoverMalformedOutput { attempt } => {
            let request = maap_repair_request(
                negotiation.request(),
                error.message(),
                error.provider_raw_text().unwrap_or(""),
                attempt,
            );
            negotiation.replace_request(request);
            true
        }
        AgentFailureSummaryProviderDecision::Reject => false,
    }
}

/// Retains the original failure when a best-effort summary spent observed usage
/// but could not be adopted. No summary success or action effects are invented;
/// absent new observations preserve the caller's existing fallback behavior.
fn failed_summary_with_observed_usage(
    request: &ModelRequest,
    response: &ModelResponse,
    progress: &mez_agent::ProviderResponseProgress,
) -> Option<AgentTurnExecution> {
    if progress.cumulative_usage() == response.usage {
        return None;
    }
    let mut response = response.clone();
    response.usage = progress.cumulative_usage();
    Some(AgentTurnExecution {
        request: request.clone(),
        latest_response_usage: progress.latest_response_usage(),
        response,
        routing_token_usage_by_model: Default::default(),
        action_results: Vec::new(),
        final_turn: true,
        terminal_state: AgentTurnState::Failed,
    })
}

/// Product-side outcome after lower-crate summary response progression.
enum FailureSummaryResponsePlan {
    /// Return a valid terminal summary execution.
    Finish(Box<AgentTurnExecution>),
    /// Send the repair request installed in the negotiation state.
    Continue,
    /// Stop best-effort summary negotiation.
    Reject,
}

/// Validates one summary response and advances canonical response progression.
#[allow(
    clippy::too_many_arguments,
    reason = "summary negotiation, source ownership and accumulated expense are independent inputs"
)]
fn advance_failure_summary_response(
    negotiation: &mut AgentFailureSummaryNegotiation<ModelRequest>,
    expected_provider: &str,
    turn: &AgentTurnRecord,
    failed_response_raw_text: &str,
    response: ModelResponse,
    scope: FailureSummaryScope<'_>,
    progress: &mut mez_agent::ProviderResponseProgress,
) -> FailureSummaryResponsePlan {
    progress.observe(
        response.usage,
        response.latest_request_usage,
        &response.quota_usage,
    );
    let actual_provider = response.provider.clone();
    let response_raw_text = response.raw_text.clone();
    let execution = mez_agent::failure_summary_execution_from_response(
        turn,
        negotiation.request().clone(),
        failed_response_raw_text,
        response,
        scope.available_mcp_servers,
        scope.available_mcp_tools,
    );
    let decision = negotiation.advance_provider_response(
        expected_provider,
        &actual_provider,
        execution.is_ok(),
    );
    match (decision, execution) {
        (AgentFailureSummaryResponseDecision::Accept, Ok(mut execution)) => {
            execution.response.usage = progress.cumulative_usage();
            execution.latest_response_usage = progress.latest_response_usage();
            FailureSummaryResponsePlan::Finish(Box::new(execution))
        }
        (AgentFailureSummaryResponseDecision::RecoverMalformedResponse { attempt }, Err(error)) => {
            let request = maap_repair_request(
                negotiation.request(),
                error.message(),
                &response_raw_text,
                attempt,
            );
            negotiation.replace_request(request);
            FailureSummaryResponsePlan::Continue
        }
        (
            AgentFailureSummaryResponseDecision::RejectProviderIdentity
            | AgentFailureSummaryResponseDecision::RejectMalformedResponse,
            _,
        ) => FailureSummaryResponsePlan::Reject,
        _ => FailureSummaryResponsePlan::Reject,
    }
}

/// Attempts one response-only provider call to summarize a provider failure.
#[cfg(test)]
pub(super) fn summarize_provider_failure_execution<P: ModelProvider>(
    provider: &P,
    turn: &AgentTurnRecord,
    previous_request: &ModelRequest,
    error: &MezError,
    latest_response_usage: mez_agent::ModelTokenUsage,
    stopped: &std::sync::atomic::AtomicBool,
) -> Option<AgentTurnExecution> {
    let failed = failed_provider_error_execution(
        previous_request.clone(),
        provider.provider_id(),
        &previous_request.model,
        error,
        latest_response_usage,
    );
    summarize_controller_failure_execution(
        provider,
        turn,
        previous_request,
        FailureSummaryInput {
            failed_response: failed.response.clone(),
            error,
            stopped,
            scope: FailureSummaryScope {
                stage: "provider_error",
                available_mcp_servers: &[],
                available_mcp_tools: &[],
            },
        },
    )
}

/// Attempts one response-only provider call to summarize a controller failure.
#[cfg(test)]
pub(super) fn summarize_controller_failure_execution<P: ModelProvider>(
    provider: &P,
    turn: &AgentTurnRecord,
    previous_request: &ModelRequest,
    input: FailureSummaryInput<'_>,
) -> Option<AgentTurnExecution> {
    if input.error.kind() == crate::error::MezErrorKind::BudgetSuspended {
        return None;
    }
    let stop = safety_stop(input.error);
    if stop.is_some() || untyped_safety_warning(input.error) {
        let response = stop
            .map(|stop| provider.send_request(&safety_checkpoint_request(previous_request, stop)));
        return Some(safety_checkpoint_execution(
            turn,
            previous_request,
            provider.provider_id(),
            &input,
            stop,
            response,
        ));
    }
    let mut negotiation = AgentFailureSummaryNegotiation::new(
        failure_summary_request(
            previous_request,
            input.scope.stage,
            input.error,
            &input.failed_response.raw_text,
        ),
        FAILURE_SUMMARY_PROVIDER_RETRY_LIMIT,
        FAILURE_SUMMARY_MAAP_REPAIR_LIMIT,
    );
    let mut progress = mez_agent::ProviderResponseProgress::default();
    progress.observe(
        input.failed_response.usage,
        input.failed_response.latest_request_usage,
        &[],
    );
    let execution = loop {
        let response = match provider.send_request(negotiation.request()) {
            Ok(response) => response,
            Err(error) => {
                progress.observe(error.provider_incurred_usage(), None, &[]);
                if crate::integrations::agent::provider::provider_failure_inhibits_new_work(&error)
                {
                    input
                        .stopped
                        .store(true, std::sync::atomic::Ordering::Relaxed);
                } else if advance_failure_summary_provider_failure(&mut negotiation, &error) {
                    continue;
                }
                break failed_summary_with_observed_usage(
                    previous_request,
                    &input.failed_response,
                    &progress,
                );
            }
        };
        match advance_failure_summary_response(
            &mut negotiation,
            provider.provider_id(),
            turn,
            &input.failed_response.raw_text,
            response,
            input.scope,
            &mut progress,
        ) {
            FailureSummaryResponsePlan::Finish(execution) => break Some(*execution),
            FailureSummaryResponsePlan::Continue => {}
            FailureSummaryResponsePlan::Reject => {
                break failed_summary_with_observed_usage(
                    previous_request,
                    &input.failed_response,
                    &progress,
                );
            }
        }
    };
    input.retain_admission_stop(execution)
}

/// Attempts one response-only provider call to summarize a provider failure.
pub(super) async fn summarize_provider_failure_execution_async<P: AsyncModelProvider>(
    provider: &P,
    turn: &AgentTurnRecord,
    previous_request: &ModelRequest,
    error: &MezError,
    latest_response_usage: mez_agent::ModelTokenUsage,
    stopped: &std::sync::atomic::AtomicBool,
) -> Option<AgentTurnExecution> {
    let failed = failed_provider_error_execution(
        previous_request.clone(),
        provider.provider_id(),
        &previous_request.model,
        error,
        latest_response_usage,
    );
    summarize_controller_failure_execution_async(
        provider,
        turn,
        previous_request,
        FailureSummaryInput {
            failed_response: failed.response.clone(),
            error,
            stopped,
            scope: FailureSummaryScope {
                stage: "provider_error",
                available_mcp_servers: &[],
                available_mcp_tools: &[],
            },
        },
    )
    .await
}

/// Attempts one response-only provider call to summarize a controller failure.
pub(super) async fn summarize_controller_failure_execution_async<P: AsyncModelProvider>(
    provider: &P,
    turn: &AgentTurnRecord,
    previous_request: &ModelRequest,
    input: FailureSummaryInput<'_>,
) -> Option<AgentTurnExecution> {
    if input.error.kind() == crate::error::MezErrorKind::BudgetSuspended {
        return None;
    }
    let stop = safety_stop(input.error);
    if stop.is_some() || untyped_safety_warning(input.error) {
        let response = if let Some(stop) = stop {
            let request = safety_checkpoint_request(previous_request, stop);
            Some(provider.send_request_async_for_purpose(&request,
                crate::integrations::agent::provider::ProviderRequestPurpose::FailureSummary).await)
        } else {
            None
        };
        return Some(safety_checkpoint_execution(
            turn,
            previous_request,
            provider.provider_id(),
            &input,
            stop,
            response,
        ));
    }
    let mut negotiation = AgentFailureSummaryNegotiation::new(
        failure_summary_request(
            previous_request,
            input.scope.stage,
            input.error,
            &input.failed_response.raw_text,
        ),
        FAILURE_SUMMARY_PROVIDER_RETRY_LIMIT,
        FAILURE_SUMMARY_MAAP_REPAIR_LIMIT,
    );
    let mut progress = mez_agent::ProviderResponseProgress::default();
    progress.observe(
        input.failed_response.usage,
        input.failed_response.latest_request_usage,
        &[],
    );
    let execution = loop {
        let response = match provider
            .send_request_async_for_purpose(
                negotiation.request(),
                crate::integrations::agent::provider::ProviderRequestPurpose::FailureSummary,
            )
            .await
        {
            Ok(response) => response,
            Err(error) => {
                progress.observe(error.provider_incurred_usage(), None, &[]);
                if crate::integrations::agent::provider::provider_failure_inhibits_new_work(&error)
                {
                    input
                        .stopped
                        .store(true, std::sync::atomic::Ordering::Relaxed);
                } else if advance_failure_summary_provider_failure(&mut negotiation, &error) {
                    continue;
                }
                break failed_summary_with_observed_usage(
                    previous_request,
                    &input.failed_response,
                    &progress,
                );
            }
        };
        match advance_failure_summary_response(
            &mut negotiation,
            provider.provider_id(),
            turn,
            &input.failed_response.raw_text,
            response,
            input.scope,
            &mut progress,
        ) {
            FailureSummaryResponsePlan::Finish(execution) => break Some(*execution),
            FailureSummaryResponsePlan::Continue => {}
            FailureSummaryResponsePlan::Reject => {
                break failed_summary_with_observed_usage(
                    previous_request,
                    &input.failed_response,
                    &progress,
                );
            }
        }
    };
    input.retain_admission_stop(execution)
}

#[cfg(test)]
mod tests {
    use super::*;
    use mez_agent::AllowedActionSet;

    struct NoSummary;

    impl ModelProvider for NoSummary {
        fn provider_id(&self) -> &str {
            "fixture"
        }
        fn send_request(&self, _: &ModelRequest) -> crate::Result<ModelResponse> {
            panic!("budget suspension must not request a failure explanation")
        }
    }

    impl AsyncModelProvider for NoSummary {
        fn provider_id(&self) -> &str {
            "fixture"
        }
        fn api_compatibility(&self) -> mez_agent::ProviderApiCompatibility {
            mez_agent::ProviderApiCompatibility::OpenAiChatCompletions
        }
        fn send_request_async<'a>(
            &'a self,
            _: &'a ModelRequest,
        ) -> std::pin::Pin<
            Box<dyn std::future::Future<Output = crate::Result<ModelResponse>> + Send + 'a>,
        > {
            panic!("budget suspension must not construct a failure explanation")
        }
    }

    fn summary_fixture() -> (ModelRequest, AgentTurnRecord) {
        let request = ModelRequest {
            provider: "fixture".into(),
            model: "fixture".into(),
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
            turn_id: "turn-1".into(),
            agent_id: "agent-1".into(),
            available_mcp_tools: Vec::new(),
            memory_actions_enabled: false,
            issue_actions_enabled: false,
            interaction_kind: ModelInteractionKind::ActionExecution,
            allowed_actions: AllowedActionSet::all_enabled(),
            stop: None,
            messages: Vec::new().into(),
        };
        let turn = AgentTurnRecord {
            turn_id: "turn-1".into(),
            conversation_id: "conversation-1".into(),
            agent_id: "agent-1".into(),
            pane_id: "%1".into(),
            trigger: mez_agent::AgentTurnTrigger::UserPrompt,
            started_at_unix_seconds: 0,
            deadline_at_unix_millis: 0,
            policy_profile: "ask".into(),
            model_profile: "default".into(),
            parent_turn_id: None,
            cooperation_mode: None,
            initial_capability: None,
            state: AgentTurnState::Running,
        };
        (request, turn)
    }

    /// Direct callers outside the ordinary runner must honor the same fence.
    #[tokio::test]
    async fn budget_suspension_summary_entry_never_invokes_provider() {
        let (request, turn) = summary_fixture();
        let error = MezError::new(
            crate::error::MezErrorKind::BudgetSuspended,
            "provider MAAP output is malformed: retry context limit",
        );
        assert!(
            summarize_provider_failure_execution(
                &NoSummary,
                &turn,
                &request,
                &error,
                Default::default(),
                &Default::default(),
            )
            .is_none()
        );
        assert!(
            summarize_provider_failure_execution_async(
                &NoSummary,
                &turn,
                &request,
                &error,
                Default::default(),
                &Default::default(),
            )
            .await
            .is_none()
        );
    }

    struct CheckpointProvider {
        calls: std::sync::atomic::AtomicUsize,
        output: Option<&'static str>,
    }

    impl AsyncModelProvider for CheckpointProvider {
        fn provider_id(&self) -> &str {
            "fixture"
        }

        fn api_compatibility(&self) -> mez_agent::ProviderApiCompatibility {
            mez_agent::ProviderApiCompatibility::OpenAiResponses
        }

        fn send_request_async<'a>(
            &'a self,
            request: &'a ModelRequest,
        ) -> std::pin::Pin<
            Box<dyn std::future::Future<Output = crate::Result<ModelResponse>> + Send + 'a>,
        > {
            Box::pin(async move {
                use std::sync::atomic::Ordering;
                assert_eq!(self.calls.fetch_add(1, Ordering::Relaxed), 0);
                assert_eq!(
                    request.interaction_kind,
                    ModelInteractionKind::SafetyCheckpoint
                );
                assert!(request.allowed_actions.actions.is_empty());
                assert_eq!(request.messages.len(), 1);
                let wire = mez_agent::openai_request::openai_responses_request_body(request)?;
                let body: serde_json::Value = serde_json::from_str(&wire).unwrap();
                assert!(body.get("tools").is_none());
                assert!(body.get("previous_response_id").is_none());
                assert!(!wire.contains("fixture-withheld"));
                assert!(request.prompt_cache_session_id.is_none());
                assert!(request.prompt_cache_lineage_id.is_none());
                if let Some(output) = self.output {
                    Ok(ModelResponse {
                        provider: "fixture".into(),
                        model: "fixture".into(),
                        raw_text: output.into(),
                        usage: Default::default(),
                        latest_request_usage: None,
                        quota_usage: Default::default(),
                        action_batch: None,
                        provider_transcript_events: Vec::new(),
                    })
                } else {
                    Err(
                        MezError::invalid_state("checkpoint refused").with_provider_failure_json(
                            r#"{"type":"provider_safety_stop","reason":"refusal"}"#,
                        ),
                    )
                }
            })
        }
    }

    #[tokio::test]
    async fn safety_checkpoint_isolated_once_and_remains_terminal() {
        use std::sync::atomic::Ordering;
        let (mut request, turn) = summary_fixture();
        request.prompt_cache_session_id = Some("fixture-withheld".into());
        request.prompt_cache_lineage_id = Some("fixture-withheld".into());
        request.messages.push(ModelMessage {
            role: ModelMessageRole::User,
            source: ContextSourceKind::RuntimeHint,
            placement: mez_agent::ContextPlacement::ConversationAppend,
            content: "fixture-withheld request".into(),
        });
        let error = MezError::invalid_state("fixture-withheld display")
            .with_provider_raw_text("fixture-withheld output")
            .with_provider_failure_json(
                r#"{"error":{"code":"content_policy_violation"},"status_code":503}"#,
            );
        assert_eq!(
            provider_error_retry_class(&error),
            mez_agent::ProviderErrorRetryClass::NonRetryable
        );
        for output in [Some("REVIEW_CHECKPOINT"), Some("[loop goal: met]"), None] {
            let provider = CheckpointProvider {
                calls: 0.into(),
                output,
            };
            let execution = summarize_provider_failure_execution_async(
                &provider,
                &turn,
                &request,
                &error,
                Default::default(),
                &Default::default(),
            )
            .await
            .unwrap();
            assert_eq!(provider.calls.load(Ordering::Relaxed), 1);
            assert_eq!(execution.terminal_state, AgentTurnState::Failed);
            assert_eq!(
                execution.request.messages.provider_safety_stop(),
                Some(ProviderSafetyStop::ContentFilter)
            );
            assert!(execution.response.provider_transcript_events.is_empty());
            assert!(!execution.response.raw_text.contains("fixture-withheld"));
            assert!(!execution.response.raw_text.contains("[loop goal: met]"));
            assert!(
                execution
                    .action_results
                    .iter()
                    .all(|result| result.action_type == "say")
            );
            assert_eq!(
                execution
                    .response
                    .raw_text
                    .contains("Review the recorded results"),
                output == Some("REVIEW_CHECKPOINT")
            );
        }
        let legacy = MezError::invalid_state(
            "OpenAI Responses API returned status 503: This content was flagged for possible cybersecurity risk."
        ).with_provider_failure_json(r#"{"status_code":503}"#);
        assert_eq!(
            provider_error_retry_class(&legacy),
            mez_agent::ProviderErrorRetryClass::NonRetryable
        );
        let execution = summarize_provider_failure_execution_async(
            &NoSummary,
            &turn,
            &request,
            &legacy,
            Default::default(),
            &Default::default(),
        )
        .await
        .unwrap();
        assert_eq!(execution.terminal_state, AgentTurnState::Failed);
        assert_eq!(execution.request.messages.provider_safety_stop(), None);
    }

    /// Verifies failure summaries retain the originating session catalog while
    /// their interaction mode separately restricts the response to `say`.
    #[test]
    fn failure_summary_retains_the_originating_action_catalog() {
        let mut request = ModelRequest {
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
            turn_id: "turn-1".to_string(),
            agent_id: "agent-1".to_string(),
            available_mcp_tools: Vec::new(),
            memory_actions_enabled: false,
            issue_actions_enabled: false,
            interaction_kind: ModelInteractionKind::ActionExecution,
            allowed_actions: AllowedActionSet::all_enabled(),
            stop: None,
            messages: Vec::new().into(),
        };
        let catalog = request.allowed_actions.clone();
        let error = MezError::invalid_state("provider unavailable");

        request = failure_summary_request(&request, "provider_error", &error, "raw failure");

        assert_eq!(
            request.interaction_kind,
            ModelInteractionKind::FailureSummary
        );
        assert_eq!(request.allowed_actions, catalog);
    }
}
