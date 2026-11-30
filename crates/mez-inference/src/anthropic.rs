//! Anthropic Messages product transport adapter.
//!
//! This module attaches credentials, HTTP metadata, transport, quota headers,
//! and product response/error projection around provider-independent Anthropic
//! policy and response parsing in `mez-agent`.

use crate::chat_dialect::*;
use crate::chat_dialect::{ChatCompletionsDialect, ChatCompletionsStreamDecoder};
use mez_agent::{
    ANTHROPIC_MESSAGES_ENDPOINT, AnthropicMessagesOptions, AnthropicMessagesResponse,
    AnthropicMessagesStreamDecoder, SseEvent, anthropic_messages_endpoint_for_base_url,
    anthropic_messages_request_body, anthropic_provider_failure_json,
    anthropic_request_requires_maap, parse_anthropic_messages_provider_body,
    prepare_anthropic_request_prefix_extension,
};
use std::collections::BTreeMap;

/// Chat Completions transport dialect implementation for Anthropic Messages.
#[derive(Debug, Clone, Default)]
pub struct AnthropicMessagesDialect {
    options: AnthropicMessagesOptions,
}

impl AnthropicMessagesDialect {
    /// Builds an Anthropic dialect from configured non-secret provider options.
    pub fn from_provider_options(provider_options: &BTreeMap<String, String>) -> Result<Self> {
        Ok(Self {
            options: AnthropicMessagesOptions::from_provider_options(provider_options)?,
        })
    }
}

impl ChatCompletionsDialect for AnthropicMessagesDialect {
    /// Returns the default provider id used before configuration overrides are applied.
    fn default_provider_id(&self) -> &'static str {
        "anthropic"
    }

    /// Returns the Anthropic Messages wire compatibility.
    fn api_compatibility(&self) -> mez_agent::ProviderApiCompatibility {
        mez_agent::ProviderApiCompatibility::AnthropicMessages
    }

    /// Returns the default Anthropic Messages endpoint.
    fn default_chat_endpoint(&self) -> &'static str {
        ANTHROPIC_MESSAGES_ENDPOINT
    }

    /// Returns the human-readable provider label used in diagnostics.
    fn provider_label(&self) -> &'static str {
        "Anthropic"
    }

    /// Returns the diagnostic label used when validating a credential.
    fn credential_label(&self) -> &'static str {
        "Anthropic API key"
    }

    /// Derives the Anthropic Messages endpoint from a configured base URL.
    fn chat_endpoint_for_base_url(&self, base_url: &str) -> Result<String> {
        Ok(anthropic_messages_endpoint_for_base_url(base_url)?)
    }

    /// Shapes sanitized Anthropic failure JSON while retaining the provider
    /// request id when the API supplied one.
    fn provider_failure_json(&self, status_code: Option<u16>, body: &str) -> String {
        anthropic_provider_failure_json(status_code, body)
    }

    /// Builds one provider-specific Messages API request.
    fn build_chat_request(
        &self,
        request: &ModelRequest,
        api_key: Option<&str>,
        endpoint: &str,
        stream: bool,
        timeout_ms: u64,
    ) -> Result<ProviderHttpRequest> {
        build_anthropic_messages_http_request(
            request,
            api_key,
            endpoint,
            stream,
            timeout_ms,
            &self.options,
        )
    }

    fn prepare_request_prefix_extension(
        &self,
        request: &mut ModelRequest,
        previous: Option<&ModelRequest>,
        cache_namespace: &str,
        stream: bool,
    ) -> Result<()> {
        Ok(prepare_anthropic_request_prefix_extension(
            request,
            previous,
            cache_namespace,
            stream,
            &self.options,
        )?)
    }

    /// Parses one successful provider-specific Messages API response.
    fn parse_chat_response(
        &self,
        response: ProviderHttpResponse,
        request: &ModelRequest,
        provider_id: &str,
        stream: bool,
    ) -> Result<ModelResponse> {
        let ProviderHttpResponse { headers, body, .. } = response;
        let decoded = parse_anthropic_messages_provider_body(
            &body,
            &request.model,
            stream,
            &request.turn_id,
            &request.agent_id,
            anthropic_request_requires_maap(request),
        )?;
        Ok(anthropic_model_response_from_decoded(
            decoded,
            headers,
            provider_id,
        ))
    }

    fn response_usage(
        &self,
        body: &str,
    ) -> Option<(
        mez_agent::ModelTokenUsage,
        mez_agent::ModelTokenUsagePresence,
    )> {
        let root: serde_json::Value = serde_json::from_str(body).ok()?;
        let usage = root.get("usage")?;
        [
            "input_tokens",
            "output_tokens",
            "cache_read_input_tokens",
            "cache_creation_input_tokens",
        ]
        .iter()
        .any(|key| usage.get(key).and_then(serde_json::Value::as_u64).is_some())
        .then(|| {
            (
                mez_agent::anthropic::anthropic_usage_from_value(Some(usage)),
                mez_agent::anthropic::anthropic_usage_presence(Some(usage)),
            )
        })
    }

    fn terminal_response_usage(
        &self,
        body: &str,
    ) -> Option<(
        mez_agent::ModelTokenUsage,
        mez_agent::ModelTokenUsagePresence,
    )> {
        let value: serde_json::Value = serde_json::from_str(body).ok()?;
        if value["type"] != "message"
            || value["role"] != "assistant"
            || value["stop_reason"].as_str().is_none_or(|s| s.is_empty())
        {
            return None;
        }
        self.response_usage(body).map(|(usage, _)| {
            (
                usage,
                mez_agent::anthropic::anthropic_final_usage_presence(value.get("usage")),
            )
        })
    }

    /// Builds incremental Anthropic state for one streaming Messages response.
    fn stream_decoder(
        &self,
        _request: &ModelRequest,
    ) -> Result<Option<Box<dyn ChatCompletionsStreamDecoder>>> {
        Ok(Some(Box::new(AnthropicMessagesStreamDecoder::default())))
    }

    /// Builds the provider-specific model catalog HTTP request.
    fn build_models_request(
        &self,
        _api_key: Option<&str>,
        _chat_endpoint: &str,
        _timeout_ms: u64,
    ) -> Result<ProviderHttpRequest> {
        Err(MezError::invalid_state(
            "Anthropic provider model listing is not implemented yet",
        ))
    }
}

impl ChatCompletionsStreamDecoder for AnthropicMessagesStreamDecoder {
    fn reported_usage(&self) -> mez_agent::ModelTokenUsage {
        AnthropicMessagesStreamDecoder::reported_usage(self)
    }

    fn reported_usage_presence(&self) -> mez_agent::ModelTokenUsagePresence {
        AnthropicMessagesStreamDecoder::reported_usage_presence(self)
    }

    fn terminal_usage(
        &self,
    ) -> Option<(
        mez_agent::ModelTokenUsage,
        mez_agent::ModelTokenUsagePresence,
    )> {
        AnthropicMessagesStreamDecoder::terminal_usage(self)
    }

    fn terminal_usage_regressed(&self) -> bool {
        AnthropicMessagesStreamDecoder::terminal_usage_regressed(self)
    }

    fn push_event(&mut self, event: &SseEvent) -> Result<Option<String>> {
        Ok(AnthropicMessagesStreamDecoder::push_event(self, event)?)
    }

    fn finish(
        self: Box<Self>,
        headers: BTreeMap<String, String>,
        request: &ModelRequest,
        provider_id: &str,
    ) -> Result<ModelResponse> {
        let decoded = AnthropicMessagesStreamDecoder::finish(
            *self,
            &request.model,
            &request.turn_id,
            &request.agent_id,
            anthropic_request_requires_maap(request),
        )?;
        Ok(anthropic_model_response_from_decoded(
            decoded,
            headers,
            provider_id,
        ))
    }
}

/// Attaches product-owned provider identity and quota metadata to decoded output.
fn anthropic_model_response_from_decoded(
    decoded: AnthropicMessagesResponse,
    headers: BTreeMap<String, String>,
    provider_id: &str,
) -> ModelResponse {
    let AnthropicMessagesResponse {
        model,
        raw_text,
        action_batch,
        usage,
    } = decoded;
    ModelResponse {
        provider: provider_id.to_string(),
        model,
        raw_text,
        usage,
        latest_request_usage: None,
        quota_usage: provider_quota_usage_from_headers(&headers),
        action_batch,
        provider_transcript_events: Vec::new(),
    }
}

/// Builds one Anthropic Messages API HTTP request.
fn build_anthropic_messages_http_request(
    request: &ModelRequest,
    api_key: Option<&str>,
    endpoint: &str,
    stream: bool,
    timeout_ms: u64,
    options: &AnthropicMessagesOptions,
) -> Result<ProviderHttpRequest> {
    if let Some(api_key) = api_key {
        validate_non_empty("Anthropic provider API key", api_key)?;
    }
    validate_non_empty("Anthropic Messages endpoint", endpoint)?;
    if timeout_ms == 0 {
        return Err(MezError::invalid_args(
            "Anthropic provider timeout must be greater than zero",
        ));
    }
    let body = anthropic_messages_request_body(request, stream, options)?;
    let mut headers = BTreeMap::new();
    headers.insert(
        "anthropic-version".to_string(),
        options.anthropic_version().to_string(),
    );
    if let Some(api_key) = api_key {
        headers.insert("x-api-key".to_string(), api_key.to_string());
    }
    Ok(crate::chat_dialect::provider_json_post_request(
        endpoint, body, stream, timeout_ms, headers,
    ))
}
