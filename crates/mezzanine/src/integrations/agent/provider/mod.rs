//! Agent Provider implementation.
//!
//! This module owns the agent provider boundary for Mezzanine. It keeps related
//! state transitions and helper routines localized so neighboring modules
//! interact through typed APIs instead of duplicating subsystem details.

use super::{BTreeMap, ExposeSecret, MaapBatch, MezError, Result, SecretString};
use sha2::{Digest, Sha256};
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

/// Validates one required concrete provider-adapter field.
fn validate_non_empty(field: &str, value: &str) -> Result<()> {
    if value.is_empty() {
        Err(MezError::invalid_args(format!("{field} must not be empty")))
    } else {
        Ok(())
    }
}

/// Wraps an already encoded provider body in the shared JSON POST envelope.
///
/// Adapters validate their own endpoint, timeout, credentials and body first.
/// Explicit headers are applied last so adapter routing headers can override
/// the defaults without changing provider-specific authorization policy.
fn provider_json_post_request(
    endpoint: &str,
    body: String,
    stream: bool,
    timeout_ms: u64,
    headers: BTreeMap<String, String>,
) -> ProviderHttpRequest {
    let mut common_headers = BTreeMap::from([
        (
            "Accept".to_string(),
            if stream {
                "text/event-stream"
            } else {
                "application/json"
            }
            .to_string(),
        ),
        ("Content-Type".to_string(), "application/json".to_string()),
    ]);
    common_headers.extend(headers);
    ProviderHttpRequest {
        method: "POST".to_string(),
        url: endpoint.to_string(),
        headers: common_headers,
        body,
        timeouts: mez_agent::ProviderHttpTimeouts::from_total(timeout_ms),
        max_response_bytes: None,
    }
}

/// Reports whether the provider explicitly identified its response body as JSON.
fn openai_response_is_json(headers: &BTreeMap<String, String>) -> bool {
    headers
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case("content-type"))
        .is_some_and(|(_, value)| {
            let value = value.to_ascii_lowercase();
            value.contains("application/json") || value.contains("+json")
        })
}

/// Preserves already observed streaming expense when transport/status failure
/// bypasses parser finalization. Missing receipts remain unknown, never zero
/// counters manufactured from request estimates or source text.
fn openai_error_with_incurred_usage(
    error: MezError,
    usage: Option<mez_agent::ModelTokenUsage>,
) -> MezError {
    match usage {
        Some(usage) => error.with_provider_incurred_usage(usage),
        None => error,
    }
}

/// MAAP validation follows successful Responses decoding. Its rejection must
/// retain the exact decoded expense, not turn the physical inference into a
/// zero-cost parse failure. The original typed validation diagnostic survives.
fn openai_action_batch_with_usage(
    raw_text: &str,
    request: &ModelRequest,
    usage: mez_agent::ModelTokenUsage,
) -> Result<Option<mez_agent::MaapBatch>> {
    (|| {
        if !request.interaction_kind.expects_maap_batch() {
            return Ok(None);
        }
        match parse_provider_native_maap_action_batch(raw_text, request)? {
            Some(batch) => Ok(Some(batch)),
            None => parse_fenced_maap_action_batch_for_turn(
                raw_text,
                &request.turn_id,
                &request.agent_id,
            )
            .map_err(|error| provider_maap_parse_error(error, raw_text)),
        }
    })()
    .map_err(|error: MezError| {
        // This legacy normalized shape cannot distinguish absent dimensions
        // from zero. Do not mint a zero receipt here; presence-aware budget
        // settlement must retain the original per-dimension wire evidence.
        let reported = (!usage.is_zero()
            || usage.cached_input_tokens.is_some()
            || usage.cache_write_input_tokens.is_some())
        .then_some(usage);
        openai_error_with_incurred_usage(error, reported)
    })
}

/// Extracts a completed Responses identifier for private comparison lineage.
///
/// The identifier is never projected into observations or transcript content.
fn openai_response_id(response: &mez_agent::ProviderHttpResponse) -> Option<String> {
    let body = serde_json::from_str::<serde_json::Value>(&response.body)
        .ok()
        .or_else(|| {
            mez_agent::parse_sse_events(
                &response.body,
                "OpenAI response ID did not contain SSE data events",
            )
            .ok()?
            .into_iter()
            .rev()
            .find_map(|event| serde_json::from_str::<serde_json::Value>(&event.data).ok())
        })?;
    body.get("response")
        .unwrap_or(&body)
        .get("id")
        .and_then(serde_json::Value::as_str)
        .filter(|id| !id.is_empty())
        .map(str::to_string)
}

/// Removes the direct-OpenAI cache option unsupported by the ChatGPT backend.
fn remove_openai_prompt_cache_options(body: &mut serde_json::Value) {
    if let Some(body) = body.as_object_mut() {
        body.remove("prompt_cache_options");
    }
}

/// Summarizes the exact serialized OpenAI request without retaining contents.
fn openai_final_wire_diagnostics(request: &ProviderHttpRequest) -> OpenAiFinalWireDiagnostics {
    let sha256_hex = |bytes: &[u8]| {
        Sha256::digest(bytes)
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>()
    };
    let body = serde_json::from_str::<serde_json::Value>(&request.body).ok();
    let input = body.as_ref().and_then(|body| body.get("input"));
    let input_text = input.and_then(|input| serde_json::to_string(input).ok());
    let header_digest = |name: &str| {
        request
            .headers
            .iter()
            .find(|(header, _)| header.eq_ignore_ascii_case(name))
            .map(|(_, value)| sha256_hex(value.as_bytes()))
    };
    OpenAiFinalWireDiagnostics {
        body_bytes: request.body.len(),
        body_sha256: sha256_hex(request.body.as_bytes()),
        input_bytes: input_text.as_ref().map(String::len),
        input_items: input.and_then(serde_json::Value::as_array).map(Vec::len),
        input_sha256: input_text
            .as_ref()
            .map(|input| sha256_hex(input.as_bytes())),
        instructions_sha256: body
            .as_ref()
            .and_then(|body| body.get("instructions"))
            .and_then(|instructions| serde_json::to_string(instructions).ok())
            .map(|instructions| sha256_hex(instructions.as_bytes())),
        tools_sha256: body
            .as_ref()
            .and_then(|body| body.get("tools"))
            .and_then(|tools| serde_json::to_string(tools).ok())
            .map(|tools| sha256_hex(tools.as_bytes())),
        prompt_cache_options_present: body
            .as_ref()
            .is_some_and(|body| body.get("prompt_cache_options").is_some()),
        requested_reasoning_effort: body
            .as_ref()
            .and_then(|body| body.pointer("/reasoning/effort"))
            .and_then(serde_json::Value::as_str)
            .map(openai_reasoning_effort_category),
        requested_service_tier: body
            .as_ref()
            .and_then(|body| body.get("service_tier"))
            .and_then(serde_json::Value::as_str)
            .map(openai_service_tier_category),
        chatgpt_session_id_sha256: header_digest(CHATGPT_SESSION_ID_HEADER),
        chatgpt_turn_state_sha256: header_digest(CHATGPT_TURN_STATE_HEADER),
    }
}

/// Maps a requested reasoning effort onto a bounded diagnostic category.
fn openai_reasoning_effort_category(value: &str) -> String {
    match value {
        "low" | "medium" | "high" | "xhigh" | "minimal" => value.to_string(),
        _ => "unknown".to_string(),
    }
}

/// Summarizes one successful OpenAI response without retaining response content.
fn openai_response_diagnostics(
    response: &mez_agent::ProviderHttpResponse,
) -> OpenAiResponseDiagnostics {
    let sha256_hex = |value: &str| {
        Sha256::digest(value.as_bytes())
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>()
    };
    let body = serde_json::from_str::<serde_json::Value>(&response.body)
        .ok()
        .or_else(|| {
            mez_agent::parse_sse_events(
                &response.body,
                "OpenAI response diagnostics did not contain SSE data events",
            )
            .ok()?
            .into_iter()
            .rev()
            .find_map(|event| serde_json::from_str::<serde_json::Value>(&event.data).ok())
        });
    let Some(body) = body else {
        return OpenAiResponseDiagnostics {
            response_id_sha256: None,
            server_request_id_sha256: response
                .headers
                .iter()
                .find(|(name, _)| {
                    name.eq_ignore_ascii_case("x-request-id")
                        || name.eq_ignore_ascii_case("request-id")
                })
                .map(|(_, value)| sha256_hex(value)),
            chatgpt_turn_state_sha256: response
                .headers
                .iter()
                .find(|(name, _)| name.eq_ignore_ascii_case(CHATGPT_TURN_STATE_HEADER))
                .map(|(_, value)| sha256_hex(value)),
            effective_service_tier: None,
            cache_comparison_outcome: None,
            cache_miss_reason: None,
            comparison_reusable_tokens: None,
            cache_missed_tokens: None,
            native_output_kinds: Vec::new(),
            reasoning_payload_present: false,
        };
    };
    let response_value = body.get("response").unwrap_or(&body);
    let output = body
        .get("output")
        .or_else(|| response_value.get("output"))
        .and_then(serde_json::Value::as_array);
    OpenAiResponseDiagnostics {
        response_id_sha256: response_value
            .get("id")
            .and_then(serde_json::Value::as_str)
            .map(sha256_hex),
        server_request_id_sha256: response
            .headers
            .iter()
            .find(|(name, _)| {
                name.eq_ignore_ascii_case("x-request-id") || name.eq_ignore_ascii_case("request-id")
            })
            .map(|(_, value)| sha256_hex(value)),
        chatgpt_turn_state_sha256: response
            .headers
            .iter()
            .find(|(name, _)| name.eq_ignore_ascii_case(CHATGPT_TURN_STATE_HEADER))
            .map(|(_, value)| sha256_hex(value)),
        effective_service_tier: response_value
            .get("service_tier")
            .and_then(serde_json::Value::as_str)
            .map(openai_service_tier_category),
        cache_comparison_outcome: response_value
            .pointer("/prompt_cache_diagnostics/type")
            .and_then(serde_json::Value::as_str)
            .map(openai_cache_comparison_outcome_category),
        cache_miss_reason: response_value
            .pointer("/prompt_cache_diagnostics/reason")
            .and_then(serde_json::Value::as_str)
            .map(openai_cache_miss_reason_category),
        comparison_reusable_tokens: response_value
            .pointer("/prompt_cache_diagnostics/comparison_reusable_tokens")
            .and_then(serde_json::Value::as_u64),
        cache_missed_tokens: response_value
            .pointer("/prompt_cache_diagnostics/cache_missed_tokens")
            .and_then(serde_json::Value::as_u64),
        native_output_kinds: output
            .into_iter()
            .flatten()
            .filter_map(|item| item.get("type").and_then(serde_json::Value::as_str))
            .map(openai_output_kind_category)
            .collect(),
        reasoning_payload_present: output.into_iter().flatten().any(|item| {
            item.get("type").and_then(serde_json::Value::as_str) == Some("reasoning")
                && item
                    .get("summary")
                    .or_else(|| item.get("content"))
                    .or_else(|| item.get("encrypted_content"))
                    .is_some()
        }),
    }
}

/// Maps a provider-reported tier onto a bounded diagnostic category.
fn openai_service_tier_category(value: &str) -> String {
    match value {
        "default" | "flex" | "priority" | "auto" | "standard" => value.to_string(),
        _ => "unknown".to_string(),
    }
}

/// Maps a server cache-comparison outcome onto a bounded category.
fn openai_cache_comparison_outcome_category(value: &str) -> String {
    match value {
        "cache_hit" | "cache_miss" | "comparison_response_not_found" | "unavailable" => {
            value.to_string()
        }
        _ => "unknown".to_string(),
    }
}

/// Maps a documented cache-miss reason onto a bounded category.
fn openai_cache_miss_reason_category(value: &str) -> String {
    match value {
        "model_changed"
        | "prompt_cache_key_changed"
        | "service_tier_changed"
        | "tools_changed"
        | "text_format_changed"
        | "reasoning_effort_changed"
        | "verbosity_changed"
        | "context_compacted"
        | "input_changed" => value.to_string(),
        _ => "unknown".to_string(),
    }
}

/// Maps a provider-reported output kind onto a bounded diagnostic category.
fn openai_output_kind_category(value: &str) -> String {
    match value {
        "reasoning"
        | "message"
        | "function_call"
        | "function_call_output"
        | "web_search_call"
        | "computer_call"
        | "code_interpreter_call"
        | "image_generation_call"
        | "local_shell_call"
        | "custom_tool_call" => value.to_string(),
        _ => "unknown".to_string(),
    }
}

#[cfg(test)]
mod openai_response_diagnostics_tests {
    use super::{
        CHATGPT_TURN_STATE_HEADER, OpenAiResponseDiagnostics, openai_response_diagnostics,
    };
    use mez_agent::ProviderHttpResponse;
    use std::collections::BTreeMap;

    /// Verifies successful Responses diagnostics retain routing and output shape
    /// without retaining identifiers, reasoning content, or visible output.
    #[test]
    fn response_diagnostics_redact_response_content_and_identifiers() {
        let response = ProviderHttpResponse {
            status_code: 200,
            headers: BTreeMap::from([
                ("x-request-id".to_string(), "PRIVATE_REQUEST_ID".to_string()),
                (
                    CHATGPT_TURN_STATE_HEADER.to_string(),
                    "PRIVATE_RETURNED_TURN_STATE".to_string(),
                ),
            ]),
            body: serde_json::json!({
                "id": "PRIVATE_RESPONSE_ID",
                "service_tier": "priority",
                "output": [
                    {"type": "reasoning", "summary": [{"text": "PRIVATE_REASONING"}]},
                    {"type": "message", "content": [{"text": "PRIVATE_OUTPUT"}]}
                ]
            })
            .to_string(),
        };

        let diagnostics: OpenAiResponseDiagnostics = openai_response_diagnostics(&response);

        assert_eq!(
            diagnostics.effective_service_tier.as_deref(),
            Some("priority")
        );
        assert_eq!(diagnostics.native_output_kinds, ["reasoning", "message"]);
        assert!(diagnostics.reasoning_payload_present);
        assert_eq!(
            diagnostics.response_id_sha256.as_deref().map(str::len),
            Some(64)
        );
        assert_eq!(
            diagnostics
                .server_request_id_sha256
                .as_deref()
                .map(str::len),
            Some(64)
        );
        assert_eq!(
            diagnostics
                .chatgpt_turn_state_sha256
                .as_deref()
                .map(str::len),
            Some(64)
        );
        let rendered = format!("{diagnostics:?}");
        assert!(!rendered.contains("PRIVATE_RESPONSE_ID"));
        assert!(!rendered.contains("PRIVATE_REQUEST_ID"));
        assert!(!rendered.contains("PRIVATE_RETURNED_TURN_STATE"));
        assert!(!rendered.contains("PRIVATE_REASONING"));
        assert!(!rendered.contains("PRIVATE_OUTPUT"));
    }

    /// Verifies unrecognized provider metadata is collapsed into bounded
    /// categories while encrypted reasoning still records payload presence.
    #[test]
    fn response_diagnostics_bounds_unknown_metadata_and_detects_encrypted_reasoning() {
        let response = ProviderHttpResponse {
            status_code: 200,
            headers: BTreeMap::new(),
            body: serde_json::json!({
                "service_tier": "PRIVATE_TIER\ninjected",
                "output": [
                    {"type": "PRIVATE_KIND\ninjected"},
                    {"type": "reasoning", "encrypted_content": "PRIVATE_ENCRYPTED_REASONING"}
                ]
            })
            .to_string(),
        };

        let diagnostics = openai_response_diagnostics(&response);

        assert_eq!(
            diagnostics.effective_service_tier.as_deref(),
            Some("unknown")
        );
        assert_eq!(diagnostics.native_output_kinds, ["unknown", "reasoning"]);
        assert!(diagnostics.reasoning_payload_present);
        let rendered = format!("{diagnostics:?}");
        assert!(!rendered.contains("PRIVATE_TIER"));
        assert!(!rendered.contains("PRIVATE_KIND"));
        assert!(!rendered.contains("PRIVATE_ENCRYPTED_REASONING"));
    }

    /// Verifies the terminal Responses SSE event yields the same bounded
    /// metadata as a unary response without retaining event payload content.
    #[test]
    fn response_diagnostics_reads_completed_sse_response_metadata() {
        let response = ProviderHttpResponse {
            status_code: 200,
            headers: BTreeMap::new(),
            body: concat!(
                "event: response.completed\n",
                "data: {\"type\":\"response.completed\",\"response\":{\"id\":\"PRIVATE_SSE_RESPONSE_ID\",\"service_tier\":\"flex\",\"prompt_cache_diagnostics\":{\"type\":\"cache_miss\",\"reason\":\"tools_changed\",\"comparison_reusable_tokens\":5629,\"cache_missed_tokens\":5629},\"output\":[{\"type\":\"reasoning\",\"summary\":[{\"text\":\"PRIVATE_SSE_REASONING\"}]}]}}\n\n"
            )
            .to_string(),
        };

        let diagnostics = openai_response_diagnostics(&response);

        assert_eq!(diagnostics.effective_service_tier.as_deref(), Some("flex"));
        assert_eq!(
            diagnostics.cache_comparison_outcome.as_deref(),
            Some("cache_miss")
        );
        assert_eq!(
            diagnostics.cache_miss_reason.as_deref(),
            Some("tools_changed")
        );
        assert_eq!(diagnostics.comparison_reusable_tokens, Some(5629));
        assert_eq!(diagnostics.cache_missed_tokens, Some(5629));
        assert_eq!(diagnostics.native_output_kinds, ["reasoning"]);
        assert!(diagnostics.reasoning_payload_present);
        assert_eq!(
            diagnostics.response_id_sha256.as_deref().map(str::len),
            Some(64)
        );
        assert!(!format!("{diagnostics:?}").contains("PRIVATE_SSE_RESPONSE_ID"));
        assert!(!format!("{diagnostics:?}").contains("PRIVATE_SSE_REASONING"));
    }
}

// Model provider traits and OpenAI Responses adapter.

mod anthropic;
pub(crate) mod budget_deadline;
mod chat_completions;
mod deepseek;
mod errors;
mod observation_delivery;
mod openai_chat_completions;
mod stream_usage_custody;
mod transport_custody;
mod wire_attempt;
use crate::integrations::http::AsyncProviderHttpTransport;
#[cfg(test)]
use crate::integrations::http::ProviderHttpTransport;
use anthropic::AnthropicMessagesDialect;
pub use chat_completions::ChatCompletionsProvider;
use deepseek::DeepSeekChatCompletionsDialect;
#[cfg(test)]
pub use deepseek::build_deepseek_chat_completions_http_request;
use errors::provider_maap_parse_error;
pub(crate) use errors::{
    bounded_provider_event_kind, provider_error_retry_class, provider_error_retry_class_from_parts,
    provider_event_error_from_parts, provider_event_error_kind,
};
use mez_agent::OpenAiResponsesStreamDecoder;
use mez_agent::parse_openai_models_http_body;
use mez_agent::provider_quota_usage_from_headers;
use mez_agent::{
    DEFAULT_PROVIDER_TIMEOUT_MS, ModelRequest, ModelResponse, ProviderAuthMetadata,
    ProviderCredentialKind, ProviderCredentialSource, ProviderHttpRequest, ProviderHttpResponse,
    ProviderModelCatalog,
};
use mez_agent::{
    openai_models_endpoint_for_responses_endpoint, openai_responses_endpoint_for_base_url,
    provider_catalog_reasoning_levels,
};
use mez_agent::{
    openai_responses_request_body_with_stream_and_cache_comparison,
    parse_openai_responses_provider_body,
};
use mez_agent::{parse_fenced_maap_action_batch_for_turn, parse_maap_action_batch_json_for_turn};
use mez_agent::{
    provider_error_detail as openai_provider_error_detail,
    provider_failure_json_with_retry_headers as openai_provider_failure_json_with_retry_headers,
};
mod final_usage_custody;
pub(crate) use final_usage_custody::ProviderFinalUsage;
#[cfg(test)]
pub(crate) use observation_delivery::observe_and_acknowledge_for_test;
pub(crate) use observation_delivery::{
    PendingProviderWireObservations, ProviderObservationReceipt, ProviderObservationReceiptFactory,
    ProviderObservationReceiptSource,
};
use openai_chat_completions::OpenAiChatCompletionsDialect;
pub(crate) use transport_custody::ProviderTransportRetirement;

use mez_agent::{CHATGPT_RESPONSES_ENDPOINT, OPENAI_RESPONSES_ENDPOINT};

/// Direct OpenAI Chat Completions endpoint used with OpenAI API-key credentials.
const OPENAI_CHAT_COMPLETIONS_ENDPOINT: &str = "https://api.openai.com/v1/chat/completions";

/// Maximum decoded `say.text` bytes delivered in one progress event.
pub(crate) const STREAMING_SAY_TEXT_CHUNK_LIMIT_BYTES: usize = 16 * 1024;

/// Classifies one concrete provider request for cache and cost diagnostics.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProviderRequestPurpose {
    /// User-visible agent execution, including capability and repair rounds.
    Execution,
    /// Automatic model or reasoning-profile selection.
    Routing,
    /// Model-backed conversation compaction.
    Compaction,
    /// Model-backed durable-memory generation.
    Memory,
    /// Generated display title under its original auxiliary owner.
    Title,
    /// Code-owned macro step judgment, including its repair attempts.
    MacroJudge,
    /// Code-owned sandbox failure classification.
    SandboxAssessment,
    /// Failure characterization, including output/MAAP repair retries.
    FailureSummary,
}

impl ProviderRequestPurpose {
    /// Returns the stable diagnostic name for this request class.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Execution => "execution",
            Self::Routing => "routing",
            Self::Title | Self::MacroJudge | Self::SandboxAssessment | Self::FailureSummary => {
                "auxiliary"
            }
            Self::Compaction => "compaction",
            Self::Memory => "memory",
        }
    }
}

/// Content-free observation of one concrete provider request and its outcome.
///
/// Prompt and tool-result bytes never enter this record. OpenAI-specific data
/// consists only of sizes, hashes, routing-key identity, and message digests.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderWireRequestObservation {
    /// Monotonic identity within the owning worker dispatch.
    pub request_id: String,
    /// Issued execution or compaction claim that owns checkpointed expense.
    /// This identity never authorizes response content or replacement work.
    pub claim_generation: Option<u64>,
    /// One-based wire-attempt ordinal within the logical provider call.
    pub attempt_index: usize,
    /// Content-free reason for an adapter-internal retry, when applicable.
    pub retry_reason: Option<String>,
    /// Conversation that owns the request.
    pub conversation_id: String,
    /// Runtime turn that owns the request.
    pub turn_id: String,
    /// Agent identity that owns the request.
    pub agent_id: String,
    /// Pane associated with the conversation.
    pub pane_id: String,
    /// Configured provider identity.
    pub provider: String,
    /// Hashed provider endpoint/account routing namespace.
    pub cache_namespace: String,
    /// Concrete model identity.
    pub model: String,
    /// Prompt-cache lineage identity, when available.
    pub prompt_cache_lineage_id: Option<String>,
    /// Provider interaction mode.
    pub interaction_kind: String,
    /// Current concrete action surface.
    pub allowed_actions: String,
    /// Provider-neutral digest of the complete session-owned MAAP catalog.
    pub schema_digest: String,
    /// Provider output-token budget sent with this exact request.
    pub max_output_tokens: Option<usize>,
    /// Temporary output-limit retry override carried by this exact request.
    pub output_limit_retry_override_tokens: Option<usize>,
    /// Content-free provider cache-continuity warning for this request.
    pub continuity_warning: Option<String>,
    /// Execution, routing, or other auxiliary request class.
    pub purpose: ProviderRequestPurpose,
    /// Number of provider-neutral request messages.
    pub message_count: usize,
    /// Total provider-neutral message content bytes.
    pub message_bytes: usize,
    /// Durable always-exposed MCP directory bytes.
    pub mcp_directory_bytes: usize,
    /// Durable MCP server-search action-result bytes.
    pub mcp_search_result_bytes: usize,
    /// Durable MCP server-retrieval action-result bytes.
    pub mcp_retrieved_contract_bytes: usize,
    /// Durable MCP tool-call action-result bytes.
    pub mcp_action_result_bytes: usize,
    /// Exact durable action-result bytes included in this request.
    pub action_result_bytes: usize,
    /// Content-free shape of the final serialized provider request, when the
    /// adapter transforms the canonical request before transport.
    pub final_wire_diagnostics: Option<OpenAiFinalWireDiagnostics>,
    /// Content-free metadata retained from the completed provider reply.
    pub response_diagnostics: Option<OpenAiResponseDiagnostics>,
    /// OpenAI Responses cache diagnostics, when applicable.
    pub openai_diagnostics: Option<mez_agent::OpenAiPromptCacheDiagnostics>,
    /// Whether OpenAI diagnostic construction failed independently of send.
    pub diagnostics_failed: bool,
    /// Exact usage returned by this request, when provider accounting exists.
    pub usage: Option<mez_agent::ModelTokenUsage>,
    /// Independent primary wire-counter presence. None is legacy/unqualified;
    /// false is missing/invalid, not numeric zero. This is not final coverage.
    pub usage_presence: Option<mez_agent::ModelTokenUsagePresence>,
    /// Whether the provider request returned a usable response.
    pub succeeded: bool,
    /// Content-free failure classification when the request failed.
    pub failure_kind: Option<String>,
    /// Elapsed monotonic transport and response-normalization time in milliseconds.
    pub elapsed_ms: Option<u64>,
}

/// Content-free digest of the final OpenAI Responses request sent on the wire.
///
/// This record deliberately excludes all request and routing-token contents.
/// It lets diagnostics distinguish a local pre-transform shape from the body
/// and selected routing headers actually sent by a provider adapter.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpenAiFinalWireDiagnostics {
    /// Canonical serialized request body byte count.
    pub body_bytes: usize,
    /// SHA-256 of the complete serialized request body.
    pub body_sha256: String,
    /// Canonical serialized `input` array byte count, when present.
    pub input_bytes: Option<usize>,
    /// Number of `input` items, when the final body contains an array.
    pub input_items: Option<usize>,
    /// SHA-256 of the final `input` array, when present.
    pub input_sha256: Option<String>,
    /// SHA-256 of final front-loaded instructions, when present.
    pub instructions_sha256: Option<String>,
    /// SHA-256 of final tool definitions, when present.
    pub tools_sha256: Option<String>,
    /// Whether the final body contains direct OpenAI cache options.
    pub prompt_cache_options_present: bool,
    /// Requested reasoning effort category in the final serialized request.
    pub requested_reasoning_effort: Option<String>,
    /// Requested service-tier category in the final serialized request.
    pub requested_service_tier: Option<String>,
    /// Digest of the sent ChatGPT session-affinity header, when present.
    pub chatgpt_session_id_sha256: Option<String>,
    /// Digest of the replayed ChatGPT same-turn token, when present.
    pub chatgpt_turn_state_sha256: Option<String>,
}

/// Content-free metadata retained from one successful OpenAI Responses reply.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpenAiResponseDiagnostics {
    /// Digest of the provider response identifier, when present.
    pub response_id_sha256: Option<String>,
    /// Digest of the server request identifier, when present.
    pub server_request_id_sha256: Option<String>,
    /// Digest of the returned ChatGPT same-turn token, when present.
    pub chatgpt_turn_state_sha256: Option<String>,
    /// Effective server-selected service tier, when reported.
    pub effective_service_tier: Option<String>,
    /// Bounded server cache-comparison outcome, when requested and reported.
    pub cache_comparison_outcome: Option<String>,
    /// Bounded cache-miss reason, when reported.
    pub cache_miss_reason: Option<String>,
    /// Server-estimated reusable comparison-prefix tokens, when reported.
    pub comparison_reusable_tokens: Option<u64>,
    /// Server-estimated comparison-prefix tokens not reused, when reported.
    pub cache_missed_tokens: Option<u64>,
    /// Ordered native output-item kinds without their contents.
    pub native_output_kinds: Vec<String>,
    /// Whether any native output item carries a reasoning payload.
    pub reasoning_payload_present: bool,
}

/// Completed OpenAI Responses result or downstream parse failure paired with
/// content-free reply metadata from the received transport response.
type OpenAiResponsesCompleted = (Result<ModelResponse>, OpenAiResponseDiagnostics);

/// Constant-space expense retained when an auxiliary response cannot be adopted.
/// Normal outcome accounting remains authoritative; this snapshot is used only
/// after its producer is destroyed and the terminal outcome is unavailable.
#[derive(Debug, Default, Clone, Copy)]
pub(crate) struct ProviderReportedUsage {
    /// Disjoint normalized usage from completed concrete wire observations.
    pub(crate) usage: mez_agent::ModelTokenUsage,
    /// Reports with known usage, including an explicitly reported zero.
    pub(crate) known_observations: u64,
}

/// Request-owner-local reported expense, independent of channel acknowledgement.
pub(crate) type SharedProviderReportedUsage =
    std::sync::Arc<std::sync::Mutex<ProviderReportedUsage>>;

/// Actor-bound observation sink shared by every provider call in one worker.
pub struct ProviderWireRequestObserver {
    budget_deadline: Option<budget_deadline::ProviderBudgetDeadline>,
    conversation_id: String,
    pane_id: String,
    sender: tokio::sync::mpsc::Sender<ProviderWireRequestObservation>,
    claim_generation: Option<u64>,
    pending: Option<PendingProviderWireObservations>,
    budget_receipts: Option<std::sync::Arc<dyn ProviderObservationReceiptFactory>>,
    budget_receipt_source: Option<std::sync::Arc<dyn ProviderObservationReceiptSource>>,
    reported: Option<SharedProviderReportedUsage>,
    #[cfg(test)]
    usage_prefix_witness: Option<std::sync::Arc<tokio::sync::Notify>>,
    /// A journal-owned observation lost its actor delivery channel. The
    /// observed adapter must fail locally instead of advancing private work.
    delivery_failed: AtomicBool,
}

/// Process-local monotonic identity for concrete provider requests.
static NEXT_PROVIDER_WIRE_REQUEST_ID: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(1);

impl ProviderWireRequestObserver {
    /// Creates one sequential observation owner for a provider worker.
    pub fn new(
        conversation_id: impl Into<String>,
        pane_id: impl Into<String>,
        sender: tokio::sync::mpsc::Sender<ProviderWireRequestObservation>,
    ) -> Self {
        Self {
            conversation_id: conversation_id.into(),
            budget_deadline: None,
            pane_id: pane_id.into(),
            sender,
            claim_generation: None,
            pending: None,
            budget_receipts: None,
            budget_receipt_source: None,
            reported: None,
            #[cfg(test)]
            usage_prefix_witness: None,
            delivery_failed: AtomicBool::new(false),
        }
    }

    /// Observe actual decoder capture without publishing an observation,
    /// checkpointing expense, yielding or changing transport/admission.
    #[cfg(test)]
    pub(crate) fn with_usage_prefix_witness_for_test(
        mut self,
        witness: std::sync::Arc<tokio::sync::Notify>,
    ) -> Self {
        self.usage_prefix_witness = Some(witness);
        self
    }

    /// Associates observations with the immutable issued expense owner.
    pub(crate) fn with_budget_deadline(
        mut self,
        clock: budget_deadline::ProviderBudgetDeadline,
    ) -> Self {
        self.budget_deadline = Some(clock);
        self
    }

    pub(crate) fn budget_deadline(&self) -> Option<&budget_deadline::ProviderBudgetDeadline> {
        self.budget_deadline.as_ref()
    }

    /// Associates observations with the immutable issued expense owner.
    pub fn with_claim_generation(mut self, generation: u64) -> Self {
        self.claim_generation = Some(generation);
        self
    }

    /// Retains observations before the channel send can yield or be cancelled.
    pub(crate) fn with_pending_observations(
        mut self,
        pending: PendingProviderWireObservations,
    ) -> Self {
        self.pending = Some(pending);
        self
    }

    /// Staged native receipt capture requires original journal custody before I/O.
    #[cfg_attr(
        not(test),
        allow(dead_code, reason = "physical-attempt assembly remains staged")
    )]
    pub(crate) fn with_budget_receipts(
        mut self,
        factory: std::sync::Arc<dyn ProviderObservationReceiptFactory>,
    ) -> Result<Self> {
        if self.budget_receipts.is_some() || self.budget_receipt_source.is_some() {
            return Err(MezError::conflict("budget receipt owner already installed"));
        }
        self.pending
            .as_ref()
            .ok_or_else(|| {
                MezError::invalid_state("budget receipts require an original observation journal")
            })?
            .require_budget_receipts()?;
        self.budget_receipts = Some(factory);
        Ok(self)
    }

    /// Install one request-owned pure allocator before work begins. The selected
    /// per-exchange factory is retained by the plan/journal, not reconstructed
    /// from a final response. Production budget activation remains staged.
    #[cfg_attr(
        not(test),
        allow(dead_code, reason = "physical-attempt assembly remains staged")
    )]
    pub(crate) fn with_budget_receipt_source(
        mut self,
        source: std::sync::Arc<dyn ProviderObservationReceiptSource>,
    ) -> Result<Self> {
        if self.budget_receipts.is_some() || self.budget_receipt_source.is_some() {
            return Err(MezError::conflict("budget receipt owner already installed"));
        }
        self.pending
            .as_ref()
            .ok_or_else(|| {
                MezError::invalid_state("budget receipts require an original observation journal")
            })?
            .require_budget_receipts()?;
        self.budget_receipt_source = Some(source);
        Ok(self)
    }

    /// Retains each normalized wire report once before cancellable delivery.
    /// This sink never submits billing events; ordinary completion and captured
    /// cancellation choose one accounting outcome for the same issued owner.
    pub(crate) fn with_reported_usage(mut self, reported: SharedProviderReportedUsage) -> Self {
        self.reported = Some(reported);
        self
    }

    /// A valid original ACK does not make a closed consumer serviceable for
    /// continuation or another request. Optional diagnostics remain best effort.
    fn required_delivery_failed(&self) -> bool {
        if self.pending.is_some() && self.sender.is_closed() {
            self.delivery_failed.store(true, Ordering::Release);
        }
        self.delivery_failed.load(Ordering::Acquire)
    }

    /// Allocates the next process-local request identity.
    fn next_request_id(&self) -> String {
        let sequence = NEXT_PROVIDER_WIRE_REQUEST_ID
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
            .max(1);
        format!("wire-{sequence}")
    }
}

/// Observation state passed through one logical provider call.
pub struct ProviderWireObservationContext<'a> {
    observer: &'a ProviderWireRequestObserver,
    purpose: ProviderRequestPurpose,
    cache_namespace: String,
    openai_diagnostics: Option<mez_agent::OpenAiPromptCacheDiagnostics>,
    diagnostics_failed: bool,
    /// Handoff generation only, not another usage ledger or admission permit.
    retained_observations: AtomicU64,
    /// One native exchange's content-free identity, frozen before transport.
    planned_wire: std::sync::Mutex<Option<wire_attempt::PlannedWireAttempt>>,
}

/// Concrete adapter evidence overrides logical result totals, even when absent.
/// Legacy providers can still infer usage from their result; that fallback must
/// never turn a merged retry total or numeric default into a new wire receipt.
#[derive(Clone, Copy)]
enum WireUsageEvidence {
    ResultFallback(Option<mez_agent::ModelTokenUsage>),
    Concrete(Option<mez_agent::ModelTokenUsage>),
}

/// Content-free details captured from one final OpenAI Responses wire attempt.
struct FinalWireObservation {
    final_wire_diagnostics: Option<OpenAiFinalWireDiagnostics>,
    response_diagnostics: Option<OpenAiResponseDiagnostics>,
    elapsed_ms: Option<u64>,
    usage_evidence: WireUsageEvidence,
    usage_presence: Option<mez_agent::ModelTokenUsagePresence>,
}

impl<'a> ProviderWireObservationContext<'a> {
    /// Creates context for every concrete send made by one provider call.
    fn new(
        observer: &'a ProviderWireRequestObserver,
        purpose: ProviderRequestPurpose,
        cache_namespace: String,
        diagnostics: Result<Option<mez_agent::OpenAiPromptCacheDiagnostics>>,
    ) -> Self {
        let (openai_diagnostics, diagnostics_failed) = match diagnostics {
            Ok(diagnostics) => (diagnostics, false),
            Err(_) => (None, true),
        };
        Self {
            observer,
            purpose,
            cache_namespace,
            openai_diagnostics,
            diagnostics_failed,
            retained_observations: AtomicU64::new(0),
            planned_wire: Default::default(),
        }
    }

    /// Borrow the original factory retained by the pre-send journal. Neither a
    /// canceled admission waiter nor a failed admission discards that source.
    async fn authorize_wire_attempt(&self) -> Result<()> {
        if self.observer.required_delivery_failed() {
            return Err(MezError::invalid_state(
                "provider observation acknowledgment unavailable",
            ));
        }
        let planned = self
            .planned_wire
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
            .ok_or_else(|| MezError::invalid_state("provider wire attempt was not planned"))?;
        if let Some(factory) = &planned.factory {
            factory.before_send(&planned.observation).await?;
        }
        if self.observer.required_delivery_failed() {
            return Err(MezError::invalid_state(
                "provider observation acknowledgment unavailable",
            ));
        }
        Ok(())
    }

    /// Emits one content-free observation for one concrete wire attempt.
    pub async fn observe(
        &self,
        request: &ModelRequest,
        attempt_index: usize,
        retry_reason: Option<&str>,
        result: &Result<ModelResponse>,
    ) {
        self.observe_with_final_wire(
            request,
            attempt_index,
            retry_reason,
            FinalWireObservation {
                final_wire_diagnostics: None,
                response_diagnostics: None,
                elapsed_ms: None,
                usage_evidence: WireUsageEvidence::ResultFallback(None),
                usage_presence: None,
            },
            result,
        )
        .await;
    }

    /// Transfer concrete receipt presence before disarming cancellation custody.
    /// None is authoritative absence, not permission to infer from merged totals.
    async fn observe_with_reported_usage(
        &self,
        request: &ModelRequest,
        attempt_index: usize,
        retry_reason: Option<&str>,
        reported_usage: Option<(
            mez_agent::ModelTokenUsage,
            mez_agent::ModelTokenUsagePresence,
        )>,
        result: &Result<ModelResponse>,
    ) {
        self.observe_with_final_wire(
            request,
            attempt_index,
            retry_reason,
            FinalWireObservation {
                final_wire_diagnostics: None,
                response_diagnostics: None,
                elapsed_ms: None,
                usage_evidence: WireUsageEvidence::Concrete(reported_usage.map(|(usage, _)| usage)),
                usage_presence: Some(
                    reported_usage
                        .map(|(_, presence)| presence)
                        .unwrap_or_default(),
                ),
            },
            result,
        )
        .await;
    }

    /// Emits one observation with diagnostics derived from its transported request.
    async fn observe_with_final_wire(
        &self,
        request: &ModelRequest,
        attempt_index: usize,
        retry_reason: Option<&str>,
        final_wire: FinalWireObservation,
        result: &Result<ModelResponse>,
    ) {
        let usage = match final_wire.usage_evidence {
            WireUsageEvidence::Concrete(usage) => usage,
            WireUsageEvidence::ResultFallback(reported_usage) => result
                .as_ref()
                .ok()
                .and_then(|response| {
                    response.latest_request_usage.or_else(|| {
                        let usage = response.usage;
                        (!usage.is_zero()
                            || usage.cached_input_tokens.is_some()
                            || usage.cache_write_input_tokens.is_some())
                        .then_some(usage)
                    })
                })
                .or_else(|| {
                    result.as_ref().err().and_then(|error| {
                        let usage = error.provider_incurred_usage();
                        (!usage.is_zero()).then_some(usage)
                    })
                })
                .or(reported_usage),
        };
        let failure_kind = result
            .as_ref()
            .err()
            .map(|error| provider_wire_failure_kind(error).to_string());
        let observation = self.build_wire_observation(
            request,
            attempt_index,
            retry_reason,
            final_wire,
            usage,
            result.is_ok(),
            failure_kind,
        );
        self.retain_wire_observation(&observation);
        let id = observation.request_id.clone();
        let requires_checkpoint = self.observer.pending.is_some();
        if self.observer.sender.send(observation).await.is_err() {
            if requires_checkpoint {
                self.observer.delivery_failed.store(true, Ordering::Release);
            }
            return;
        }
        if requires_checkpoint && let Some(pending) = &self.observer.pending {
            tokio::select! {
                biased;
                () = pending.wait_for_acknowledgment(&id) => {}
                () = self.observer.sender.closed() => {
                    self.observer.delivery_failed.store(true, Ordering::Release);
                }
            }
        }
    }

    /// Builds only content-free diagnostics; neither registration nor permission.
    #[expect(
        clippy::too_many_arguments,
        reason = "one existing wire observation boundary"
    )]
    fn build_wire_observation(
        &self,
        request: &ModelRequest,
        attempt_index: usize,
        retry_reason: Option<&str>,
        final_wire: FinalWireObservation,
        usage: Option<mez_agent::ModelTokenUsage>,
        succeeded: bool,
        failure_kind: Option<String>,
    ) -> ProviderWireRequestObservation {
        ProviderWireRequestObservation {
            request_id: self
                .planned_wire_id()
                .unwrap_or_else(|| self.observer.next_request_id()),
            claim_generation: self.observer.claim_generation,
            attempt_index,
            retry_reason: retry_reason.map(str::to_string),
            conversation_id: self.observer.conversation_id.clone(),
            turn_id: request.turn_id.clone(),
            agent_id: request.agent_id.clone(),
            pane_id: self.observer.pane_id.clone(),
            provider: request.provider.clone(),
            cache_namespace: self.cache_namespace.clone(),
            model: request.model.clone(),
            prompt_cache_lineage_id: request.prompt_cache_lineage_id.clone(),
            interaction_kind: request.interaction_kind.as_str().to_string(),
            allowed_actions: request.allowed_actions.action_type_names().join(","),
            schema_digest: mez_agent::provider_neutral_schema_digest(&request.allowed_actions),
            max_output_tokens: request.max_output_tokens,
            output_limit_retry_override_tokens: request.max_output_tokens.filter(|_| {
                request.interaction_kind == mez_agent::ModelInteractionKind::OutputLimitRetry
            }),
            continuity_warning: request
                .messages
                .provider_continuity_warning()
                .map(str::to_string),
            purpose: self.purpose,
            message_count: request.messages.len(),
            message_bytes: request.messages.iter().fold(0usize, |total, message| {
                total.saturating_add(message.content.len())
            }),
            mcp_directory_bytes: request
                .messages
                .iter()
                .filter(|message| {
                    message.placement == mez_agent::ContextPlacement::ConversationAppend
                        && message.source == mez_agent::ContextSourceKind::McpCatalogSnapshot
                })
                .fold(0usize, |total, message| {
                    total.saturating_add(message.content.len())
                }),
            mcp_search_result_bytes: provider_action_result_bytes(request, "mcp_server_search"),
            mcp_retrieved_contract_bytes: provider_action_result_bytes(request, "mcp_server_get"),
            mcp_action_result_bytes: provider_action_result_bytes(request, "mcp_call"),
            action_result_bytes: request
                .messages
                .iter()
                .filter(|message| {
                    message.placement == mez_agent::ContextPlacement::ConversationAppend
                        && message.source == mez_agent::ContextSourceKind::ActionResult
                })
                .fold(0usize, |total, message| {
                    total.saturating_add(message.content.len())
                }),
            final_wire_diagnostics: final_wire.final_wire_diagnostics,
            response_diagnostics: final_wire.response_diagnostics,
            openai_diagnostics: self.openai_diagnostics.clone(),
            diagnostics_failed: self.diagnostics_failed,
            usage,
            usage_presence: final_wire.usage_presence,
            succeeded,
            failure_kind,
            elapsed_ms: final_wire.elapsed_ms,
        }
    }

    /// Retains one immutable completed or interrupted observation before any
    /// cancellable channel operation. Producer retirement still gates draining.
    fn retain_wire_observation(&self, observation: &ProviderWireRequestObservation) {
        let factory = self.planned_wire_factory(&observation.request_id);
        let newly_retained = self.observer.pending.as_ref().is_none_or(|pending| {
            pending.retain_with_receipt(observation.clone(), factory.as_ref())
        });
        if !newly_retained {
            // Refusal is not a custody handoff. Leave the original plan and
            // stack fallback armed; an exact duplicate was already handed off
            // by its first finalizer and needs no second generation advance.
            return;
        }
        if let (Some(reported), Some(usage)) = (&self.observer.reported, observation.usage) {
            // Each concrete attempt emits one fresh wire identity above. Keep
            // only its disjoint counters, never response content or a growing
            // history of acknowledged observations.
            let mut reported = reported.lock().unwrap_or_else(|error| error.into_inner());
            reported.usage.add_assign(usage);
            reported.known_observations = reported.known_observations.saturating_add(1);
        }
        self.finish_planned_wire(&observation.request_id);
        self.retained_observations.fetch_add(1, Ordering::Release);
    }
}

/// Returns exact durable action-result bytes for one MAAP action type.
fn provider_action_result_bytes(request: &ModelRequest, action_type: &str) -> usize {
    let marker = format!(" {action_type} ");
    request
        .messages
        .iter()
        .filter(|message| {
            message.placement == mez_agent::ContextPlacement::ConversationAppend
                && message.source == mez_agent::ContextSourceKind::ActionResult
                && message.content.contains(&marker)
        })
        .fold(0usize, |total, message| {
            total.saturating_add(message.content.len())
        })
}

/// Returns a stable content-free provider failure classification.
fn provider_wire_failure_kind(error: &MezError) -> &'static str {
    if provider_error_retry_class(error) == mez_agent::ProviderErrorRetryClass::RetryableIncomplete
    {
        return "retryable_incomplete";
    }
    match error.kind() {
        crate::error::MezErrorKind::InvalidArgs => "invalid_args",
        crate::error::MezErrorKind::InvalidState => "invalid_state",
        crate::error::MezErrorKind::Config => "config",
        crate::error::MezErrorKind::Io => "io",
        crate::error::MezErrorKind::Conflict => "conflict",
        crate::error::MezErrorKind::NotFound => "not_found",
        crate::error::MezErrorKind::Forbidden => "forbidden",
        crate::error::MezErrorKind::RateLimited => "rate_limited",
        crate::error::MezErrorKind::BudgetSuspended => "budget_suspended",
        crate::error::MezErrorKind::NotImplemented => "not_implemented",
    }
}

/// Provider adapter that records every concrete request without retaining prompt bytes.
pub struct ObservedAsyncModelProvider<'a, P> {
    provider: &'a P,
    observer: &'a ProviderWireRequestObserver,
    purpose: ProviderRequestPurpose,
}

impl<'a, P> ObservedAsyncModelProvider<'a, P> {
    /// Wraps one concrete provider with a worker-owned diagnostic observer.
    pub fn new(
        provider: &'a P,
        observer: &'a ProviderWireRequestObserver,
        purpose: ProviderRequestPurpose,
    ) -> Self {
        Self {
            provider,
            observer,
            purpose,
        }
    }
}

/// Builds a stable, non-secret provider cache namespace from endpoint routing.
pub(super) fn provider_cache_namespace(provider_id: &str, endpoint: &str) -> String {
    provider_cache_namespace_with_headers(provider_id, endpoint, &BTreeMap::new())
}

/// Builds a cache namespace that includes non-secret account-routing headers.
fn provider_cache_namespace_with_headers(
    provider_id: &str,
    endpoint: &str,
    routing_headers: &BTreeMap<String, String>,
) -> String {
    let mut material = endpoint.to_string();
    for (name, value) in routing_headers.iter().filter(|(name, _)| {
        name.eq_ignore_ascii_case(OPENAI_ORGANIZATION_HEADER)
            || name.eq_ignore_ascii_case(OPENAI_PROJECT_HEADER)
            || name.eq_ignore_ascii_case(CHATGPT_ACCOUNT_ID_HEADER)
    }) {
        material.push('\0');
        material.push_str(&name.to_ascii_lowercase());
        material.push('=');
        material.push_str(value);
    }
    let digest = Sha256::digest(material.as_bytes());
    let endpoint_digest = digest
        .iter()
        .take(8)
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    format!("{provider_id}:{endpoint_digest}")
}

#[cfg(test)]
mod provider_wire_namespace_tests {
    use super::*;

    /// Verifies cache namespaces include only non-secret provider routing
    /// identity and ignore credentials and unrelated request headers.
    #[test]
    fn cache_namespace_hashes_only_allowlisted_routing_headers() {
        let endpoint = "https://api.openai.test/v1/responses";
        let base = provider_cache_namespace_with_headers("openai", endpoint, &BTreeMap::new());
        let mut unrelated = BTreeMap::new();
        unrelated.insert(
            "Authorization".to_string(),
            "Bearer private-token".to_string(),
        );
        unrelated.insert("X-Diagnostic".to_string(), "changed".to_string());
        assert_eq!(
            provider_cache_namespace_with_headers("openai", endpoint, &unrelated),
            base
        );

        for header in [
            OPENAI_ORGANIZATION_HEADER,
            OPENAI_PROJECT_HEADER,
            CHATGPT_ACCOUNT_ID_HEADER,
        ] {
            let mut routed = unrelated.clone();
            routed.insert(header.to_ascii_lowercase(), "route-a".to_string());
            let first = provider_cache_namespace_with_headers("openai", endpoint, &routed);
            routed.insert(header.to_ascii_uppercase(), "route-b".to_string());
            let second = provider_cache_namespace_with_headers("openai", endpoint, &routed);
            assert_ne!(first, base, "{header} must affect cache routing scope");
            assert_ne!(second, first, "{header} value changes must isolate scope");
        }
    }

    /// Verifies ChatGPT session affinity remains stable for one account and
    /// changes when authenticated account ownership changes.
    #[test]
    fn chatgpt_session_affinity_isolated_by_account() {
        let body = serde_json::json!({"prompt_cache_key": "mez-session-key"});
        let first_headers = BTreeMap::from([(
            CHATGPT_ACCOUNT_ID_HEADER.to_string(),
            "account-a".to_string(),
        )]);
        let second_headers = BTreeMap::from([(
            CHATGPT_ACCOUNT_ID_HEADER.to_string(),
            "account-b".to_string(),
        )]);

        let first = chatgpt_responses_session_id(&body, &first_headers).unwrap();
        assert_eq!(
            first,
            chatgpt_responses_session_id(&body, &first_headers).unwrap()
        );
        assert_ne!(
            first,
            chatgpt_responses_session_id(&body, &second_headers).unwrap()
        );
    }
}

/// Returns one MAAP-bearing text or native-argument fragment from an SSE event.
pub(super) fn provider_maap_stream_fragment(event: &mez_agent::SseEvent) -> Option<String> {
    let value = serde_json::from_str::<serde_json::Value>(event.data.trim()).ok()?;
    value
        .get("delta")
        .and_then(serde_json::Value::as_str)
        .or_else(|| {
            value
                .pointer("/delta/content")
                .and_then(serde_json::Value::as_str)
        })
        .or_else(|| {
            value
                .pointer("/delta/partial_json")
                .and_then(serde_json::Value::as_str)
        })
        .or_else(|| {
            value
                .pointer("/choices/0/delta/content")
                .and_then(serde_json::Value::as_str)
        })
        .or_else(|| {
            value
                .pointer("/choices/0/delta/tool_calls/0/function/arguments")
                .and_then(serde_json::Value::as_str)
        })
        .filter(|fragment| !fragment.is_empty())
        .map(str::to_string)
}

/// Splits oversized text deltas at UTF-8 boundaries while preserving barriers.
fn bounded_streaming_say_events(
    events: Vec<mez_agent::StreamingSayEvent>,
) -> Vec<mez_agent::StreamingSayEvent> {
    let mut bounded = Vec::new();
    for event in events {
        let (text, rebuild): (String, Box<dyn Fn(String) -> mez_agent::StreamingSayEvent>) =
            match event {
                mez_agent::StreamingSayEvent::RationaleTextDelta { text } => (
                    text,
                    Box::new(|text| mez_agent::StreamingSayEvent::RationaleTextDelta { text }),
                ),
                mez_agent::StreamingSayEvent::TextDelta { action_index, text } => (
                    text,
                    Box::new(move |text| mez_agent::StreamingSayEvent::TextDelta {
                        action_index,
                        text,
                    }),
                ),
                mez_agent::StreamingSayEvent::MessagePayloadDelta { action_index, text } => (
                    text,
                    Box::new(
                        move |text| mez_agent::StreamingSayEvent::MessagePayloadDelta {
                            action_index,
                            text,
                        },
                    ),
                ),
                mez_agent::StreamingSayEvent::ShellCommandTextDelta { action_index, text } => (
                    text,
                    Box::new(
                        move |text| mez_agent::StreamingSayEvent::ShellCommandTextDelta {
                            action_index,
                            text,
                        },
                    ),
                ),
                mez_agent::StreamingSayEvent::ShellCommandSummaryTextDelta {
                    action_index,
                    text,
                } => (
                    text,
                    Box::new(move |text| {
                        mez_agent::StreamingSayEvent::ShellCommandSummaryTextDelta {
                            action_index,
                            text,
                        }
                    }),
                ),
                event => {
                    bounded.push(event);
                    continue;
                }
            };
        if text.is_empty() {
            continue;
        };
        let mut start = 0usize;
        while start < text.len() {
            let mut end = start
                .saturating_add(STREAMING_SAY_TEXT_CHUNK_LIMIT_BYTES)
                .min(text.len());
            while end > start && !text.is_char_boundary(end) {
                end -= 1;
            }
            if end == start {
                let Some(character) = text[start..].chars().next() else {
                    break;
                };
                end = start.saturating_add(character.len_utf8());
            }
            bounded.push(rebuild(text[start..end].to_string()));
            start = end;
        }
    }
    bounded
}

/// Latches the first dialect decoder error while forwarding only the source
/// event's MAAP fragments in order. The event that fails decoding can still
/// contain a usable fragment; subsequent progress is suppressed, but received
/// events still reach the decoder so later usage evidence is not discarded.
/// The first error remains authoritative: later output cannot restore success.
/// Completion, HTTP errors and retries remain owned by each adapter.
struct SseProgressForwarder<E> {
    error: Option<E>,
    extractor: mez_agent::StreamingSayExtractor,
}

impl<E> Default for SseProgressForwarder<E> {
    fn default() -> Self {
        Self {
            error: None,
            extractor: mez_agent::StreamingSayExtractor::default(),
        }
    }
}

impl<E> SseProgressForwarder<E> {
    /// Applies one dialect event and returns its ordered, bounded progress
    /// delivery future without holding a decoder borrow across the send.
    fn on_event(
        &mut self,
        event: &mez_agent::SseEvent,
        decode: impl FnOnce(&mez_agent::SseEvent) -> std::result::Result<Option<String>, E>,
        progress: Option<tokio::sync::mpsc::Sender<mez_agent::StreamingSayEvent>>,
    ) -> Pin<Box<dyn Future<Output = ()> + Send>> {
        let mut events = Vec::new();
        let forward_progress = self.error.is_none();
        if let Err(error) = decode(event)
            && self.error.is_none()
        {
            self.error = Some(error);
        }
        if forward_progress && let Some(fragment) = provider_maap_stream_fragment(event) {
            events = bounded_streaming_say_events(self.extractor.push_delta(&fragment));
        }
        Box::pin(async move {
            let Some(progress) = progress else {
                return;
            };
            for event in events {
                if progress.send(event).await.is_err() {
                    break;
                }
            }
        })
    }
}

#[cfg(test)]
mod streaming_say_progress_tests {
    use super::*;

    /// Verifies oversized deltas are split losslessly without cutting a
    /// multi-byte scalar or moving lifecycle barriers around the text.
    #[test]
    fn bounded_streaming_say_events_preserve_utf8_and_order() {
        let source = format!(
            "{}😀{}",
            "a".repeat(STREAMING_SAY_TEXT_CHUNK_LIMIT_BYTES - 1),
            "b".repeat(STREAMING_SAY_TEXT_CHUNK_LIMIT_BYTES)
        );
        let events = bounded_streaming_say_events(vec![
            mez_agent::StreamingSayEvent::TextDelta {
                action_index: 3,
                text: source.clone(),
            },
            mez_agent::StreamingSayEvent::TextComplete { action_index: 3 },
            mez_agent::StreamingSayEvent::ActionComplete { action_index: 3 },
        ]);

        assert!(events.len() >= 3, "events={events:?}");
        assert!(events[..events.len() - 2].iter().all(|event| matches!(
            event,
            mez_agent::StreamingSayEvent::TextDelta { text, .. }
                if text.len() <= STREAMING_SAY_TEXT_CHUNK_LIMIT_BYTES
        )));
        assert!(matches!(
            &events[events.len() - 2..],
            [
                mez_agent::StreamingSayEvent::TextComplete { action_index: 3 },
                mez_agent::StreamingSayEvent::ActionComplete { action_index: 3 }
            ]
        ));
        let reconstructed = events
            .iter()
            .filter_map(|event| match event {
                mez_agent::StreamingSayEvent::TextDelta { text, .. } => Some(text.as_str()),
                _ => None,
            })
            .collect::<String>();
        assert_eq!(reconstructed, source);
    }

    /// The first decoder failure still forwards its own parseable fragment,
    /// while later events update decoder evidence but emit no more progress.
    #[tokio::test]
    async fn sse_forwarder_latches_first_error_after_forwarding_its_event() {
        let mut forwarder = SseProgressForwarder::<&str>::default();
        let (sender, mut receiver) = tokio::sync::mpsc::channel(32);
        let event = mez_agent::SseEvent {
            name: None,
            data: serde_json::json!({"delta": "{\"rationale\":\"first\",\"actions\":[]}"})
                .to_string(),
        };
        forwarder
            .on_event(&event, |_| Err("first failure"), Some(sender.clone()))
            .await;
        let first_events = std::iter::from_fn(|| receiver.try_recv().ok()).collect::<Vec<_>>();
        assert!(
            !first_events.is_empty(),
            "failing event still forwards progress"
        );
        let mut decoded_later = false;
        forwarder
            .on_event(
                &event,
                |_| {
                    decoded_later = true;
                    Err("later failure")
                },
                Some(sender.clone()),
            )
            .await;
        assert!(decoded_later);
        assert_eq!(forwarder.error, Some("first failure"));
        assert!(receiver.try_recv().is_err());
        drop(receiver);
        let mut fresh = SseProgressForwarder::<&str>::default();
        fresh.on_event(&event, |_| Ok(None), Some(sender)).await;
        assert!(fresh.error.is_none());
    }
}
/// OpenAI organization routing header for multi-organization API keys.
pub const OPENAI_ORGANIZATION_HEADER: &str = "OpenAI-Organization";
/// OpenAI project routing header for project-scoped API accounting.
pub const OPENAI_PROJECT_HEADER: &str = "OpenAI-Project";
/// ChatGPT account selection header required by ChatGPT-backed requests.
pub const CHATGPT_ACCOUNT_ID_HEADER: &str = "ChatGPT-Account-ID";
/// ChatGPT Responses cache-affinity header.
pub const CHATGPT_SESSION_ID_HEADER: &str = "session-id";
/// ChatGPT Responses logical-turn routing header.
pub const CHATGPT_TURN_STATE_HEADER: &str = "x-codex-turn-state";

/// Opaque ChatGPT routing token retained only for one logical turn.
#[derive(Debug, Clone)]
struct ChatGptTurnState {
    turn_id: String,
    account_id: String,
    token: String,
}

/// Shared, runtime-owned ChatGPT routing state for one active logical turn.
///
/// The contents stay opaque and are never serialized into prompts or durable
/// transcript history. Reconstructed provider workers share this handle only
/// while the runtime retains the owning turn.
#[derive(Debug, Clone, Default)]
pub struct OpenAiChatGptTurnState(Arc<Mutex<Option<ChatGptTurnState>>>);

/// One bounded diagnostic-only Responses baseline scoped to a prompt lineage.
#[derive(Debug, Clone)]
struct OpenAiCacheComparisonState {
    response_id: String,
    request_generation: u64,
}

/// Maximum independently scoped cache-comparison baselines retained per conversation.
const OPENAI_CACHE_COMPARISON_BASELINE_LIMIT: usize = 16;

/// One scoped comparison-baseline lookup key.
type OpenAiCacheComparisonKey = (String, String, String);

/// Bounded comparison baselines retained for one conversation.
type OpenAiCacheComparisonStates = BTreeMap<OpenAiCacheComparisonKey, OpenAiCacheComparisonState>;

/// Shared bounded Responses baselines keyed by lineage, model, and account-routed namespace.
#[derive(Debug, Clone)]
pub struct OpenAiCacheComparisonLineage {
    states: Arc<Mutex<OpenAiCacheComparisonStates>>,
    next_request_generation: Arc<AtomicU64>,
}

impl Default for OpenAiCacheComparisonLineage {
    fn default() -> Self {
        Self {
            states: Arc::new(Mutex::new(BTreeMap::new())),
            next_request_generation: Arc::new(AtomicU64::new(1)),
        }
    }
}

/// Returns the latest direct-Responses baseline only for the same configured
/// model, durable prompt-cache lineage, and account-routed namespace.
fn openai_cache_comparison_response_id(
    state: &OpenAiCacheComparisonLineage,
    request: &ModelRequest,
    cache_namespace: Option<&str>,
) -> Option<String> {
    let lineage_id = request.prompt_cache_lineage_id.as_deref()?;
    let cache_namespace = cache_namespace?;
    state
        .states
        .lock()
        .ok()?
        .get(&(
            lineage_id.to_string(),
            request.model.clone(),
            cache_namespace.to_string(),
        ))
        .map(|baseline| baseline.response_id.clone())
}

/// Reserves an ordering fence for one direct-Responses comparison baseline.
fn reserve_openai_cache_comparison_generation(
    state: &OpenAiCacheComparisonLineage,
    cache_namespace: Option<&str>,
) -> Option<u64> {
    cache_namespace.map(|_| {
        state
            .next_request_generation
            .fetch_add(1, Ordering::Relaxed)
            .max(1)
    })
}

/// Returns a direct-Responses comparison namespace only when an explicit
/// non-secret organization routing identity prevents cross-account reuse.
fn openai_cache_comparison_namespace<T>(provider: &OpenAiResponsesProvider<T>) -> Option<String> {
    if provider
        .extra_headers
        .keys()
        .any(|name| name.eq_ignore_ascii_case(CHATGPT_ACCOUNT_ID_HEADER))
        || !provider
            .extra_headers
            .keys()
            .any(|name| name.eq_ignore_ascii_case(OPENAI_ORGANIZATION_HEADER))
    {
        return None;
    }
    Some(provider_cache_namespace_with_headers(
        provider.provider_id(),
        &provider.endpoint,
        &provider.extra_headers,
    ))
}

/// Derives one opaque, account-isolated ChatGPT Responses session affinity id.
fn chatgpt_responses_session_id(
    body: &serde_json::Value,
    extra_headers: &BTreeMap<String, String>,
) -> Result<String> {
    let prompt_cache_key = body
        .get("prompt_cache_key")
        .and_then(serde_json::Value::as_str)
        .ok_or_else(|| {
            MezError::invalid_state("ChatGPT Responses request is missing prompt cache identity")
        })?;
    let account_id = extra_headers
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case(CHATGPT_ACCOUNT_ID_HEADER))
        .map(|(_, value)| value.as_str())
        .ok_or_else(|| {
            MezError::invalid_state("ChatGPT Responses request is missing account identity")
        })?;
    let digest = Sha256::digest(
        format!("chatgpt-responses-session\0{account_id}\0{prompt_cache_key}").as_bytes(),
    );
    let digest_hex = digest
        .iter()
        .take(16)
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    Ok(format!("mez-{digest_hex}"))
}

/// Defines the Model Provider behavior contract for this subsystem.
///
/// Implementors provide the concrete I/O or state transition boundary
/// consumed by higher-level orchestration code.
#[cfg(test)]
pub trait ModelProvider {
    /// Runs the provider id operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    fn provider_id(&self) -> &str;

    /// Returns the wire API selected by this concrete provider or test fixture.
    ///
    /// Synthetic provider ids are allowlisted so an unknown fixture cannot
    /// silently acquire provider-native continuity compatibility.
    fn api_compatibility(&self) -> mez_agent::ProviderApiCompatibility {
        match self.provider_id() {
            "echo" | "batch" | "runtime-echo" | "runtime-fail" | "runtime-raw-fail"
            | "runtime-batch" => mez_agent::ProviderApiCompatibility::OpenAiResponses,
            provider => mez_agent::ProviderApiCompatibility::default_for_kind(provider)
                .unwrap_or_else(|| panic!("test provider `{provider}` has no explicit API")),
        }
    }

    /// Runs the send request operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    fn send_request(&self, request: &ModelRequest) -> Result<ModelResponse>;

    /// Runs the list models operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    fn list_models(&self) -> Result<ProviderModelCatalog> {
        Err(MezError::invalid_state(format!(
            "provider `{}` does not expose a model catalog",
            self.provider_id()
        )))
    }
}

/// Defines the Async Model Provider behavior contract for this subsystem.
///
/// Implementors provide the concrete I/O or state transition boundary
/// consumed by higher-level orchestration code.
pub trait AsyncModelProvider: Send + Sync {
    /// Runs the provider id operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    fn provider_id(&self) -> &str;

    /// Returns the wire API selected by this concrete provider adapter.
    fn api_compatibility(&self) -> mez_agent::ProviderApiCompatibility;

    /// Returns a non-secret identity for the provider's cache-routing namespace.
    fn cache_namespace(&self) -> String {
        self.provider_id().to_string()
    }

    /// Builds provider-native prompt-cache diagnostics for one concrete send.
    fn prompt_cache_diagnostics(
        &self,
        _request: &ModelRequest,
    ) -> Result<Option<mez_agent::OpenAiPromptCacheDiagnostics>> {
        Ok(None)
    }

    /// Applies provider-specific cache-prefix invariants before one send.
    fn prepare_request_prefix_extension(
        &self,
        _request: &mut ModelRequest,
        _previous: Option<&ModelRequest>,
    ) -> Result<()> {
        Ok(())
    }
    /// Runs the send request async operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    fn send_request_async<'a>(
        &'a self,
        request: &'a ModelRequest,
    ) -> Pin<Box<dyn Future<Output = Result<ModelResponse>> + Send + 'a>>;

    /// Select an internal logical operation before its retries change the
    /// request interaction kind. Plain providers need no observation behavior;
    /// observed adapters retain the exact code-owned purpose for every send.
    fn send_request_async_for_purpose<'a>(
        &'a self,
        request: &'a ModelRequest,
        _purpose: ProviderRequestPurpose,
    ) -> Pin<Box<dyn Future<Output = Result<ModelResponse>> + Send + 'a>> {
        self.send_request_async(request)
    }

    /// Sends one request while reporting ordered visible streaming say events.
    fn send_request_async_with_progress<'a>(
        &'a self,
        request: &'a ModelRequest,
        _progress: Option<tokio::sync::mpsc::Sender<mez_agent::StreamingSayEvent>>,
    ) -> Pin<Box<dyn Future<Output = Result<ModelResponse>> + Send + 'a>> {
        self.send_request_async(request)
    }

    /// Sends one logical request while observing each concrete wire attempt.
    fn send_request_async_with_progress_and_observation<'a>(
        &'a self,
        request: &'a ModelRequest,
        progress: Option<tokio::sync::mpsc::Sender<mez_agent::StreamingSayEvent>>,
        observation: Option<ProviderWireObservationContext<'a>>,
    ) -> Pin<Box<dyn Future<Output = Result<ModelResponse>> + Send + 'a>> {
        Box::pin(async move {
            let result = self
                .send_request_async_with_progress(request, progress)
                .await;
            if let Some(observation) = observation.as_ref() {
                observation.observe(request, 1, None, &result).await;
            }
            result
        })
    }

    /// Runs the list models async operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    fn list_models_async<'a>(
        &'a self,
    ) -> Pin<Box<dyn Future<Output = Result<ProviderModelCatalog>> + Send + 'a>> {
        Box::pin(async move {
            Err(MezError::invalid_state(format!(
                "provider `{}` does not expose a model catalog",
                self.provider_id()
            )))
        })
    }
}

impl<P: AsyncModelProvider> AsyncModelProvider for ObservedAsyncModelProvider<'_, P> {
    fn provider_id(&self) -> &str {
        self.provider.provider_id()
    }

    fn api_compatibility(&self) -> mez_agent::ProviderApiCompatibility {
        self.provider.api_compatibility()
    }

    fn cache_namespace(&self) -> String {
        self.provider.cache_namespace()
    }

    fn prompt_cache_diagnostics(
        &self,
        request: &ModelRequest,
    ) -> Result<Option<mez_agent::OpenAiPromptCacheDiagnostics>> {
        self.provider.prompt_cache_diagnostics(request)
    }

    fn prepare_request_prefix_extension(
        &self,
        request: &mut ModelRequest,
        previous: Option<&ModelRequest>,
    ) -> Result<()> {
        self.provider
            .prepare_request_prefix_extension(request, previous)
    }

    fn send_request_async<'a>(
        &'a self,
        request: &'a ModelRequest,
    ) -> Pin<Box<dyn Future<Output = Result<ModelResponse>> + Send + 'a>> {
        self.send_request_async_with_progress(request, None)
    }

    fn send_request_async_for_purpose<'a>(
        &'a self,
        request: &'a ModelRequest,
        purpose: ProviderRequestPurpose,
    ) -> Pin<Box<dyn Future<Output = Result<ModelResponse>> + Send + 'a>> {
        Box::pin(async move {
            ObservedAsyncModelProvider::new(self.provider, self.observer, purpose)
                .send_request_async(request)
                .await
        })
    }

    fn send_request_async_with_progress<'a>(
        &'a self,
        request: &'a ModelRequest,
        progress: Option<tokio::sync::mpsc::Sender<mez_agent::StreamingSayEvent>>,
    ) -> Pin<Box<dyn Future<Output = Result<ModelResponse>> + Send + 'a>> {
        if self.observer.required_delivery_failed() {
            return Box::pin(async {
                Err(MezError::invalid_state(
                    "provider observation acknowledgment unavailable",
                ))
            });
        }
        let observation = ProviderWireObservationContext::new(
            self.observer,
            self.purpose,
            self.provider.cache_namespace(),
            self.provider.prompt_cache_diagnostics(request),
        );
        let call = self
            .provider
            .send_request_async_with_progress_and_observation(request, progress, Some(observation));
        Box::pin(async move {
            // Construction is not admission: the consumer may close before
            // this future's first poll. Do not poll provider I/O in that case.
            if self.observer.required_delivery_failed() {
                return Err(MezError::invalid_state(
                    "provider observation acknowledgment unavailable",
                ));
            }
            let result = call.await;
            if self.observer.required_delivery_failed() {
                return match result {
                    // Receipt delivery is secondary to an original provider
                    // failure. Preserve its typed cause and incurred expense.
                    Err(error) => Err(error),
                    Ok(response) => Err(MezError::invalid_state(
                        "provider observation acknowledgment unavailable",
                    )
                    .with_provider_incurred_usage(response.usage)),
                };
            }
            result
        })
    }
}

/// Carries Open Ai Responses Provider state for this subsystem.
///
/// The type keeps related data explicit so callers can inspect and move
/// structured runtime state without parsing display text.
#[derive(Debug, Clone)]
pub struct OpenAiResponsesProvider<T> {
    /// Stores the configured provider id value for this data structure.
    ///
    /// The field is part of the structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub(super) provider_id: String,
    /// Stores the optional bearer credential for this data structure.
    ///
    /// The field is part of the structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub(super) api_key: Option<SecretString>,
    /// Stores the endpoint value for this data structure.
    ///
    /// The field is part of structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub(super) endpoint: String,
    /// Stores the extra headers value for this data structure.
    ///
    /// The field is part of the structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub(super) extra_headers: BTreeMap<String, String>,
    /// Stores the stream value for this data structure.
    ///
    /// The field is part of structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub(super) stream: bool,
    /// Stores the timeout ms value for this data structure.
    ///
    /// The field is part of the structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub(super) timeout_ms: u64,
    /// Stores the current ChatGPT logical-turn routing state.
    ///
    /// The runtime shares this opaque handle across providers reconstructed
    /// for continuations of the same logical turn.
    chatgpt_turn_state: OpenAiChatGptTurnState,
    /// Stores the latest same-lineage direct-Responses baseline for diagnostics.
    cache_comparison_lineage: OpenAiCacheComparisonLineage,
    /// Stores the transport value for this data structure.
    ///
    /// The field is part of structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub(super) transport: T,
}

impl<T> OpenAiResponsesProvider<T> {
    /// Reports whether this Responses provider emits server-sent events.
    pub fn streams_responses(&self) -> bool {
        self.stream
    }

    /// Runs the new operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    #[cfg(test)]
    pub fn new(api_key: impl Into<String>, transport: T) -> Result<Self> {
        let api_key = SecretString::from(api_key.into());
        Self::new_secret(api_key, transport)
    }

    /// Runs the new secret operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    #[cfg(test)]
    pub fn new_secret(api_key: SecretString, transport: T) -> Result<Self> {
        Self::with_endpoint(
            api_key,
            OPENAI_RESPONSES_ENDPOINT,
            DEFAULT_PROVIDER_TIMEOUT_MS,
            transport,
        )
    }

    /// Creates a provider that uses a ChatGPT OAuth access token.
    ///
    /// The account id is sent as a provider header and must come from non-secret
    /// auth metadata parsed during browser or device-code login.
    #[cfg(test)]
    #[allow(
        dead_code,
        reason = "test-only adapter retained for focused boundary coverage"
    )]
    pub fn new_chatgpt_secret(
        access_token: SecretString,
        account_id: impl Into<String>,
        transport: T,
    ) -> Result<Self> {
        let account_id = account_id.into();
        let mut extra_headers = BTreeMap::new();
        extra_headers.insert(CHATGPT_ACCOUNT_ID_HEADER.to_string(), account_id);
        Self::with_endpoint_headers_and_stream(
            access_token,
            CHATGPT_RESPONSES_ENDPOINT,
            DEFAULT_PROVIDER_TIMEOUT_MS,
            extra_headers,
            true,
            transport,
        )
    }

    /// Runs the with endpoint operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    #[cfg(test)]
    pub fn with_endpoint(
        api_key: impl Into<SecretString>,
        endpoint: impl Into<String>,
        timeout_ms: u64,
        transport: T,
    ) -> Result<Self> {
        Self::with_endpoint_and_headers(api_key, endpoint, timeout_ms, BTreeMap::new(), transport)
    }

    /// Creates a provider with an explicit endpoint and additional headers.
    ///
    /// Additional headers are intended for provider-owned auth routing metadata,
    /// such as the ChatGPT account id. When present, the bearer credential
    /// remains stored in the dedicated `Authorization` header.
    pub fn with_endpoint_and_headers(
        api_key: impl Into<SecretString>,
        endpoint: impl Into<String>,
        timeout_ms: u64,
        extra_headers: BTreeMap<String, String>,
        transport: T,
    ) -> Result<Self> {
        Self::with_endpoint_headers_and_stream(
            api_key,
            endpoint,
            timeout_ms,
            extra_headers,
            false,
            transport,
        )
    }

    /// Creates a provider with an explicit endpoint, extra headers, and stream mode.
    ///
    /// Direct API-key providers default to unary JSON responses. ChatGPT-backed
    /// providers require streaming, but the adapter still normalizes the final
    /// completed stream into one `ModelResponse`.
    pub fn with_endpoint_headers_and_stream(
        api_key: impl Into<SecretString>,
        endpoint: impl Into<String>,
        timeout_ms: u64,
        extra_headers: BTreeMap<String, String>,
        stream: bool,
        transport: T,
    ) -> Result<Self> {
        Self::with_optional_endpoint_headers_and_stream(
            Some(api_key.into()),
            endpoint,
            timeout_ms,
            extra_headers,
            stream,
            transport,
        )
    }

    /// Creates a provider with no bearer credential for compatible local APIs.
    pub fn without_auth(
        endpoint: impl Into<String>,
        timeout_ms: u64,
        extra_headers: BTreeMap<String, String>,
        stream: bool,
        transport: T,
    ) -> Result<Self> {
        Self::with_optional_endpoint_headers_and_stream(
            None,
            endpoint,
            timeout_ms,
            extra_headers,
            stream,
            transport,
        )
    }

    /// Creates a provider with optional bearer authentication.
    pub fn with_optional_endpoint_headers_and_stream(
        api_key: Option<SecretString>,
        endpoint: impl Into<String>,
        timeout_ms: u64,
        extra_headers: BTreeMap<String, String>,
        stream: bool,
        transport: T,
    ) -> Result<Self> {
        let endpoint = endpoint.into();
        if let Some(api_key) = api_key.as_ref() {
            validate_non_empty("OpenAI provider bearer credential", api_key.expose_secret())?;
        }
        validate_non_empty("OpenAI Responses endpoint", &endpoint)?;
        for (name, value) in &extra_headers {
            validate_non_empty("OpenAI provider extra header name", name)?;
            validate_non_empty("OpenAI provider extra header value", value)?;
        }
        if timeout_ms == 0 {
            return Err(MezError::invalid_args(
                "OpenAI provider timeout must be greater than zero",
            ));
        }
        Ok(Self {
            provider_id: "openai".to_string(),
            api_key,
            endpoint,
            extra_headers,
            stream,
            timeout_ms,
            chatgpt_turn_state: OpenAiChatGptTurnState::default(),
            cache_comparison_lineage: OpenAiCacheComparisonLineage::default(),
            transport,
        })
    }

    /// Replaces the opaque runtime-owned state shared by one logical turn.
    pub fn with_chatgpt_turn_state(mut self, state: OpenAiChatGptTurnState) -> Self {
        self.chatgpt_turn_state = state;
        self
    }

    /// Replaces the private diagnostic baseline state shared across provider
    /// workers reconstructed for one logical turn.
    pub fn with_cache_comparison_lineage(mut self, state: OpenAiCacheComparisonLineage) -> Self {
        self.cache_comparison_lineage = state;
        self
    }

    /// Records one successful direct-Responses baseline for a later
    /// diagnostic-only comparison in the same model and prompt lineage.
    fn record_openai_cache_comparison_baseline(
        &self,
        request: &ModelRequest,
        response: &mez_agent::ProviderHttpResponse,
        request_generation: Option<u64>,
    ) {
        let Some(cache_namespace) = openai_cache_comparison_namespace(self) else {
            return;
        };
        let response_id = openai_response_id(response);
        let Some(lineage_id) = request.prompt_cache_lineage_id.clone() else {
            return;
        };
        let Some(response_id) = response_id else {
            return;
        };
        let Some(request_generation) = request_generation else {
            return;
        };
        let key = (lineage_id, request.model.clone(), cache_namespace);
        if let Ok(mut states) = self.cache_comparison_lineage.states.lock()
            && states
                .get(&key)
                .is_none_or(|current| current.request_generation <= request_generation)
        {
            states.insert(
                key,
                OpenAiCacheComparisonState {
                    response_id,
                    request_generation,
                },
            );
            while states.len() > OPENAI_CACHE_COMPARISON_BASELINE_LIMIT {
                let _ = states.pop_first();
            }
        }
    }

    /// Builds request headers, replaying only the current ChatGPT turn token.
    fn headers_for_request(&self, request: &ModelRequest) -> BTreeMap<String, String> {
        let mut headers = self.extra_headers.clone();
        let is_chatgpt = headers
            .keys()
            .any(|name| name.eq_ignore_ascii_case(CHATGPT_ACCOUNT_ID_HEADER));
        if !is_chatgpt {
            return headers;
        }

        headers.retain(|name, _| !name.eq_ignore_ascii_case(CHATGPT_TURN_STATE_HEADER));
        if request.interaction_kind == mez_agent::ModelInteractionKind::SafetyCheckpoint {
            return headers;
        }
        let account_id = headers
            .iter()
            .find(|(name, _)| name.eq_ignore_ascii_case(CHATGPT_ACCOUNT_ID_HEADER))
            .map(|(_, value)| value.as_str());
        let mut state = self.chatgpt_turn_state.0.lock().unwrap();
        match state.as_ref() {
            Some(current)
                if current.turn_id == request.turn_id
                    && account_id == Some(current.account_id.as_str()) =>
            {
                headers.insert(CHATGPT_TURN_STATE_HEADER.to_string(), current.token.clone());
            }
            Some(_) => *state = None,
            None => {}
        }
        headers
    }

    /// Captures the first non-empty ChatGPT turn token for its owning turn.
    fn capture_chatgpt_turn_state(
        &self,
        request: &ModelRequest,
        response_headers: &BTreeMap<String, String>,
    ) {
        if request.interaction_kind == mez_agent::ModelInteractionKind::SafetyCheckpoint {
            return;
        }
        if !self
            .extra_headers
            .keys()
            .any(|name| name.eq_ignore_ascii_case(CHATGPT_ACCOUNT_ID_HEADER))
        {
            return;
        }
        let Some(token) = response_headers
            .iter()
            .find(|(name, _)| name.eq_ignore_ascii_case(CHATGPT_TURN_STATE_HEADER))
            .map(|(_, value)| value.trim())
            .filter(|value| !value.is_empty())
        else {
            return;
        };
        let Some(account_id) = self
            .extra_headers
            .iter()
            .find(|(name, _)| name.eq_ignore_ascii_case(CHATGPT_ACCOUNT_ID_HEADER))
            .map(|(_, value)| value.as_str())
        else {
            return;
        };
        let mut state = self.chatgpt_turn_state.0.lock().unwrap();
        if state.is_none() {
            *state = Some(ChatGptTurnState {
                turn_id: request.turn_id.clone(),
                account_id: account_id.to_string(),
                token: token.to_string(),
            });
        }
    }

    /// Returns the configured provider id guarded by this provider instance.
    pub fn provider_id(&self) -> &str {
        &self.provider_id
    }

    /// Overrides the runtime provider identity accepted by request guards.
    pub fn with_provider_id(mut self, provider_id: impl Into<String>) -> Result<Self> {
        let provider_id = provider_id.into();
        validate_non_empty("provider id", &provider_id)?;
        self.provider_id = provider_id;
        Ok(self)
    }
}

/// Runs the openai provider from auth store with transport operation for this subsystem.
///
/// The function keeps parsing, state changes, and error propagation in
/// the owning module so callers receive typed results instead of relying
/// on duplicated control-flow logic.
#[cfg(test)]
pub fn openai_provider_from_auth_store_with_transport<T>(
    auth_store: &dyn ProviderCredentialSource<Error = MezError, Credential = SecretString>,
    transport: T,
) -> Result<OpenAiResponsesProvider<T>> {
    openai_provider_from_auth_store_with_options(
        auth_store,
        None,
        DEFAULT_PROVIDER_TIMEOUT_MS,
        transport,
    )
}

/// Builds an OpenAI provider from persisted auth metadata and credentials.
///
/// API-key credentials use the direct OpenAI Responses endpoint derived from
/// the configured provider base URL. ChatGPT browser/device credentials use the
/// ChatGPT backend and carry the persisted ChatGPT account id header.
#[cfg(test)]
pub fn openai_provider_from_auth_store_with_options<T>(
    auth_store: &dyn ProviderCredentialSource<Error = MezError, Credential = SecretString>,
    base_url_override: Option<&str>,
    timeout_ms: u64,
    transport: T,
) -> Result<OpenAiResponsesProvider<T>> {
    openai_provider_from_auth_store_with_provider_options(
        auth_store,
        base_url_override,
        &BTreeMap::new(),
        timeout_ms,
        transport,
    )
}

/// Alias for the shared Chat Completions provider when used for DeepSeek.
pub type DeepSeekChatCompletionsProvider<T> =
    ChatCompletionsProvider<T, DeepSeekChatCompletionsDialect>;
/// Alias for the shared transport shell when used for Anthropic Messages.
pub type AnthropicMessagesProvider<T> = ChatCompletionsProvider<T, AnthropicMessagesDialect>;
/// Alias for the shared Chat Completions provider when used for named
/// OpenAI-compatible backends.
pub type OpenAiCompatibleChatCompletionsProvider<T> =
    ChatCompletionsProvider<T, OpenAiChatCompletionsDialect>;

/// Builds an OpenAI provider from auth metadata plus non-secret provider options.
///
/// Direct API-key requests use the documented OpenAI REST endpoints and may
/// include documented organization/project routing headers from provider
/// options. Browser/device credentials continue to target the ChatGPT backend
/// and do not expose the OpenAI-compatible model catalog.
#[cfg(test)]
pub fn openai_provider_from_auth_store_with_provider_options<T>(
    auth_store: &dyn ProviderCredentialSource<Error = MezError, Credential = SecretString>,
    base_url_override: Option<&str>,
    provider_options: &BTreeMap<String, String>,
    timeout_ms: u64,
    transport: T,
) -> Result<OpenAiResponsesProvider<T>> {
    openai_responses_provider_from_auth_store_with_provider_options(
        auth_store,
        "openai",
        base_url_override,
        provider_options,
        timeout_ms,
        transport,
    )
}

/// Builds an OpenAI Responses-compatible provider from auth metadata.
///
/// The configured provider name scopes credentials and request guards, while
/// the compatibility layer reuses the OpenAI Responses wire implementation.
pub fn openai_responses_provider_from_auth_store_with_provider_options<T>(
    auth_store: &dyn ProviderCredentialSource<Error = MezError, Credential = SecretString>,
    provider_name: &str,
    base_url_override: Option<&str>,
    provider_options: &BTreeMap<String, String>,
    timeout_ms: u64,
    transport: T,
) -> Result<OpenAiResponsesProvider<T>> {
    let endpoint = base_url_override
        .filter(|endpoint| !endpoint.trim().is_empty())
        .map(openai_responses_endpoint_for_base_url)
        .transpose()?
        .unwrap_or_else(|| OPENAI_RESPONSES_ENDPOINT.to_string());
    let Some(metadata) = auth_store.provider_auth_metadata(provider_name)? else {
        return OpenAiResponsesProvider::without_auth(
            endpoint,
            timeout_ms,
            BTreeMap::new(),
            false,
            transport,
        )
        .and_then(|provider| provider.with_provider_id(provider_name));
    };
    match metadata.credential_kind {
        ProviderCredentialKind::ApiKey => {
            let credential = auth_store.provider_credential(provider_name)?;
            OpenAiResponsesProvider::with_endpoint_and_headers(
                credential,
                endpoint,
                timeout_ms,
                openai_direct_api_extra_headers(&metadata, provider_options),
                transport,
            )
            .and_then(|provider| provider.with_provider_id(provider_name))
        }
        ProviderCredentialKind::ChatGpt => {
            let credential = auth_store.provider_credential(provider_name)?;
            let account_id = metadata.account_id.ok_or_else(|| {
                MezError::invalid_state(
                    "OpenAI ChatGPT login is missing a ChatGPT account id; run `mez auth login` again",
                )
            })?;
            let endpoint = base_url_override
                .filter(|endpoint| !endpoint.trim().is_empty())
                .unwrap_or(CHATGPT_RESPONSES_ENDPOINT);
            let mut extra_headers = BTreeMap::new();
            extra_headers.insert(CHATGPT_ACCOUNT_ID_HEADER.to_string(), account_id);
            OpenAiResponsesProvider::with_endpoint_headers_and_stream(
                credential,
                endpoint,
                timeout_ms,
                extra_headers,
                true,
                transport,
            )
            .and_then(|provider| provider.with_provider_id(provider_name))
        }
    }
}

/// Builds a DeepSeek Chat Completions provider from auth metadata.
///
/// DeepSeek only supports direct API-key authentication. Endpoint overrides
/// are expanded to the provider's documented Chat Completions endpoint.
#[cfg(test)]
#[allow(
    dead_code,
    reason = "test-only adapter retained for focused boundary coverage"
)]
pub fn deepseek_provider_from_auth_store_with_provider_options<T>(
    auth_store: &dyn ProviderCredentialSource<Error = MezError, Credential = SecretString>,
    base_url_override: Option<&str>,
    timeout_ms: u64,
    transport: T,
) -> Result<DeepSeekChatCompletionsProvider<T>> {
    deepseek_chat_completions_provider_from_auth_store_with_provider_options(
        auth_store,
        "deepseek",
        base_url_override,
        timeout_ms,
        transport,
    )
}

/// Builds a DeepSeek Chat Completions-compatible provider from auth metadata.
///
/// The configured provider name scopes credentials and request guards, while
/// the compatibility layer reuses the DeepSeek Chat Completions wire dialect.
pub fn deepseek_chat_completions_provider_from_auth_store_with_provider_options<T>(
    auth_store: &dyn ProviderCredentialSource<Error = MezError, Credential = SecretString>,
    provider_name: &str,
    base_url_override: Option<&str>,
    timeout_ms: u64,
    transport: T,
) -> Result<DeepSeekChatCompletionsProvider<T>> {
    let mut provider = if auth_store.provider_auth_metadata(provider_name)?.is_some() {
        let credential = auth_store.provider_credential(provider_name)?;
        DeepSeekChatCompletionsProvider::new(credential, transport)?
    } else {
        DeepSeekChatCompletionsProvider::without_auth(transport)?
    }
    .with_provider_id(provider_name)?;
    if let Some(base_url) = base_url_override.filter(|e| !e.trim().is_empty()) {
        let endpoint = provider.chat_endpoint_for_base_url(base_url)?;
        provider = provider.with_endpoint(endpoint);
    }
    provider = provider.with_timeout(timeout_ms);
    Ok(provider)
}

/// Builds an Anthropic Messages provider from auth metadata.
///
/// Anthropic only supports direct API-key authentication in Mez. The configured
/// provider name scopes credential lookup and request guards so multiple named
/// Claude providers can coexist without falling back to the literal
/// `anthropic` provider id.
pub fn anthropic_provider_from_auth_store_with_provider_options<T>(
    auth_store: &dyn ProviderCredentialSource<Error = MezError, Credential = SecretString>,
    provider_name: &str,
    base_url_override: Option<&str>,
    provider_options: &BTreeMap<String, String>,
    timeout_ms: u64,
    transport: T,
) -> Result<AnthropicMessagesProvider<T>> {
    let dialect = AnthropicMessagesDialect::from_provider_options(provider_options)?;
    let Some(metadata) = auth_store.provider_auth_metadata(provider_name)? else {
        return Err(MezError::invalid_state(format!(
            "Anthropic provider `{provider_name}` requires an authenticated API key"
        )));
    };
    if metadata.credential_kind != ProviderCredentialKind::ApiKey {
        return Err(MezError::invalid_state(format!(
            "Anthropic provider `{provider_name}` requires API-key credentials"
        )));
    }
    let credential = auth_store.provider_credential(provider_name)?;
    let mut provider = AnthropicMessagesProvider::with_optional_auth_and_dialect(
        Some(credential),
        transport,
        dialect,
    )?
    .with_provider_id(provider_name)?;
    if let Some(base_url) = base_url_override.filter(|e| !e.trim().is_empty()) {
        let endpoint = provider.chat_endpoint_for_base_url(base_url)?;
        provider = provider.with_endpoint(endpoint);
    }
    provider = provider.with_timeout(timeout_ms);
    Ok(provider)
}

/// Builds an OpenAI-compatible Chat Completions provider from auth metadata.
///
/// The provider is scoped by its configured provider name so multiple named
/// compatible backends can coexist while sharing the Chat Completions wire
/// contract. Endpoint overrides are expanded to `/chat/completions` using the
/// same compatibility rules as the DeepSeek adapter.
#[cfg(test)]
pub fn openai_compatible_provider_from_auth_store_with_provider_options<T>(
    auth_store: &dyn ProviderCredentialSource<Error = MezError, Credential = SecretString>,
    provider_name: &str,
    base_url_override: Option<&str>,
    provider_options: &BTreeMap<String, String>,
    timeout_ms: u64,
    transport: T,
) -> Result<OpenAiCompatibleChatCompletionsProvider<T>> {
    openai_compatible_provider_from_auth_store_with_provider_options_and_brand(
        auth_store,
        provider_name,
        provider_name == "openai",
        base_url_override,
        provider_options,
        timeout_ms,
        transport,
    )
}

/// Builds an OpenAI-compatible Chat Completions provider with explicit brand policy.
///
/// The configured provider id continues to scope credentials and request guards.
/// `direct_openai` selects direct OpenAI REST routing for providers whose brand
/// is OpenAI even when their configured id is not the built-in `openai` id.
pub fn openai_compatible_provider_from_auth_store_with_provider_options_and_brand<T>(
    auth_store: &dyn ProviderCredentialSource<Error = MezError, Credential = SecretString>,
    provider_name: &str,
    direct_openai: bool,
    base_url_override: Option<&str>,
    provider_options: &BTreeMap<String, String>,
    timeout_ms: u64,
    transport: T,
) -> Result<OpenAiCompatibleChatCompletionsProvider<T>> {
    let mut effective_options = provider_options.clone();
    if direct_openai && !effective_options.contains_key("output_token_field") {
        effective_options.insert(
            "output_token_field".to_string(),
            "max_completion_tokens".to_string(),
        );
    }
    let dialect = OpenAiChatCompletionsDialect::from_provider_options(&effective_options)?;
    let metadata = auth_store.provider_auth_metadata(provider_name)?;
    let api_key = match metadata.as_ref().map(|metadata| metadata.credential_kind) {
        None if direct_openai => {
            return Err(MezError::invalid_state(
                "direct OpenAI Chat Completions requires authenticated API-key credentials",
            ));
        }
        Some(ProviderCredentialKind::ChatGpt) if direct_openai => {
            return Err(MezError::invalid_state(
                "direct OpenAI Chat Completions requires API-key credentials; ChatGPT browser credentials are only supported by the Responses backend",
            ));
        }
        Some(_) => Some(auth_store.provider_credential(provider_name)?),
        None => None,
    };
    let mut provider = OpenAiCompatibleChatCompletionsProvider::with_optional_auth_and_dialect(
        api_key, transport, dialect,
    )?
    .with_provider_id(provider_name)?;
    if let Some(base_url) = base_url_override.filter(|e| !e.trim().is_empty()) {
        let endpoint = provider.chat_endpoint_for_base_url(base_url)?;
        provider = provider.with_endpoint(endpoint);
    } else if direct_openai {
        provider = provider.with_endpoint(OPENAI_CHAT_COMPLETIONS_ENDPOINT);
    }
    if direct_openai
        && let Some(metadata) = metadata.as_ref()
        && metadata.credential_kind == ProviderCredentialKind::ApiKey
    {
        provider = provider
            .with_extra_headers(openai_direct_api_extra_headers(metadata, provider_options))?;
    }
    provider = provider.with_timeout(timeout_ms);
    Ok(provider)
}

/// Builds documented OpenAI REST routing headers for direct API-key requests.
fn openai_direct_api_extra_headers(
    metadata: &ProviderAuthMetadata,
    provider_options: &BTreeMap<String, String>,
) -> BTreeMap<String, String> {
    let mut headers = BTreeMap::new();
    let organization_id = openai_provider_option(
        provider_options,
        &[
            "organization_id",
            "organization",
            "openai_organization_id",
            "openai_organization",
        ],
    )
    .or_else(|| metadata.organization_id.clone());
    if let Some(organization_id) = organization_id {
        headers.insert(OPENAI_ORGANIZATION_HEADER.to_string(), organization_id);
    }
    if let Some(project_id) = openai_provider_option(
        provider_options,
        &[
            "project_id",
            "project",
            "openai_project_id",
            "openai_project",
        ],
    ) {
        headers.insert(OPENAI_PROJECT_HEADER.to_string(), project_id);
    }
    headers
}

/// Returns a non-empty provider option value from the first supported key.
fn openai_provider_option(
    provider_options: &BTreeMap<String, String>,
    keys: &[&str],
) -> Option<String> {
    keys.iter()
        .find_map(|key| provider_options.get(*key))
        .map(|value| value.trim())
        .filter(|value| !value.is_empty())
        .map(str::to_string)
}

#[cfg(test)]
impl<T: ProviderHttpTransport> ModelProvider for OpenAiResponsesProvider<T> {
    /// Runs the provider id operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    fn provider_id(&self) -> &str {
        self.provider_id()
    }

    fn api_compatibility(&self) -> mez_agent::ProviderApiCompatibility {
        mez_agent::ProviderApiCompatibility::OpenAiResponses
    }

    /// Runs the list models operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    fn list_models(&self) -> Result<ProviderModelCatalog> {
        let http_request = build_openai_models_http_request_with_headers(
            self.api_key.as_ref().map(|api_key| api_key.expose_secret()),
            &self.endpoint,
            &self.extra_headers,
            self.timeout_ms,
        )?;
        let response = self.transport.send(&http_request)?;
        if !(200..300).contains(&response.status_code) {
            return Err(MezError::invalid_state(format!(
                "OpenAI Models API returned status {}: {}",
                response.status_code,
                openai_provider_error_detail(&response.body)
            ))
            .with_provider_failure_json(
                openai_provider_failure_json_with_retry_headers(
                    Some(response.status_code),
                    &response.body,
                    &response.headers,
                ),
            ));
        }
        let models = parse_openai_models_http_body(&response.body)?;
        let reasoning_levels = provider_catalog_reasoning_levels(&models);
        let quota_usage = provider_quota_usage_from_headers(&response.headers);
        Ok(ProviderModelCatalog {
            provider: ModelProvider::provider_id(self).to_string(),
            source: "provider".to_string(),
            models,
            reasoning_levels,
            quota_usage,
        })
    }

    /// Runs the send request operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    fn send_request(&self, request: &ModelRequest) -> Result<ModelResponse> {
        if request.provider != ModelProvider::provider_id(self) {
            return Err(MezError::invalid_args(
                "OpenAI provider received a request for a different provider",
            ));
        }
        let request_headers = self.headers_for_request(request);
        let cache_namespace = openai_cache_comparison_namespace(self);
        let comparison_generation = reserve_openai_cache_comparison_generation(
            &self.cache_comparison_lineage,
            cache_namespace.as_deref(),
        );
        let comparison_response_id = openai_cache_comparison_response_id(
            &self.cache_comparison_lineage,
            request,
            cache_namespace.as_deref(),
        );
        let http_request = build_openai_responses_http_request_with_headers_and_cache_comparison(
            request,
            self.api_key.as_ref().map(|api_key| api_key.expose_secret()),
            &self.endpoint,
            &request_headers,
            self.stream,
            self.timeout_ms,
            comparison_response_id.as_deref(),
        )?;
        let response = self.transport.send(&http_request)?;
        if !(200..300).contains(&response.status_code) {
            return Err(MezError::invalid_state(format!(
                "OpenAI Responses API returned status {}: {}",
                response.status_code,
                openai_provider_error_detail(&response.body)
            ))
            .with_provider_failure_json(
                openai_provider_failure_json_with_retry_headers(
                    Some(response.status_code),
                    &response.body,
                    &response.headers,
                ),
            ));
        }
        self.capture_chatgpt_turn_state(request, &response.headers);
        let (model, raw_text, usage, provider_transcript_events) =
            parse_openai_responses_provider_body(
                &response.body,
                &request.model,
                self.stream && !openai_response_is_json(&response.headers),
            )?;
        let quota_usage = provider_quota_usage_from_headers(&response.headers);
        let action_batch = openai_action_batch_with_usage(&raw_text, request, usage)?;
        self.record_openai_cache_comparison_baseline(request, &response, comparison_generation);
        Ok(ModelResponse {
            provider: ModelProvider::provider_id(self).to_string(),
            model,
            raw_text,
            usage,
            latest_request_usage: None,
            quota_usage,
            action_batch,
            provider_transcript_events,
        })
    }
}

impl<T: AsyncProviderHttpTransport> OpenAiResponsesProvider<T> {
    /// Sends one already-constructed Responses request and normalizes its result.
    fn send_openai_responses_http_request_async<'a, 'request: 'a, 'observer: 'request>(
        &'a self,
        request: &'a ModelRequest,
        http_request: ProviderHttpRequest,
        progress: Option<tokio::sync::mpsc::Sender<mez_agent::StreamingSayEvent>>,
        mut usage_custody: Option<
            &'a mut stream_usage_custody::StreamUsageCustody<'request, 'observer>,
        >,
    ) -> Pin<Box<dyn Future<Output = Result<OpenAiResponsesCompleted>> + Send + 'a>> {
        Box::pin(async move {
            let cache_namespace = openai_cache_comparison_namespace(self);
            let comparison_generation = reserve_openai_cache_comparison_generation(
                &self.cache_comparison_lineage,
                cache_namespace.as_deref(),
            );
            let mut stream_decoder = OpenAiResponsesStreamDecoder::default();
            let mut forwarding = SseProgressForwarder::default();
            if let Some(custody) = usage_custody.as_ref() {
                custody.before_send().await?;
            }
            let transport_owner = usage_custody
                .as_ref()
                .map(|custody| custody.transport_owner())
                .transpose()?;
            let response = if self.stream {
                let mut on_event = |event| {
                    forwarding.on_event(
                        &event,
                        |event| {
                            let result = stream_decoder.push_event(event);
                            if let (Some(custody), Some(usage)) =
                                (usage_custody.as_mut(), stream_decoder.incurred_usage())
                            {
                                custody.update_reported_with_presence(
                                    usage,
                                    stream_decoder.incurred_usage_presence(),
                                );
                                if stream_decoder.terminal_usage_regressed() {
                                    custody
                                        .refuse_stream_usage(
                                            usage,
                                            stream_decoder.incurred_usage_presence(),
                                        )
                                        .map_err(|_| {
                                            mez_agent::ProviderResponseError::invalid_state(
                                                "original stream usage refusal unavailable",
                                            )
                                        })?;
                                }
                            }
                            result
                        },
                        progress.clone(),
                    )
                };
                transport_custody::WireTransport::new(
                    self.transport
                        .send_async_with_sse_events(&http_request, &mut on_event),
                    transport_owner,
                )
                .await
            } else {
                transport_custody::WireTransport::new(
                    self.transport.send_async(&http_request),
                    transport_owner,
                )
                .await
            };
            let response = response.map_err(|error| {
                stream_decoder.safety_stop_error().map_or_else(
                    || {
                        openai_error_with_incurred_usage(
                            error.into(),
                            stream_decoder.incurred_usage(),
                        )
                    },
                    MezError::from,
                )
            })?;
            // Only the terminal event's own report qualifies final dimensions.
            // HTTP refusal or interrupted transport conservatively retains a
            // prefix, never complete coverage inferred from stream progress.
            if !stream_decoder.terminal_usage_regressed()
                && (200..300).contains(&response.status_code)
                && let (Some(custody), Some(usage), Some(terminal)) = (
                    usage_custody.as_ref(),
                    stream_decoder.incurred_usage(),
                    stream_decoder.terminal_usage(),
                )
            {
                custody
                    .finalize_stream_usage(
                        usage,
                        stream_decoder.incurred_usage_presence(),
                        terminal,
                    )
                    .map_err(|error| error.with_provider_incurred_usage(usage))?;
            }
            // Unary JSON (including a JSON error returned to an SSE request)
            // carries its own source evidence before any output/status suffix.
            let body_usage = serde_json::from_str::<serde_json::Value>(&response.body)
                .ok()
                .and_then(|value| {
                    mez_agent::openai_response::reported_openai_usage(&value).map(|usage| {
                        (
                            usage,
                            mez_agent::openai_response::openai_responses_usage_presence(&value),
                            matches!(
                                value.get("status").and_then(|v| v.as_str()),
                                Some("completed" | "incomplete" | "failed" | "cancelled")
                            ),
                        )
                    })
                });
            if let Some((usage, presence, terminal)) = body_usage
                && let Some(custody) = usage_custody.as_mut()
            {
                custody.update_reported_with_presence(usage, presence);
                if terminal && (200..300).contains(&response.status_code) {
                    custody
                        .finalize_unary_usage(usage, presence)
                        .map_err(|error| error.with_provider_incurred_usage(usage))?;
                }
            }
            let incurred_usage = body_usage
                .map(|(usage, _, _)| usage)
                .or_else(|| stream_decoder.incurred_usage());
            let response_diagnostics = openai_response_diagnostics(&response);
            if let Some(error) = stream_decoder.safety_stop_error() {
                return Ok((Err(error.into()), response_diagnostics));
            }
            if !(200..300).contains(&response.status_code) {
                return Err(openai_error_with_incurred_usage(
                    MezError::invalid_state(format!(
                        "OpenAI Responses API returned status {}: {}",
                        response.status_code,
                        openai_provider_error_detail(&response.body)
                    ))
                    .with_provider_failure_json(
                        openai_provider_failure_json_with_retry_headers(
                            Some(response.status_code),
                            &response.body,
                            &response.headers,
                        ),
                    ),
                    incurred_usage,
                ));
            }
            self.capture_chatgpt_turn_state(request, &response.headers);
            let result = (|| -> Result<ModelResponse> {
                if let Some(error) = forwarding.error {
                    return Err(error.into());
                }
                let (model, raw_text, usage, provider_transcript_events) =
                    if self.stream && !openai_response_is_json(&response.headers) {
                        stream_decoder.finish(&request.model)?
                    } else {
                        parse_openai_responses_provider_body(&response.body, &request.model, false)?
                    };
                let quota_usage = provider_quota_usage_from_headers(&response.headers);
                let action_batch = openai_action_batch_with_usage(&raw_text, request, usage)?;
                Ok(ModelResponse {
                    provider: AsyncModelProvider::provider_id(self).to_string(),
                    model,
                    raw_text,
                    usage,
                    latest_request_usage: None,
                    quota_usage,
                    action_batch,
                    provider_transcript_events,
                })
            })()
            .map_err(|error| openai_error_with_incurred_usage(error, incurred_usage));
            if result.is_ok() {
                self.record_openai_cache_comparison_baseline(
                    request,
                    &response,
                    comparison_generation,
                );
            }
            Ok((result, response_diagnostics))
        })
    }
}

impl<T: AsyncProviderHttpTransport> AsyncModelProvider for OpenAiResponsesProvider<T> {
    /// Runs the provider id operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    fn provider_id(&self) -> &str {
        self.provider_id()
    }

    fn api_compatibility(&self) -> mez_agent::ProviderApiCompatibility {
        mez_agent::ProviderApiCompatibility::OpenAiResponses
    }

    fn cache_namespace(&self) -> String {
        provider_cache_namespace_with_headers(
            self.provider_id(),
            &self.endpoint,
            &self.extra_headers,
        )
    }

    fn prompt_cache_diagnostics(
        &self,
        request: &ModelRequest,
    ) -> Result<Option<mez_agent::OpenAiPromptCacheDiagnostics>> {
        mez_agent::openai_prompt_cache_diagnostics_for_request_with_stream(request, self.stream)
            .map(Some)
            .map_err(MezError::from)
    }

    fn prepare_request_prefix_extension(
        &self,
        request: &mut ModelRequest,
        previous: Option<&ModelRequest>,
    ) -> Result<()> {
        mez_agent::prepare_openai_request_prefix_extension_with_context(
            request,
            previous,
            &self.cache_namespace(),
            self.stream,
        )
        .map_err(MezError::from)
    }

    /// Runs the list models async operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    fn list_models_async<'a>(
        &'a self,
    ) -> Pin<Box<dyn Future<Output = Result<ProviderModelCatalog>> + Send + 'a>> {
        Box::pin(async move {
            let http_request = build_openai_models_http_request_with_headers(
                self.api_key.as_ref().map(|api_key| api_key.expose_secret()),
                &self.endpoint,
                &self.extra_headers,
                self.timeout_ms,
            )?;
            let response = self.transport.send_async(&http_request).await?;
            if !(200..300).contains(&response.status_code) {
                return Err(MezError::invalid_state(format!(
                    "OpenAI Models API returned status {}: {}",
                    response.status_code,
                    openai_provider_error_detail(&response.body)
                ))
                .with_provider_failure_json(
                    openai_provider_failure_json_with_retry_headers(
                        Some(response.status_code),
                        &response.body,
                        &response.headers,
                    ),
                ));
            }
            let models = parse_openai_models_http_body(&response.body)?;
            let reasoning_levels = provider_catalog_reasoning_levels(&models);
            let quota_usage = provider_quota_usage_from_headers(&response.headers);
            Ok(ProviderModelCatalog {
                provider: AsyncModelProvider::provider_id(self).to_string(),
                source: "provider".to_string(),
                models,
                reasoning_levels,
                quota_usage,
            })
        })
    }

    /// Runs the send request async operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    fn send_request_async<'a>(
        &'a self,
        request: &'a ModelRequest,
    ) -> Pin<Box<dyn Future<Output = Result<ModelResponse>> + Send + 'a>> {
        self.send_request_async_with_progress(request, None)
    }

    fn send_request_async_with_progress<'a>(
        &'a self,
        request: &'a ModelRequest,
        progress: Option<tokio::sync::mpsc::Sender<mez_agent::StreamingSayEvent>>,
    ) -> Pin<Box<dyn Future<Output = Result<ModelResponse>> + Send + 'a>> {
        Box::pin(async move {
            if request.provider != AsyncModelProvider::provider_id(self) {
                return Err(MezError::invalid_args(
                    "OpenAI provider received a request for a different provider",
                ));
            }
            let request_headers = self.headers_for_request(request);
            let cache_namespace = openai_cache_comparison_namespace(self);
            let comparison_response_id = openai_cache_comparison_response_id(
                &self.cache_comparison_lineage,
                request,
                cache_namespace.as_deref(),
            );
            let http_request =
                build_openai_responses_http_request_with_headers_and_cache_comparison(
                    request,
                    self.api_key.as_ref().map(|api_key| api_key.expose_secret()),
                    &self.endpoint,
                    &request_headers,
                    self.stream,
                    self.timeout_ms,
                    comparison_response_id.as_deref(),
                )?;
            self.send_openai_responses_http_request_async(request, http_request, progress, None)
                .await
                .and_then(|(response, _)| response)
        })
    }

    fn send_request_async_with_progress_and_observation<'a>(
        &'a self,
        request: &'a ModelRequest,
        progress: Option<tokio::sync::mpsc::Sender<mez_agent::StreamingSayEvent>>,
        observation: Option<ProviderWireObservationContext<'a>>,
    ) -> Pin<Box<dyn Future<Output = Result<ModelResponse>> + Send + 'a>> {
        Box::pin(async move {
            if request.provider != AsyncModelProvider::provider_id(self) {
                return Err(MezError::invalid_args(
                    "OpenAI provider received a request for a different provider",
                ));
            }
            let request_headers = self.headers_for_request(request);
            let cache_namespace = openai_cache_comparison_namespace(self);
            let comparison_response_id = openai_cache_comparison_response_id(
                &self.cache_comparison_lineage,
                request,
                cache_namespace.as_deref(),
            );
            let http_request =
                build_openai_responses_http_request_with_headers_and_cache_comparison(
                    request,
                    self.api_key.as_ref().map(|api_key| api_key.expose_secret()),
                    &self.endpoint,
                    &request_headers,
                    self.stream,
                    self.timeout_ms,
                    comparison_response_id.as_deref(),
                )?;
            let final_wire_diagnostics = openai_final_wire_diagnostics(&http_request);
            let started_at = Instant::now();
            let mut usage_custody = observation
                .as_ref()
                .map(|context| stream_usage_custody::StreamUsageCustody::new(context, request))
                .transpose()?;
            let completed = self
                .send_openai_responses_http_request_async(
                    request,
                    http_request,
                    progress,
                    usage_custody.as_mut(),
                )
                .await;
            let elapsed_ms = u64::try_from(started_at.elapsed().as_millis()).unwrap_or(u64::MAX);
            let (result, response_diagnostics) = match completed {
                Ok((result, diagnostics)) => (result, Some(diagnostics)),
                Err(error) => (Err(error), None),
            };
            if let Some(observation) = observation.as_ref() {
                observation
                    .observe_with_final_wire(
                        request,
                        1,
                        None,
                        FinalWireObservation {
                            final_wire_diagnostics: Some(final_wire_diagnostics),
                            response_diagnostics,
                            elapsed_ms: Some(elapsed_ms),
                            usage_evidence: WireUsageEvidence::Concrete(
                                usage_custody
                                    .as_ref()
                                    .and_then(|owner| owner.reported_usage()),
                            ),
                            usage_presence: Some(
                                usage_custody
                                    .as_ref()
                                    .and_then(|owner| owner.reported_presence())
                                    .unwrap_or_default(),
                            ),
                        },
                        &result,
                    )
                    .await;
            }
            result
        })
    }
}

/// Runs the build openai responses http request operation for this subsystem.
///
/// The function keeps parsing, state changes, and error propagation in
/// the owning module so callers receive typed results instead of relying
/// on duplicated control-flow logic.
#[cfg(test)]
#[allow(
    dead_code,
    reason = "test-only adapter retained for focused boundary coverage"
)]
pub fn build_openai_responses_http_request(
    request: &ModelRequest,
    api_key: &str,
    endpoint: &str,
    timeout_ms: u64,
) -> Result<ProviderHttpRequest> {
    build_openai_responses_http_request_with_headers(
        request,
        Some(api_key),
        endpoint,
        &BTreeMap::new(),
        false,
        timeout_ms,
    )
}

/// Builds an OpenAI Responses request with provider-specific extra headers.
///
/// The caller supplies non-secret routing headers only. When a bearer
/// credential is supplied, it is placed in the `Authorization` header.
#[allow(
    dead_code,
    reason = "public test-facing request builder preserves the no-comparison default"
)]
pub fn build_openai_responses_http_request_with_headers(
    request: &ModelRequest,
    api_key: Option<&str>,
    endpoint: &str,
    extra_headers: &BTreeMap<String, String>,
    stream: bool,
    timeout_ms: u64,
) -> Result<ProviderHttpRequest> {
    build_openai_responses_http_request_with_headers_and_cache_comparison(
        request,
        api_key,
        endpoint,
        extra_headers,
        stream,
        timeout_ms,
        None,
    )
}

/// Builds an OpenAI Responses request with an optional diagnostic-only cache
/// comparison baseline.
fn build_openai_responses_http_request_with_headers_and_cache_comparison(
    request: &ModelRequest,
    api_key: Option<&str>,
    endpoint: &str,
    extra_headers: &BTreeMap<String, String>,
    stream: bool,
    timeout_ms: u64,
    comparison_response_id: Option<&str>,
) -> Result<ProviderHttpRequest> {
    if let Some(api_key) = api_key {
        validate_non_empty("OpenAI provider bearer credential", api_key)?;
    }
    validate_non_empty("OpenAI Responses endpoint", endpoint)?;
    for (name, value) in extra_headers {
        validate_non_empty("OpenAI provider extra header name", name)?;
        validate_non_empty("OpenAI provider extra header value", value)?;
    }
    if timeout_ms == 0 {
        return Err(MezError::invalid_args(
            "OpenAI provider timeout must be greater than zero",
        ));
    }
    let mut extra_headers = extra_headers.clone();
    let mut body: serde_json::Value = serde_json::from_str(
        &openai_responses_request_body_with_stream_and_cache_comparison(
            request,
            stream,
            comparison_response_id,
        )?,
    )
    .map_err(|error| {
        MezError::invalid_state(format!(
            "OpenAI Responses request body was not JSON: {error}"
        ))
    })?;
    if extra_headers
        .keys()
        .any(|name| name.eq_ignore_ascii_case(CHATGPT_ACCOUNT_ID_HEADER))
    {
        remove_openai_prompt_cache_options(&mut body);
        extra_headers.retain(|name, _| !name.eq_ignore_ascii_case(CHATGPT_SESSION_ID_HEADER));
        extra_headers.insert(
            CHATGPT_SESSION_ID_HEADER.to_string(),
            chatgpt_responses_session_id(&body, &extra_headers)?,
        );
    }
    let body = serde_json::to_string(&body).map_err(|error| {
        MezError::invalid_state(format!("OpenAI Responses request encoding failed: {error}"))
    })?;
    let mut headers = BTreeMap::new();
    if let Some(api_key) = api_key {
        headers.insert("Authorization".to_string(), format!("Bearer {api_key}"));
    }
    headers.extend(
        extra_headers
            .iter()
            .map(|(name, value)| (name.clone(), value.clone())),
    );
    Ok(provider_json_post_request(
        endpoint, body, stream, timeout_ms, headers,
    ))
}

/// Runs the build openai models http request operation for this subsystem.
///
/// The function keeps parsing, state changes, and error propagation in
/// the owning module so callers receive typed results instead of relying
/// on duplicated control-flow logic.
#[cfg(test)]
#[allow(
    dead_code,
    reason = "test-only adapter retained for focused boundary coverage"
)]
pub fn build_openai_models_http_request(
    api_key: &str,
    responses_endpoint: &str,
    timeout_ms: u64,
) -> Result<ProviderHttpRequest> {
    build_openai_models_http_request_with_headers(
        Some(api_key),
        responses_endpoint,
        &BTreeMap::new(),
        timeout_ms,
    )
}

/// Runs the build openai models http request with headers operation for this subsystem.
///
/// The function keeps parsing, state changes, and error propagation in
/// the owning module so callers receive typed results instead of relying
/// on duplicated control-flow logic.
pub fn build_openai_models_http_request_with_headers(
    api_key: Option<&str>,
    responses_endpoint: &str,
    extra_headers: &BTreeMap<String, String>,
    timeout_ms: u64,
) -> Result<ProviderHttpRequest> {
    if let Some(api_key) = api_key {
        validate_non_empty("OpenAI provider bearer credential", api_key)?;
    }
    validate_non_empty("OpenAI Responses endpoint", responses_endpoint)?;
    for (name, value) in extra_headers {
        validate_non_empty("OpenAI provider extra header name", name)?;
        validate_non_empty("OpenAI provider extra header value", value)?;
    }
    if timeout_ms == 0 {
        return Err(MezError::invalid_args(
            "OpenAI provider timeout must be greater than zero",
        ));
    }
    let mut headers = BTreeMap::new();
    headers.insert("Accept".to_string(), "application/json".to_string());
    if let Some(api_key) = api_key {
        headers.insert("Authorization".to_string(), format!("Bearer {api_key}"));
    }
    headers.extend(
        extra_headers
            .iter()
            .map(|(name, value)| (name.clone(), value.clone())),
    );
    Ok(ProviderHttpRequest {
        method: "GET".to_string(),
        url: openai_models_endpoint_for_responses_endpoint(responses_endpoint)?,
        headers,
        body: String::new(),
        timeouts: mez_agent::ProviderHttpTimeouts::from_total(timeout_ms),
        max_response_bytes: None,
    })
}

/// Runs the parse provider native maap action batch operation for this subsystem.
///
/// Provider-native MAAP tool-call arguments are validated by the same
/// `parse_maap_action_batch_json_for_turn` contract as model-facing MAAP text,
/// so an unsupported authority field such as `explicit_user_approval` is
/// rejected instead of being silently dropped.
///
/// The function keeps parsing, state changes, and error propagation in
/// the owning module so callers receive typed results instead of relying
/// on duplicated control-flow logic.
fn parse_provider_native_maap_action_batch(
    raw_text: &str,
    request: &ModelRequest,
) -> Result<Option<MaapBatch>> {
    let trimmed = raw_text.trim();
    if trimmed.starts_with('{') {
        parse_maap_action_batch_json_for_turn(trimmed, &request.turn_id, &request.agent_id)
            .map(Some)
            .map_err(|error| provider_maap_parse_error(error, raw_text))
    } else {
        Ok(None)
    }
}

#[cfg(test)]
mod json_post_envelope_tests {
    use super::*;

    /// An already encoded body and explicit provider headers survive the
    /// shared envelope unchanged, including a deliberate Accept override.
    #[test]
    fn json_post_envelope_preserves_complete_request_fields() {
        for stream in [false, true] {
            let headers = BTreeMap::from([
                ("Authorization".to_string(), "Bearer synthetic".to_string()),
                (
                    "Accept".to_string(),
                    "application/vnd.synthetic+json".to_string(),
                ),
            ]);
            let request = provider_json_post_request(
                "https://example.test/messages",
                "{\"synthetic\":true}".to_string(),
                stream,
                700,
                headers.clone(),
            );
            let expected = ProviderHttpRequest {
                method: "POST".to_string(),
                url: "https://example.test/messages".to_string(),
                headers: headers
                    .into_iter()
                    .chain([("Content-Type".to_string(), "application/json".to_string())])
                    .collect(),
                body: "{\"synthetic\":true}".to_string(),
                timeouts: mez_agent::ProviderHttpTimeouts::from_total(700),
                max_response_bytes: None,
            };
            assert_eq!(request, expected);
            let defaults = provider_json_post_request(
                "https://example.test/messages",
                "{}".to_string(),
                stream,
                700,
                BTreeMap::new(),
            );
            assert_eq!(
                defaults.headers["Accept"],
                if stream {
                    "text/event-stream"
                } else {
                    "application/json"
                }
            );
        }
    }
}
