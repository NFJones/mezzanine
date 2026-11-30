//! Dialect contracts for the Chat Completions wire family.

pub use crate::error::{InferenceError as MezError, Result};
pub use mez_agent::{
    DEFAULT_PROVIDER_TIMEOUT_MS, ModelRequest, ModelResponse, ProviderHttpRequest,
    ProviderHttpResponse, ProviderModelCatalog, SseEvent,
    openai_models_endpoint_for_responses_endpoint, parse_openai_models_http_body,
    provider_error_detail as openai_provider_error_detail,
    provider_failure_json as openai_provider_failure_json, provider_quota_usage_from_headers,
};
pub use secrecy::{ExposeSecret, SecretString};
pub use std::collections::BTreeMap;

/// Incremental provider-specific state for one Chat Completions SSE response.
pub trait ChatCompletionsStreamDecoder: Send {
    /// Retained normalized counters before consuming output finalization. This
    /// legacy shape is not per-dimension presence or durable receipt authority.
    fn reported_usage(&self) -> mez_agent::ModelTokenUsage;

    /// Cumulative primary-counter evidence, independent of output/finality.
    fn reported_usage_presence(&self) -> mez_agent::ModelTokenUsagePresence;

    /// Dialect-qualified final report, not cumulative presence or output success.
    /// Other wire grammars remain incomplete until explicitly implemented.
    fn terminal_usage(
        &self,
    ) -> Option<(
        mez_agent::ModelTokenUsage,
        mez_agent::ModelTokenUsagePresence,
    )> {
        None
    }

    /// Sticky terminal regression must transfer refusal before callback suspension.
    fn terminal_usage_regressed(&self) -> bool {
        false
    }

    /// Applies one complete SSE event and returns display-safe text progress.
    fn push_event(&mut self, event: &SseEvent) -> Result<Option<String>>;

    /// Finalizes the accumulated stream into the existing response projection.
    fn finish(
        self: Box<Self>,
        headers: BTreeMap<String, String>,
        request: &ModelRequest,
        provider_id: &str,
    ) -> Result<ModelResponse>;
}

/// Provider-specific behavior required by the Chat Completions transport shell.
pub trait ChatCompletionsDialect: Clone + Send + Sync + Default + 'static {
    /// Returns the provider id used before configuration overrides are applied.
    fn default_provider_id(&self) -> &'static str;

    /// Returns the exact wire API implemented by this dialect.
    fn api_compatibility(&self) -> mez_agent::ProviderApiCompatibility;

    /// Returns the default Chat Completions endpoint for this dialect.
    fn default_chat_endpoint(&self) -> &'static str;

    /// Returns a human-readable provider label for diagnostics.
    fn provider_label(&self) -> &'static str;

    /// Returns the diagnostic label used when validating a bearer credential.
    fn credential_label(&self) -> &'static str;

    /// Extracts one provider-owned error detail string from a failed HTTP body.
    fn provider_error_detail(&self, body: &str) -> String {
        openai_provider_error_detail(body)
    }

    /// Shapes one sanitized provider failure JSON payload from a failed HTTP body.
    fn provider_failure_json(&self, status_code: Option<u16>, body: &str) -> String {
        openai_provider_failure_json(status_code, body)
    }

    /// Derives the chat-completions endpoint from a configured base URL.
    fn chat_endpoint_for_base_url(&self, base_url: &str) -> Result<String>;

    /// Builds one provider-specific chat-completions HTTP request.
    fn build_chat_request(
        &self,
        request: &ModelRequest,
        api_key: Option<&str>,
        endpoint: &str,
        stream: bool,
        timeout_ms: u64,
    ) -> Result<ProviderHttpRequest>;

    /// Enforces this dialect's canonical native request continuity before send.
    fn prepare_request_prefix_extension(
        &self,
        _request: &mut ModelRequest,
        _previous: Option<&ModelRequest>,
        _cache_namespace: &str,
        _stream: bool,
    ) -> Result<()> {
        Ok(())
    }

    /// Parses one successful provider-specific chat-completions HTTP response.
    fn parse_chat_response(
        &self,
        response: ProviderHttpResponse,
        request: &ModelRequest,
        provider_id: &str,
        stream: bool,
    ) -> Result<ModelResponse>;

    /// Extracts recognized numeric usage from a unary JSON body before any
    /// status/output refusal. None means no qualified counters, not zero. This
    /// reuses the dialect's normalizer and grants no accepted-output authority
    /// or independent dimension completeness. SSE uses its decoder instead.
    fn response_usage(
        &self,
        _body: &str,
    ) -> Option<(
        mez_agent::ModelTokenUsage,
        mez_agent::ModelTokenUsagePresence,
    )> {
        None
    }

    /// Qualifies this dialect's own unary terminal fields, independently of
    /// cumulative accounting presence and output/MAAP validity.
    fn terminal_response_usage(
        &self,
        body: &str,
    ) -> Option<(
        mez_agent::ModelTokenUsage,
        mez_agent::ModelTokenUsagePresence,
    )> {
        chat_body_is_terminal(body)
            .then(|| self.response_usage(body))
            .flatten()
    }

    /// Returns the stream parser mode that should be used for a request.
    fn effective_stream(&self, _request: &ModelRequest, stream: bool) -> bool {
        stream
    }

    /// Builds provider-specific incremental state for one streaming request.
    fn stream_decoder(
        &self,
        _request: &ModelRequest,
    ) -> Result<Option<Box<dyn ChatCompletionsStreamDecoder>>> {
        Ok(None)
    }

    /// Builds an optional retry request after a parseable but inadequate reply.
    fn build_retry_chat_request(
        &self,
        _request: &ModelRequest,
        _api_key: Option<&str>,
        _endpoint: &str,
        _stream: bool,
        _timeout_ms: u64,
        _previous_response: &ModelResponse,
    ) -> Result<Option<ChatCompletionsRetry>> {
        Ok(None)
    }

    /// Builds the provider-specific model catalog HTTP request.
    fn build_models_request(
        &self,
        api_key: Option<&str>,
        chat_endpoint: &str,
        timeout_ms: u64,
    ) -> Result<ProviderHttpRequest>;

    /// Applies provider-specific post-parse requirements to a response.
    fn require_action_batch(
        &self,
        response: ModelResponse,
        _request: &ModelRequest,
    ) -> Result<ModelResponse> {
        Ok(response)
    }
}

/// Provider-specific retry request plus the response parser mode for that retry.
#[derive(Debug, Clone)]
pub struct ChatCompletionsRetry {
    /// HTTP request to send for the retry.
    pub request: ProviderHttpRequest,
    /// Whether the retry response should be parsed as a stream.
    pub stream: bool,
}

/// A completed unary chat object, not an incremental chunk or usage-only frame.
pub fn chat_body_is_terminal(body: &str) -> bool {
    let Ok(value) = serde_json::from_str::<serde_json::Value>(body) else {
        return false;
    };
    value
        .get("choices")
        .and_then(|value| value.as_array())
        .is_some_and(|choices| {
            !choices.is_empty()
                && choices.iter().all(|choice| {
                    choice
                        .get("finish_reason")
                        .and_then(|value| value.as_str())
                        .is_some_and(|reason| !reason.is_empty())
                })
        })
}

/// Wraps an already encoded provider body in the shared JSON POST envelope.
///
/// Adapters validate their own endpoint, timeout, credentials and body first.
/// Explicit headers are applied last so adapter routing headers can override
/// the defaults without changing provider-specific authorization policy.
pub fn provider_json_post_request(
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

/// Validates one required concrete provider-adapter field.
pub fn validate_non_empty(field: &str, value: &str) -> Result<()> {
    if value.is_empty() {
        Err(MezError::invalid_args(format!("{field} must not be empty")))
    } else {
        Ok(())
    }
}
