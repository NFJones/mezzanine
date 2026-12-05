//! Provider-independent request-input estimation.
//!
//! This module estimates the input size of the canonical provider wire body
//! after messages, request-local recovery input, action schemas, MCP schemas,
//! response wrappers, and provider controls have been rendered. The estimate
//! is deliberately deterministic rather than tokenizer-specific so product
//! scheduling can enforce an explicitly configured input cap before I/O while
//! retaining provider context-limit responses as the authoritative fallback.

use std::collections::BTreeMap;

use crate::deepseek::prepare_deepseek_chat_completions_request;
use crate::{
    AgentContext, AnthropicMessagesOptions, ModelRequest, OpenAiChatCompletionsOptions,
    ProviderApiCompatibility, ProviderBudgetProjection, ProviderRequestAssemblyResult,
    anthropic_messages_request_body, openai_chat_completions_request_body_with_stream,
    openai_responses_request_body_with_stream, projected_context_block_input_tokens,
};

/// Accounting-only attribution of context blocks against one complete request.
///
/// Block values are deterministic estimates; `reported_input_tokens` is an
/// independent provider observation of the entire request when available.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderContextInputAttribution {
    /// Estimated rendered size of each canonical context block, in block order.
    pub block_estimates: Vec<usize>,
    /// Estimated block cost present in the accepted request, excluding later events.
    pub accepted_block_estimate: usize,
    /// Estimated input tokens in the full serialized request.
    pub complete_request_estimate: usize,
    /// Remaining estimated request framing, prompt, and schema cost.
    pub non_block_estimate: usize,
    /// Provider-reported whole-request input tokens, never apportioned to blocks.
    pub reported_input_tokens: Option<u64>,
}

/// Attributes one assembled request without changing its wire representation.
///
/// A cached provider response still reports total input, including cache reads.
/// Unrendered provider-owned blocks have zero cost in this projection. Some
/// native groups replace neutral messages, so the residual is diagnostic, not
/// a proof that block estimates exactly sum to the provider's tokenization.
pub fn provider_context_input_attribution(
    context: &AgentContext,
    projection: Option<ProviderBudgetProjection<'_>>,
    accepted_request: &ModelRequest,
    complete_request: ProviderRequestInputEstimate,
    reported_input_tokens: Option<u64>,
) -> ProviderContextInputAttribution {
    let block_estimates = projected_context_block_input_tokens(context, projection);
    // The live context may already contain this response and its action results.
    // Match only exact framed messages present in the accepted request; never
    // subtract newly appended blocks from the older request's fixed overhead.
    let mut available = accepted_request.messages.iter().collect::<Vec<_>>();
    let mut accepted_block_estimate = 0usize;
    for (block, cost) in context.blocks().iter().zip(&block_estimates) {
        if *cost == 0 {
            continue;
        }
        let framed = format!(
            "{}{}",
            crate::model_context_block_header(block),
            block.content
        );
        if let Some(index) = available.iter().position(|message| {
            message.source == block.source
                && message.placement == block.placement
                && (message.content == framed || message.content == block.content)
        }) {
            available.remove(index);
            accepted_block_estimate = accepted_block_estimate.saturating_add(*cost);
        }
    }
    ProviderContextInputAttribution {
        block_estimates,
        accepted_block_estimate,
        complete_request_estimate: complete_request.input_tokens,
        non_block_estimate: complete_request
            .input_tokens
            .saturating_sub(accepted_block_estimate),
        reported_input_tokens,
    }
}

/// Conservative number of canonical wire bytes represented by one estimated
/// provider input token.
const PROVIDER_REQUEST_ESTIMATED_BYTES_PER_TOKEN: usize = 4;

/// Estimates provider-visible tokens for one UTF-8 text fragment using the
/// same deterministic approximation as complete canonical request bodies.
pub fn provider_text_input_token_estimate(text: &str) -> usize {
    text.len()
        .saturating_add(PROVIDER_REQUEST_ESTIMATED_BYTES_PER_TOKEN - 1)
        .saturating_div(PROVIDER_REQUEST_ESTIMATED_BYTES_PER_TOKEN)
}

/// Estimates one exact prepared provider body without rendering it again.
///
/// Adapter-internal retries use this boundary after provider-specific
/// preparation so cap enforcement measures the same bytes sent on the wire.
pub fn provider_request_input_estimate_from_body(body: &str) -> ProviderRequestInputEstimate {
    ProviderRequestInputEstimate {
        wire_bytes: body.len(),
        input_tokens: provider_text_input_token_estimate(body).max(1),
    }
}

/// Complete canonical provider-request input estimate.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProviderRequestInputEstimate {
    /// Bytes in the exact canonical JSON body submitted by the provider adapter.
    pub wire_bytes: usize,
    /// Deterministic estimated provider-visible input tokens.
    pub input_tokens: usize,
}

impl ProviderRequestInputEstimate {
    /// Returns whether this estimate exceeds one explicit positive input cap.
    pub fn exceeds_explicit_cap(self, max_input_tokens: usize) -> bool {
        max_input_tokens > 0 && self.input_tokens > max_input_tokens
    }
}

/// Estimates one fully rendered provider request before transport I/O.
///
/// `provider_options` must be the non-secret options for the selected provider,
/// and `stream` must match the transport mode. The provider-specific body
/// builders remain the single source of truth for request schemas and wrappers.
pub fn provider_request_input_estimate(
    request: &ModelRequest,
    api: ProviderApiCompatibility,
    provider_options: &BTreeMap<String, String>,
    stream: bool,
) -> ProviderRequestAssemblyResult<ProviderRequestInputEstimate> {
    let wire_body = canonical_request_body(request, api, provider_options, stream)?;
    Ok(provider_request_input_estimate_from_body(&wire_body))
}

/// Estimates the immutable base prompt, schemas and controls of an ordinary
/// request. Its first message must be the synthetic system/stable-prefix prompt
/// produced by canonical request assembly, independently of context blocks.
/// All later messages are accounted by canonical stable/raw costs instead.
///
/// Project to the base prompt before serialization: even an already assembled
/// request must not cause its conversation text to be rendered or JSON-parsed
/// again for fixed accounting. Callers should assemble a source-free frame to
/// avoid first projecting conversation text merely to discard it here.
/// No credentials, transport, compactor request or live mutation is involved.
pub fn provider_request_fixed_input_estimate(
    request: &ModelRequest,
    api: ProviderApiCompatibility,
    provider_options: &BTreeMap<String, String>,
    stream: bool,
) -> ProviderRequestAssemblyResult<ProviderRequestInputEstimate> {
    let base = request
        .messages
        .iter()
        .next()
        .filter(|message| {
            message.role == crate::ModelMessageRole::System
                && message.source == crate::ContextSourceKind::System
                && message.placement == crate::ContextPlacement::StablePrefix
        })
        .ok_or_else(|| {
            crate::ProviderRequestAssemblyError::invalid_state(
                "fixed accounting requires the canonical built-in system prompt first",
            )
        })?;
    let mut framing = request.clone();
    // Anthropic validates that ordinary requests have a nonempty user message.
    // This accounting-only whitespace sentinel is removed from the wire value
    // below; it never contributes source, becomes a task, or reaches transport.
    framing.messages = vec![
        base.clone(),
        crate::ModelMessage {
            role: crate::ModelMessageRole::User,
            source: crate::ContextSourceKind::UserInstruction,
            placement: crate::ContextPlacement::ConversationAppend,
            content: " ".into(),
        },
    ]
    .into();
    let wire_body = canonical_request_body(&framing, api, provider_options, stream)?;
    let mut body: serde_json::Value = serde_json::from_str(&wire_body).map_err(|error| {
        crate::ProviderRequestAssemblyError::invalid_state(format!(
            "invalid canonical request JSON: {error}"
        ))
    })?;
    // Remove only the validation sentinel. Preserve the actual serialized base
    // prompt, including its provider role, cache controls and JSON escaping.
    match api {
        ProviderApiCompatibility::OpenAiResponses => {
            body["input"] = serde_json::json!([]);
        }
        ProviderApiCompatibility::OpenAiChatCompletions
        | ProviderApiCompatibility::DeepSeekChatCompletions => {
            body["messages"]
                .as_array_mut()
                .ok_or_else(|| {
                    crate::ProviderRequestAssemblyError::invalid_state(
                        "canonical chat framing has no message array",
                    )
                })?
                .truncate(1);
        }
        ProviderApiCompatibility::AnthropicMessages => {
            body["messages"] = serde_json::json!([]);
        }
    }
    let framing = serde_json::to_string(&body).map_err(|error| {
        crate::ProviderRequestAssemblyError::invalid_state(format!(
            "failed to encode request framing: {error}"
        ))
    })?;
    Ok(provider_request_input_estimate_from_body(&framing))
}

/// Shares the provider-owned serializers between complete and fixed accounting.
fn canonical_request_body(
    request: &ModelRequest,
    api: ProviderApiCompatibility,
    provider_options: &BTreeMap<String, String>,
    stream: bool,
) -> ProviderRequestAssemblyResult<String> {
    Ok(match api {
        ProviderApiCompatibility::OpenAiResponses => {
            openai_responses_request_body_with_stream(request, stream)?
        }
        ProviderApiCompatibility::OpenAiChatCompletions => {
            let options = OpenAiChatCompletionsOptions::from_provider_options(provider_options)?;
            openai_chat_completions_request_body_with_stream(
                request,
                options,
                stream && options.streaming_enabled(),
            )?
        }
        ProviderApiCompatibility::DeepSeekChatCompletions => {
            prepare_deepseek_chat_completions_request(request, stream)?.body
        }
        ProviderApiCompatibility::AnthropicMessages => {
            let options = AnthropicMessagesOptions::from_provider_options(provider_options)?;
            anthropic_messages_request_body(request, stream, &options)?
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        AllowedActionSet, ContextPlacement, ContextSourceKind, ModelInteractionKind, ModelMessage,
        ModelMessageRole,
    };

    /// Builds a request whose canonical bodies include system/user messages,
    /// action schemas, and request-state wrappers.
    fn complete_test_request(provider: &str) -> ModelRequest {
        ModelRequest {
            provider: provider.to_string(),
            model: "test-model".to_string(),
            model_capabilities: Default::default(),
            max_input_tokens: None,
            reasoning_effort: None,
            thinking_enabled: None,
            latency_preference: None,
            prompt_cache_retention: None,
            max_output_tokens: Some(512),
            temperature: None,
            prompt_cache_session_id: Some("session-1".to_string()),
            prompt_cache_lineage_id: Some("lineage-1".to_string()),
            turn_id: "turn-1".to_string(),
            agent_id: "agent-1".to_string(),
            available_mcp_tools: Vec::new(),
            memory_actions_enabled: true,
            issue_actions_enabled: true,
            interaction_kind: ModelInteractionKind::ActionExecution,
            allowed_actions: AllowedActionSet::say_only(),
            stop: None,
            messages: vec![
                ModelMessage {
                    role: ModelMessageRole::System,
                    source: ContextSourceKind::System,
                    placement: ContextPlacement::StablePrefix,
                    content: "system authority and complete response contract".to_string(),
                },
                ModelMessage {
                    role: ModelMessageRole::User,
                    source: ContextSourceKind::UserInstruction,
                    placement: ContextPlacement::ConversationAppend,
                    content: "return one schema-valid action batch".to_string(),
                },
            ]
            .into(),
        }
    }

    /// Large context payloads must not inflate fixed input, whereas the actual
    /// built-in prompt must. Exercise all wire adapters, not a byte-only helper.
    #[test]
    fn fixed_request_estimate_excludes_context_payload_for_all_adapters() {
        for (api, provider) in [
            (ProviderApiCompatibility::OpenAiResponses, "openai"),
            (
                ProviderApiCompatibility::OpenAiChatCompletions,
                "openai-compatible",
            ),
            (
                ProviderApiCompatibility::DeepSeekChatCompletions,
                "deepseek",
            ),
            (ProviderApiCompatibility::AnthropicMessages, "anthropic"),
        ] {
            let options = BTreeMap::new();
            let request = complete_test_request(provider);
            let fixed =
                provider_request_fixed_input_estimate(&request, api, &options, true).unwrap();
            assert!(fixed.input_tokens > 0);
            let mut dense = request.clone();
            dense.messages = request
                .messages
                .iter()
                .cloned()
                .enumerate()
                .map(|(index, mut message)| {
                    if index != 0 {
                        message.content = " dense\\\"code\n你好 ".repeat(5_000);
                    }
                    message
                })
                .collect::<Vec<_>>()
                .into();
            assert_eq!(
                provider_request_fixed_input_estimate(&dense, api, &options, true).unwrap(),
                fixed
            );
            let mut larger_prompt = request.clone();
            let mut messages = larger_prompt.messages.iter().cloned().collect::<Vec<_>>();
            messages[0]
                .content
                .push_str(&"immutable runtime policy ".repeat(1_000));
            larger_prompt.messages = messages.into();
            assert!(
                provider_request_fixed_input_estimate(&larger_prompt, api, &options, true)
                    .unwrap()
                    .input_tokens
                    > fixed.input_tokens + 1_000,
                "{api:?}: built-in prompt must remain mandatory input"
            );
            assert!(
                provider_request_input_estimate(&dense, api, &options, true)
                    .unwrap()
                    .input_tokens
                    > fixed.input_tokens + 1_000
            );
            let mut schemas_disabled = request.clone();
            schemas_disabled.allowed_actions = AllowedActionSet::from_actions([]);
            assert!(
                provider_request_fixed_input_estimate(&schemas_disabled, api, &options, true)
                    .unwrap()
                    .input_tokens
                    <= fixed.input_tokens
            );
            assert_eq!(
                request,
                complete_test_request(provider),
                "accounting changed outgoing input"
            );
        }
    }

    /// A missing synthetic prompt is an assembly error, not permission to
    /// undercount input or mistake the first historical user for fixed policy.
    #[test]
    fn fixed_request_estimate_refuses_missing_canonical_prompt() {
        let mut request = complete_test_request("openai");
        request.messages = request
            .messages
            .iter()
            .skip(1)
            .cloned()
            .collect::<Vec<_>>()
            .into();
        assert!(
            provider_request_fixed_input_estimate(
                &request,
                ProviderApiCompatibility::OpenAiResponses,
                &BTreeMap::new(),
                true,
            )
            .is_err()
        );
        request.messages = Vec::new().into();
        assert!(
            provider_request_fixed_input_estimate(
                &request,
                ProviderApiCompatibility::OpenAiResponses,
                &BTreeMap::new(),
                true,
            )
            .is_err()
        );
    }

    /// Verifies whole-request provider usage is not falsely apportioned to
    /// blocks and framing remains a distinct estimated cost.
    #[test]
    fn context_attribution_separates_reported_total_from_estimated_blocks() {
        let mut context = crate::AgentContext::new_durable(vec![
            crate::ContextBlock::stable_instruction(
                ContextSourceKind::Policy,
                "policy",
                "keep exact instructions",
            ),
            crate::ContextBlock::user_event("user prompt", "inspect the source"),
        ])
        .unwrap();
        let estimate = ProviderRequestInputEstimate {
            wire_bytes: 4_000,
            input_tokens: 1_000,
        };
        let mut accepted = complete_test_request("openai");
        accepted.messages = context
            .blocks()
            .iter()
            .map(|block| ModelMessage {
                role: ModelMessageRole::User,
                source: block.source,
                placement: block.placement,
                content: format!(
                    "{}{}",
                    crate::model_context_block_header(block),
                    block.content
                ),
            })
            .collect::<Vec<_>>()
            .into();
        let attribution =
            provider_context_input_attribution(&context, None, &accepted, estimate, Some(823));
        assert_eq!(attribution.block_estimates.len(), 2);
        assert!(attribution.block_estimates.iter().all(|cost| *cost > 0));
        assert_eq!(attribution.reported_input_tokens, Some(823));
        assert_eq!(attribution.complete_request_estimate, 1_000);
        assert_eq!(
            attribution.accepted_block_estimate,
            attribution.block_estimates.iter().sum::<usize>()
        );
        assert_eq!(
            attribution.non_block_estimate,
            1_000 - attribution.block_estimates.iter().sum::<usize>()
        );
        assert_eq!(
            provider_context_input_attribution(&context, None, &accepted, estimate, None)
                .reported_input_tokens,
            None
        );
        let prior_overhead = attribution.non_block_estimate;
        context
            .append_assistant_event(
                "later response",
                "z".repeat(8_000),
                crate::ContextExecutionGroupId::new("later-result").unwrap(),
            )
            .unwrap();
        let later =
            provider_context_input_attribution(&context, None, &accepted, estimate, Some(823));
        assert_eq!(later.non_block_estimate, prior_overhead);
        assert_eq!(
            later.accepted_block_estimate,
            attribution.accepted_block_estimate
        );
        assert!(
            later.block_estimates.iter().sum::<usize>()
                > attribution.block_estimates.iter().sum::<usize>()
        );
    }

    #[test]
    /// Verifies complete canonical request estimation has an exact inclusive
    /// cap boundary: equality dispatches while one token below fails closed.
    fn explicit_input_cap_boundary_is_inclusive() {
        let request = complete_test_request("openai");
        let estimate = provider_request_input_estimate(
            &request,
            ProviderApiCompatibility::OpenAiResponses,
            &BTreeMap::new(),
            true,
        )
        .unwrap();

        assert!(estimate.wire_bytes > 0);
        assert!(!estimate.exceeds_explicit_cap(estimate.input_tokens));
        assert!(estimate.exceeds_explicit_cap(estimate.input_tokens - 1));
    }

    #[test]
    /// Verifies every supported provider API estimates its canonical JSON body.
    fn complete_wire_estimation_covers_every_provider_api() {
        let cases = [
            ("openai", ProviderApiCompatibility::OpenAiResponses),
            (
                "openai-compatible",
                ProviderApiCompatibility::OpenAiChatCompletions,
            ),
            (
                "deepseek",
                ProviderApiCompatibility::DeepSeekChatCompletions,
            ),
            ("anthropic", ProviderApiCompatibility::AnthropicMessages),
        ];

        for (provider, api) in cases {
            let complete = complete_test_request(provider);
            let complete_estimate =
                provider_request_input_estimate(&complete, api, &BTreeMap::new(), true).unwrap();

            assert!(complete_estimate.wire_bytes > 0);
            assert!(complete_estimate.input_tokens > 0);
        }
    }

    /// Verifies generic Chat Completions accounting renders the configured
    /// streaming request body rather than estimating the legacy unary shape.
    #[test]
    fn generic_chat_accounting_uses_opt_in_stream_mode() {
        let request = complete_test_request("openai-compatible");
        let provider_options = BTreeMap::from([("streaming".to_string(), "enabled".to_string())]);
        let options =
            OpenAiChatCompletionsOptions::from_provider_options(&provider_options).unwrap();
        let expected =
            openai_chat_completions_request_body_with_stream(&request, options, true).unwrap();

        let estimate = provider_request_input_estimate(
            &request,
            ProviderApiCompatibility::OpenAiChatCompletions,
            &provider_options,
            true,
        )
        .unwrap();

        assert_eq!(estimate.wire_bytes, expected.len());
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&expected).unwrap()["stream"],
            true
        );
    }

    /// Verifies DeepSeek accounting measures the byte length of the exact
    /// capability-shaped body returned by centralized request preparation.
    ///
    /// This exercises thinking, mapped reasoning effort, streaming, forced
    /// MAAP schema rendering, and `max_tokens` together so accounting cannot
    /// silently drift from the body used by the live provider adapter.
    #[test]
    fn deepseek_accounting_is_byte_exact_with_prepared_body() {
        let mut request = complete_test_request("deepseek");
        request.model = "deepseek-v4-pro".to_string();
        request.model_capabilities = crate::ModelCapabilities {
            metadata_policy: crate::ModelCapabilityMetadataPolicy::ModelMetadata,
            openai_prompt_cache_generation: None,
            openai_prompt_cache_mode: crate::OpenAiPromptCacheMode::Implicit,
            openai_responses_require_any_tool: false,
            native_thinking: true,
            supported_reasoning_efforts: vec!["high".to_string(), "max".to_string()],
            reasoning_efforts_explicit: true,
            function_tools: true,
            forced_tool_choice: true,
            streaming: true,
            max_output_tokens: true,
        };
        request.reasoning_effort = Some("max".to_string());
        request.thinking_enabled = Some(true);
        request.allowed_actions = AllowedActionSet::action_execution_base();

        let prepared = prepare_deepseek_chat_completions_request(&request, true).unwrap();
        let estimate = provider_request_input_estimate(
            &request,
            ProviderApiCompatibility::DeepSeekChatCompletions,
            &BTreeMap::new(),
            true,
        )
        .unwrap();

        assert!(prepared.effective_stream);
        assert_eq!(estimate.wire_bytes, prepared.body.len());
        assert_eq!(
            estimate.input_tokens,
            provider_text_input_token_estimate(&prepared.body).max(1)
        );
    }
}
