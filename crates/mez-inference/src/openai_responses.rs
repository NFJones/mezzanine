//! OpenAI Responses wire request assembly.
//!
//! The leaf builds the concrete HTTP request from a model request and the
//! provider's non-secret routing options. Credential selection, cache lineage
//! and every product policy stay with the caller.

use crate::error::{InferenceError, Result};
use mez_agent::ProviderHttpRequest;
use mez_agent::openai_request::openai_responses_request_body_with_stream_and_cache_comparison;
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

/// Builds an OpenAI Responses request with an optional cache comparison.
pub fn build_openai_responses_http_request_with_headers_and_cache_comparison(
    request: &mez_agent::ModelRequest,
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
        return Err(InferenceError::invalid_args(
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
        InferenceError::invalid_state(format!(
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
