//! Runtime-owned network MAAP action execution.
//!
//! `web_search` and `fetch_url` are semantic actions, but they do not need pane
//! shell state. This module keeps their permission-facing plans and HTTP
//! execution separate from shell-backed local actions so the runtime can service
//! external content requests without emitting generated shell commands.

use std::collections::BTreeMap;
use std::future::Future;
use std::pin::Pin;

use crate::integrations::http::{HttpCompletion, HttpExchangeResponse};
use mez_agent::{ProviderHttpResult, network_action_structured_content_json};

use super::{
    ActionResult, ActionStatus, AgentAction, AgentActionPayload, AgentTurnRecord,
    AsyncProviderHttpTransport, MezError, ProviderHttpRequest, Result,
};

/// Default response bytes exposed to a `fetch_url` action when the model does
/// not request a smaller bounded body.
const DEFAULT_FETCH_URL_MAX_BYTES: usize = 16 * 1024;
/// Hard response-body cap for one `fetch_url` action, even when the model asks
/// for a larger value.
const MAX_FETCH_URL_MAX_BYTES: usize = 256 * 1024;
/// Timeout applied to runtime-owned network actions.
const NETWORK_ACTION_TIMEOUT_MS: u64 = 30_000;

/// Content-free observations of one locally completed search transport attempt.
/// None means a field was not observed, not that the provider reported zero.
#[derive(Clone, Copy, Debug)]
pub(crate) struct SearchExchangeMetrics {
    pub(crate) elapsed_ms: u64,
    pub(crate) status_code: Option<u16>,
    pub(crate) body_bytes: Option<usize>,
    pub(crate) returned_bytes: Option<usize>,
    pub(crate) returned_results: Option<usize>,
    pub(crate) truncated: Option<bool>,
}

/// Executes a network-backed semantic action through a runtime HTTP transport.
#[cfg(test)]
pub async fn execute_network_action_with_transport_async<T: AsyncProviderHttpTransport>(
    turn: &AgentTurnRecord,
    action: &AgentAction,
    transport: &T,
) -> Result<ActionResult> {
    let mut ignore_progress = |_| {};
    execute_network_action_with_transport_async_with_progress(
        turn,
        action,
        transport,
        &mut ignore_progress,
    )
    .await
}

/// Adapter-only fixtures supply their own authorization and test transport.
#[cfg(test)]
pub async fn execute_network_action_with_transport_async_with_progress<
    T: AsyncProviderHttpTransport + ?Sized,
    F: FnMut(String) + Send,
>(
    turn: &AgentTurnRecord,
    action: &AgentAction,
    transport: &T,
    on_progress: &mut F,
) -> Result<ActionResult> {
    let plan = mez_agent::search::SearchRequest::from_action(action)
        .map(|request| mez_agent::search::SearchExecutionPlan::installed_ddg(&request, 0))
        .transpose()
        .map_err(|error| MezError::invalid_args(error.to_string()))?;
    execute_planned_network_action(turn, action, plan.as_ref(), transport, on_progress, None).await
}

/// Executes an admitted network action while publishing safe cumulative
/// presentation source snapshots. Search requires a request-bound plan.
///
/// Progress remains presentation-only: callers retain sole authority over its
/// attempt fencing and final action-result settlement.
pub(crate) async fn execute_planned_network_action<
    T: AsyncProviderHttpTransport + ?Sized,
    F: FnMut(String) + Send,
>(
    turn: &AgentTurnRecord,
    action: &AgentAction,
    search_plan: Option<&mez_agent::search::SearchExecutionPlan>,
    transport: &T,
    on_progress: &mut F,
    metrics: Option<&std::sync::OnceLock<SearchExchangeMetrics>>,
) -> Result<ActionResult> {
    match &action.payload {
        AgentActionPayload::FetchUrl { url, max_bytes, .. } => {
            execute_fetch_url_action(turn, action, transport, url, *max_bytes, on_progress).await
        }
        AgentActionPayload::WebSearch { .. } => {
            let plan = search_plan
                .ok_or_else(|| MezError::conflict("search execution has no admitted plan"))?;
            execute_web_search_action(turn, action, transport, plan, on_progress, metrics).await
        }
        _ => Err(MezError::invalid_args(
            "network executor requires a network-backed action",
        )),
    }
}

async fn execute_fetch_url_action<T: AsyncProviderHttpTransport + ?Sized>(
    turn: &AgentTurnRecord,
    action: &AgentAction,
    transport: &T,
    url: &str,
    max_bytes: Option<u64>,
    on_progress: &mut (impl FnMut(String) + Send),
) -> Result<ActionResult> {
    if let Err(message) = runtime_http_url_support_error(url) {
        return network_action_failure(
            turn,
            action,
            "unsupported_url_scheme",
            message,
            serde_json::json!({
                "url": url,
                "hint": "use shell_command for local paths or file:// URLs"
            }),
        );
    }
    let requested_limit = max_bytes.and_then(|value| usize::try_from(value).ok());
    let limit = requested_limit
        .unwrap_or(DEFAULT_FETCH_URL_MAX_BYTES)
        .min(MAX_FETCH_URL_MAX_BYTES);
    let mut observed = Vec::new();
    let mut published = String::new();
    let mut on_chunk = |chunk: Vec<u8>| {
        observed.extend_from_slice(&chunk);
        let source = safe_fetch_progress_source(&observed);
        if !source.is_empty() && source != published {
            published.clone_from(&source);
            on_progress(source);
        }
        Box::pin(async {}) as Pin<Box<dyn Future<Output = ()> + Send>>
    };
    let response =
        match send_network_get_with_body_chunks(transport, url, limit, &mut on_chunk).await {
            Ok(response) => response,
            Err(error) => {
                return network_action_failure(
                    turn,
                    action,
                    "network_request_failed",
                    error.message().to_string(),
                    serde_json::json!({
                        "url": url,
                        "error_kind": format!("{:?}", error.kind())
                    }),
                );
            }
        };
    let transport_truncated = response.completion == HttpCompletion::Truncated;
    let response = response.response;
    if !(200..=299).contains(&response.status_code) {
        return network_action_failure(
            turn,
            action,
            "network_http_error",
            format!("network request returned HTTP {}", response.status_code),
            serde_json::json!({
                "url": url,
                "status_code": response.status_code,
                "body_bytes": response.body.len()
            }),
        );
    }
    let (body, truncated) = truncate_text_to_bytes(&response.body, limit);
    let truncated = truncated || transport_truncated;
    let structured = network_action_structured_content_json(
        action,
        serde_json::Value::Null,
        serde_json::json!({
            "url": url,
            "status_code": response.status_code,
            "body_bytes": response.body.len(),
            "returned_bytes": body.len(),
            "requested_max_bytes": requested_limit,
            "max_bytes": limit,
            "hard_max_bytes": MAX_FETCH_URL_MAX_BYTES,
            "truncated": truncated
        }),
    )?;
    Ok(ActionResult::succeeded(
        turn,
        action,
        vec![body],
        Some(structured),
    ))
}

async fn execute_web_search_action<T: AsyncProviderHttpTransport + ?Sized>(
    turn: &AgentTurnRecord,
    action: &AgentAction,
    transport: &T,
    plan: &mez_agent::search::SearchExecutionPlan,
    on_progress: &mut (impl FnMut(String) + Send),
    metrics: Option<&std::sync::OnceLock<SearchExchangeMetrics>>,
) -> Result<ActionResult> {
    let request = mez_agent::search::SearchRequest::from_action(action)
        .ok_or_else(|| MezError::invalid_args("search execution requires a search action"))?;
    let url = plan
        .ddg_url(&request)
        .map_err(|_| MezError::conflict("search request does not match the admitted plan"))?;
    let evidence = plan
        .public_evidence()
        .map_err(|error| MezError::invalid_state(error.to_string()))?;
    let structured = |response: serde_json::Value| {
        serde_json::json!({
            "kind": action.action_type(),
            "search_plan": evidence,
            "approval": null,
            "response": response,
        })
        .to_string()
    };
    let failure = |code, message: String, response| -> Result<ActionResult> {
        let mut result = ActionResult::failed(turn, action, ActionStatus::Failed, code, message)?;
        result.structured_content_json = Some(structured(response));
        Ok(result)
    };
    let started = std::time::Instant::now();
    let exchange =
        super::search::execute_legacy_ddg(transport, &request, &url, plan.limits(), on_progress)
            .await;
    if let Some(metrics) = metrics {
        use super::search::SearchExchangeError;
        let mut observation = SearchExchangeMetrics {
            elapsed_ms: u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
            status_code: None,
            body_bytes: None,
            returned_bytes: None,
            returned_results: None,
            truncated: None,
        };
        match &exchange {
            Ok(response) => {
                observation.status_code = Some(response.status_code);
                observation.body_bytes = Some(response.body_bytes);
                observation.returned_bytes = Some(response.returned_bytes);
                observation.returned_results = Some(response.result.hits.len());
                observation.truncated = Some(response.result.truncated);
            }
            Err(SearchExchangeError::Http {
                status_code,
                body_bytes,
            }) => {
                observation.status_code = Some(*status_code);
                observation.body_bytes = Some(*body_bytes);
            }
            Err(SearchExchangeError::Unusable {
                status_code,
                body_bytes,
                returned_bytes,
                html_truncated,
                ..
            }) => {
                observation.status_code = Some(*status_code);
                observation.body_bytes = Some(*body_bytes);
                observation.returned_bytes = Some(*returned_bytes);
                observation.truncated = Some(*html_truncated);
            }
            Err(SearchExchangeError::Transport(_)) => {}
        }
        // This publication is exchange evidence, never an actor settlement.
        let _ = metrics.set(observation);
    }
    let response = match exchange {
        Ok(response) => response,
        Err(super::search::SearchExchangeError::Transport(error)) => {
            return failure(
                "network_request_failed",
                "web search did not complete its HTTP exchange".to_string(),
                serde_json::json!({
                    "error_kind": format!("{:?}", error.kind())
                }),
            );
        }
        Err(super::search::SearchExchangeError::Http {
            status_code,
            body_bytes,
        }) => {
            return failure(
                "network_http_error",
                format!("web search returned HTTP {status_code}"),
                serde_json::json!({ "status_code": status_code, "body_bytes": body_bytes }),
            );
        }
        Err(super::search::SearchExchangeError::Unusable {
            status_code,
            body_bytes,
            returned_bytes,
            html_truncated,
            outcome,
        }) => {
            return failure(
                "network_search_unusable_response",
                "web search provider did not supply usable completed results; use an available source or report this limitation rather than treating it as zero results".to_string(),
                serde_json::json!({
                    "status_code": status_code,
                    "body_bytes": body_bytes,
                    "returned_bytes": returned_bytes,
                    "html_truncated": html_truncated,
                    "outcome": outcome,
                    "hint": "no automatic retry, fallback, or provider switch was performed"
                }),
            );
        }
    };
    let results = response.result.render_text();
    let mut content = if results.trim().is_empty() {
        // A zero output cap is not evidence of a provider's empty search.
        "No web result entries were requested (max_results = 0).".to_string()
    } else {
        results
    };
    if request.recency_days.is_some() {
        content.push_str("\n[mez: recency filtering is best-effort for this backend]");
    }
    let structured = structured(serde_json::json!({
            "status_code": response.status_code,
            "body_bytes": response.body_bytes,
            "returned_bytes": response.returned_bytes,
            "html_truncated": response.result.truncated,
            "outcome": "completed_results",
            "returned_results": response.result.hits.len(),
            "max_results": response.result.effective_count,
            "recency_days": request.recency_days
    }));
    Ok(ActionResult::succeeded(
        turn,
        action,
        vec![content],
        Some(structured),
    ))
}

fn runtime_http_url_support_error(url: &str) -> std::result::Result<(), String> {
    let lowercase = url.trim().to_ascii_lowercase();
    if lowercase.starts_with("http://") || lowercase.starts_with("https://") {
        Ok(())
    } else {
        Err("fetch_url supports only http:// or https:// URLs; use shell_command for local paths or file:// URLs".to_string())
    }
}

/// Sends one bounded network request while forwarding retained body chunks.
async fn send_network_get_with_body_chunks<T: AsyncProviderHttpTransport + ?Sized>(
    transport: &T,
    url: &str,
    max_response_bytes: usize,
    on_chunk: &mut (dyn FnMut(Vec<u8>) -> Pin<Box<dyn Future<Output = ()> + Send>> + Send),
) -> ProviderHttpResult<HttpExchangeResponse> {
    let mut headers = BTreeMap::new();
    headers.insert("user-agent".to_string(), "mez".to_string());
    let request = ProviderHttpRequest {
        method: "GET".to_string(),
        url: url.to_string(),
        headers,
        body: String::new(),
        timeouts: mez_agent::ProviderHttpTimeouts::from_total(NETWORK_ACTION_TIMEOUT_MS),
        max_response_bytes: Some(max_response_bytes),
    };
    transport
        .send_async_with_body_chunks(&request, on_chunk)
        .await
}

/// Returns valid text from a cumulative byte prefix without exposing HTML.
fn safe_fetch_progress_source(bytes: &[u8]) -> String {
    let valid = match std::str::from_utf8(bytes) {
        Ok(value) => value,
        Err(error) if error.error_len().is_none() => {
            std::str::from_utf8(&bytes[..error.valid_up_to()]).unwrap_or("")
        }
        Err(_) => return String::new(),
    };
    let trimmed = valid.trim_start();
    if trimmed.starts_with('<') || trimmed.contains("<html") || trimmed.contains("<HTML") {
        return String::new();
    }
    valid.to_string()
}

fn network_action_failure(
    turn: &AgentTurnRecord,
    action: &AgentAction,
    code: &str,
    message: impl Into<String>,
    response: serde_json::Value,
) -> Result<ActionResult> {
    let mut result = ActionResult::failed(turn, action, ActionStatus::Failed, code, message)?;
    result.structured_content_json = Some(network_action_structured_content_json(
        action,
        serde_json::Value::Null,
        response,
    )?);
    Ok(result)
}

/// Applies the legacy UTF-8 body cap and notice accounting shared by network
/// actions. The notice is intentionally outside the retained-byte cap.
pub(super) fn truncate_text_to_bytes(value: &str, limit: usize) -> (String, bool) {
    if value.len() <= limit {
        return (value.to_string(), false);
    }
    let mut end = limit;
    while end > 0 && !value.is_char_boundary(end) {
        end -= 1;
    }
    let mut truncated = value[..end].to_string();
    truncated.push_str(&format!("\n[mez: output truncated at {limit} bytes]"));
    (truncated, true)
}
