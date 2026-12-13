//! OpenAI Responses wire request assembly and response conversion.
//!
//! Callers supply routing, credentials and transport. They retain cache
//! lineage, usage custody and validation of actions in decoded model output.

use crate::error::{InferenceError, Result};
use mez_agent::openai_request::openai_responses_request_body_with_stream_and_cache_comparison;
use mez_agent::openai_response::{openai_responses_usage_presence, reported_openai_usage};
use mez_agent::{
    ModelResponse, ModelTokenUsage, ModelTokenUsagePresence, OpenAiResponsesStreamDecoder,
    ProviderHttpRequest, ProviderHttpResponse, ProviderHttpTimeouts, ProviderModelCatalog,
    openai_models_endpoint_for_responses_endpoint, parse_openai_models_http_body,
    parse_openai_responses_provider_body, provider_catalog_reasoning_levels, provider_error_detail,
    provider_failure_json_with_retry_headers, provider_quota_usage_from_headers,
};
use mez_http::AsyncProviderHttpTransport;
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;

/// Wire header carrying the ChatGPT account identity.
pub const CHATGPT_ACCOUNT_ID_HEADER: &str = "ChatGPT-Account-ID";

/// Wire header carrying the derived ChatGPT session identity.
pub const CHATGPT_SESSION_ID_HEADER: &str = "session-id";

fn validate_non_empty(label: &str, value: &str) -> Result<()> {
    if value.trim().is_empty() {
        return Err(InferenceError::invalid_args(format!(
            "{label} must not be empty"
        )));
    }
    Ok(())
}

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

/// Removes the direct-OpenAI cache option unsupported by the ChatGPT backend.
pub fn remove_openai_prompt_cache_options(body: &mut serde_json::Value) {
    if let Some(body) = body.as_object_mut() {
        body.remove("prompt_cache_options");
    }
}

/// Derives the ChatGPT Responses session identity from account and cache key.
pub fn chatgpt_responses_session_id(
    body: &serde_json::Value,
    extra_headers: &BTreeMap<String, String>,
) -> Result<String> {
    let prompt_cache_key = body
        .get("prompt_cache_key")
        .and_then(serde_json::Value::as_str)
        .ok_or_else(|| {
            InferenceError::invalid_state(
                "ChatGPT Responses request is missing prompt cache identity",
            )
        })?;
    let account_id = extra_headers
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case(CHATGPT_ACCOUNT_ID_HEADER))
        .map(|(_, value)| value.as_str())
        .ok_or_else(|| {
            InferenceError::invalid_state("ChatGPT Responses request is missing account identity")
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

/// Builds an OpenAI Responses request with the no-comparison default.
pub fn build_openai_responses_http_request(
    request: &mez_agent::ModelRequest,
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

/// Builds an OpenAI Responses request with caller-supplied routing headers.
pub fn build_openai_responses_http_request_with_headers(
    request: &mez_agent::ModelRequest,
    api_key: Option<&str>,
    endpoint: &str,
    extra_headers: &BTreeMap<String, String>,
    stream: bool,
    timeout_ms: u64,
) -> Result<ProviderHttpRequest> {
    build_openai_responses_http_request_with_options(
        request,
        api_key,
        endpoint,
        extra_headers,
        stream,
        timeout_ms,
        ResponsesBodyOptions::default(),
    )
}

/// Additional body fields owned by the provider, not the model or prompt.
#[derive(Default)]
pub struct ResponsesBodyOptions<'a> {
    /// Optional diagnostic cache baseline for this request.
    pub comparison_response_id: Option<&'a str>,
    /// Non-secret program selections for this provider only.
    pub access_programs: Option<&'a BTreeMap<String, String>>,
}

/// Builds a Responses POST with provider-specific body options.
pub fn build_openai_responses_http_request_with_options(
    request: &mez_agent::ModelRequest,
    api_key: Option<&str>,
    endpoint: &str,
    extra_headers: &BTreeMap<String, String>,
    stream: bool,
    timeout_ms: u64,
    options: ResponsesBodyOptions<'_>,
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
        return Err(InferenceError::invalid_args(
            "OpenAI provider timeout must be greater than zero",
        ));
    }
    let mut extra_headers = extra_headers.clone();
    let mut body: serde_json::Value = serde_json::from_str(
        &openai_responses_request_body_with_stream_and_cache_comparison(
            request,
            stream,
            options.comparison_response_id,
        )?,
    )
    .map_err(|error| {
        InferenceError::invalid_state(format!(
            "OpenAI Responses request body was not JSON: {error}"
        ))
    })?;
    if let Some(programs) = options.access_programs.filter(|map| !map.is_empty()) {
        body["access_programs"] = serde_json::json!(programs);
    }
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
        InferenceError::invalid_state(format!("OpenAI Responses request encoding failed: {error}"))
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

/// Builds the Models GET for a configured Responses endpoint. Explicit
/// routing headers override defaults, as on the Responses POST.
pub fn build_openai_models_http_request_with_headers(
    api_key: Option<&str>,
    responses_endpoint: &str,
    extra_headers: &BTreeMap<String, String>,
    timeout_ms: u64,
) -> Result<ProviderHttpRequest> {
    // Unlike the POST builder, the Models GET historically rejects empty
    // fields, not whitespace-only fields. Keep that validation boundary.
    fn require_non_empty(label: &str, value: &str) -> Result<()> {
        if value.is_empty() {
            return Err(InferenceError::invalid_args(format!(
                "{label} must not be empty"
            )));
        }
        Ok(())
    }

    if let Some(api_key) = api_key {
        require_non_empty("OpenAI provider bearer credential", api_key)?;
    }
    require_non_empty("OpenAI Responses endpoint", responses_endpoint)?;
    for (name, value) in extra_headers {
        require_non_empty("OpenAI provider extra header name", name)?;
        require_non_empty("OpenAI provider extra header value", value)?;
    }
    if timeout_ms == 0 {
        return Err(InferenceError::invalid_args(
            "OpenAI provider timeout must be greater than zero",
        ));
    }
    let mut headers = BTreeMap::from([("Accept".to_string(), "application/json".to_string())]);
    if let Some(api_key) = api_key {
        headers.insert("Authorization".to_string(), format!("Bearer {api_key}"));
    }
    headers.extend(extra_headers.clone());
    Ok(ProviderHttpRequest {
        method: "GET".to_string(),
        url: openai_models_endpoint_for_responses_endpoint(responses_endpoint)?,
        headers,
        body: String::new(),
        timeouts: ProviderHttpTimeouts::from_total(timeout_ms),
        max_response_bytes: None,
    })
}

/// Issues a Models GET using the caller's transport and selected credential.
pub async fn list_models<T: AsyncProviderHttpTransport>(
    transport: &T,
    provider: &str,
    api_key: Option<&str>,
    responses_endpoint: &str,
    extra_headers: &BTreeMap<String, String>,
    timeout_ms: u64,
) -> Result<ProviderModelCatalog> {
    let request = build_openai_models_http_request_with_headers(
        api_key,
        responses_endpoint,
        extra_headers,
        timeout_ms,
    )?;
    let response = transport.send_async(&request).await?;
    decode_models_response(provider, &response)
}

/// Converts one Models response, including header-derived quota observations.
pub fn decode_models_response(
    provider: &str,
    response: &ProviderHttpResponse,
) -> Result<ProviderModelCatalog> {
    check_status("Models", response)?;
    let models = parse_openai_models_http_body(&response.body)
        .map_err(|error| InferenceError::invalid_state(error.message()))?;
    let reasoning_levels = provider_catalog_reasoning_levels(&models);
    Ok(ProviderModelCatalog {
        provider: provider.to_string(),
        source: "provider".to_string(),
        models,
        reasoning_levels,
        quota_usage: provider_quota_usage_from_headers(&response.headers),
    })
}

/// Normalizes a non-success status without deciding retry or expense.
pub fn check_status(surface: &str, response: &ProviderHttpResponse) -> Result<()> {
    if (200..300).contains(&response.status_code) {
        return Ok(());
    }
    Err(InferenceError::invalid_state(format!(
        "OpenAI {surface} API returned status {}: {}",
        response.status_code,
        provider_error_detail(&response.body)
    ))
    .with_provider_failure_json(provider_failure_json_with_retry_headers(
        Some(response.status_code),
        &response.body,
        &response.headers,
    )))
}

/// Original unary wire evidence, independent of decoded model output.
pub struct UnaryUsageReport {
    pub usage: ModelTokenUsage,
    pub presence: ModelTokenUsagePresence,
    pub terminal: bool,
}

/// Reads reporting evidence even on a JSON error returned to an SSE request.
/// The caller decides whether it qualifies for durable expense settlement.
pub fn unary_usage_report(response: &ProviderHttpResponse) -> Option<UnaryUsageReport> {
    let value = serde_json::from_str::<serde_json::Value>(&response.body).ok()?;
    Some(UnaryUsageReport {
        usage: reported_openai_usage(&value)?,
        presence: openai_responses_usage_presence(&value),
        terminal: matches!(
            value.get("status").and_then(serde_json::Value::as_str),
            Some("completed" | "incomplete" | "failed" | "cancelled")
        ),
    })
}

/// Normalizes successful Responses output and quota headers, without adopting
/// caller state or accepting actions. Use the live decoder when there was an
/// SSE callback; buffered SSE is used only without one. An explicit JSON
/// content type takes precedence over the requested streaming mode.
pub fn decode_response(
    provider: &str,
    fallback_model: &str,
    response: &ProviderHttpResponse,
    stream: bool,
    stream_decoder: Option<OpenAiResponsesStreamDecoder>,
) -> Result<ModelResponse> {
    let is_json = response
        .headers
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case("content-type"))
        .is_some_and(|(_, value)| {
            let value = value.to_ascii_lowercase();
            value.contains("application/json") || value.contains("+json")
        });
    let decode_as_stream = stream && !is_json;
    let (model, raw_text, usage, provider_transcript_events) = match stream_decoder {
        Some(decoder) if decode_as_stream => decoder.finish(fallback_model)?,
        _ => {
            parse_openai_responses_provider_body(&response.body, fallback_model, decode_as_stream)?
        }
    };
    Ok(ModelResponse {
        provider: provider.to_string(),
        model,
        raw_text,
        usage,
        latest_request_usage: None,
        quota_usage: provider_quota_usage_from_headers(&response.headers),
        action_batch: None,
        provider_transcript_events,
    })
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
                timeouts: ProviderHttpTimeouts::from_total(700),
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
