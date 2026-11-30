//! Concrete Chat Completions driver.
//!
//! This module owns the wire-driving decision path: it builds the chat request,
//! chooses streaming or unary, decodes the response, asks the dialect for a
//! retry and issues the second exchange. Admission, observed usage and
//! retirement settlement stay with the caller through `AttemptMonitor` and
//! `AttemptCustody`.

use crate::chat_dialect::ChatCompletionsDialect;
use crate::custody::{AttemptCustody, AttemptMonitor, ObservedFuture, WireCustody};
use crate::error::{InferenceError, Result};
use crate::exchange::{ExchangeFuture, send_streaming_exchange, send_unary_exchange};
use crate::progress::SseProgressForwarder;
use mez_agent::{ModelRequest, ModelResponse, ProviderHttpResponse};
use mez_http::AsyncProviderHttpTransport;
use serde_json::Value;
use std::collections::BTreeMap;
use std::future::Future;
use std::pin::Pin;

/// Everything the driver needs from its caller beyond the request itself.
pub struct ChatDriver<'a, D, T> {
    /// Per-wire dialect shaping the request and response.
    pub dialect: &'a D,
    /// Bounded transport that performs the send.
    pub transport: &'a T,
    /// Bearer credential, already selected by the caller.
    pub api_key: Option<&'a str>,
    /// Provider identity used for request matching and diagnostics.
    pub provider_id: &'a str,
    /// Concrete endpoint chosen by the caller.
    pub endpoint: &'a str,
    /// Non-secret routing headers supplied by the caller.
    pub extra_headers: &'a BTreeMap<String, String>,
    /// Whether the caller asked for a streaming response.
    pub stream: bool,
    /// Total per-send timeout in milliseconds.
    pub timeout_ms: u64,
}

/// Custody handed to one exchange, present only when the caller accounts for it.
enum CustodyChoice<'a> {
    Attempt(&'a (dyn AttemptCustody + 'a)),
    None,
}

impl WireCustody for CustodyChoice<'_> {
    fn authorize<'a>(&'a self) -> ObservedFuture<'a, Result<()>> {
        match self {
            Self::Attempt(custody) => custody.authorize(),
            Self::None => Box::pin(async { Ok(()) }),
        }
    }

    fn observe<'a>(&'a self, future: ExchangeFuture<'a>) -> ExchangeFuture<'a> {
        match self {
            Self::Attempt(custody) => custody.observe(future),
            Self::None => future,
        }
    }
}

/// Builds one provider status failure with sanitized failure metadata.
pub fn status_error<D: ChatCompletionsDialect>(
    dialect: &D,
    surface: &str,
    response: &ProviderHttpResponse,
) -> InferenceError {
    let mut failure = serde_json::from_str::<Value>(
        &dialect.provider_failure_json(Some(response.status_code), &response.body),
    )
    .unwrap_or_else(|_| Value::Object(serde_json::Map::new()));
    if let Some(retry_after) = response
        .headers
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case("retry-after"))
        .map(|(_, value)| value.trim())
        .filter(|value| !value.is_empty())
        && let Some(object) = failure.as_object_mut()
    {
        object.insert(
            "retry_after".to_string(),
            Value::String(retry_after.chars().take(128).collect()),
        );
    }
    InferenceError::invalid_state(format!(
        "{} {surface} API returned status {}: {}",
        dialect.provider_label(),
        response.status_code,
        dialect.provider_error_detail(&response.body)
    ))
    .with_provider_failure_json(failure.to_string())
}

/// Merges the first attempt's usage into the retry response that produced it.
pub fn merge_retry_usage(mut retry: ModelResponse, previous: ModelResponse) -> ModelResponse {
    retry.latest_request_usage = Some(retry.usage);
    retry.usage.add_assign(previous.usage);
    if retry.quota_usage.is_empty() {
        retry.quota_usage = previous.quota_usage;
    }
    retry
}

/// Drives one concrete Chat Completions request through decode and retry.
pub fn drive_chat_request<'a, D, T>(
    driver: ChatDriver<'a, D, T>,
    request: &'a ModelRequest,
    progress: Option<tokio::sync::mpsc::Sender<mez_agent::StreamingSayEvent>>,
    monitor: Option<&'a (dyn AttemptMonitor + 'a)>,
) -> Pin<Box<dyn Future<Output = Result<ModelResponse>> + Send + 'a>>
where
    D: ChatCompletionsDialect + 'a,
    T: AsyncProviderHttpTransport + 'a,
{
    Box::pin(async move {
        if request.provider != driver.provider_id {
            return Err(InferenceError::invalid_args(format!(
                "{} provider received a request for a different provider",
                driver.dialect.provider_label()
            )));
        }
        let mut http_request = driver.dialect.build_chat_request(
            request,
            driver.api_key,
            driver.endpoint,
            driver.stream,
            driver.timeout_ms,
        )?;
        http_request.headers.extend(
            driver
                .extra_headers
                .iter()
                .map(|(name, value)| (name.clone(), value.clone())),
        );
        let effective_stream = driver.dialect.effective_stream(request, driver.stream);
        let mut stream_decoder = if effective_stream {
            driver.dialect.stream_decoder(request)?
        } else {
            None
        };
        let mut forwarding = SseProgressForwarder::<InferenceError>::default();
        let custody = match monitor {
            Some(monitor) => monitor.begin_attempt(request, 1, None).await?,
            None => None,
        };
        let response_result = {
            let choice = match custody.as_deref() {
                Some(custody) => CustodyChoice::Attempt(custody),
                None => CustodyChoice::None,
            };
            if let Some(decoder) = stream_decoder.as_mut() {
                let mut on_event = |event| {
                    forwarding.on_event(
                        &event,
                        |event| {
                            let result = decoder.push_event(event);
                            if let Some(custody) = custody.as_deref() {
                                custody.update_presence(
                                    decoder.reported_usage(),
                                    decoder.reported_usage_presence(),
                                );
                                if decoder.terminal_usage_regressed() {
                                    custody.refuse(
                                        decoder.reported_usage(),
                                        decoder.reported_usage_presence(),
                                    )?;
                                }
                            }
                            result
                        },
                        progress.clone(),
                    )
                };
                send_streaming_exchange(driver.transport, &http_request, &mut on_event, &choice)
                    .await
            } else {
                send_unary_exchange(driver.transport, &http_request, &choice).await
            }
        };
        let response_usage = response_result
            .as_ref()
            .ok()
            .and_then(|response| driver.dialect.response_usage(&response.body));
        if let Some((usage, presence)) = response_usage
            && let Some(custody) = custody.as_deref()
        {
            custody.update_reported(usage, presence);
            if let Ok(response) = &response_result
                && (200..300).contains(&response.status_code)
                && let Some(terminal) = driver.dialect.terminal_response_usage(&response.body)
            {
                custody
                    .finalize(usage, presence, terminal)
                    .map_err(|error| error.with_provider_incurred_usage(usage))?;
            }
        }
        let incurred_usage = response_usage.map(|(usage, _)| usage).or_else(|| {
            stream_decoder
                .as_ref()
                .map(|decoder| decoder.reported_usage())
        });
        let retain_usage = |error: InferenceError| match incurred_usage {
            Some(usage) => error.with_provider_incurred_usage(usage),
            None => error,
        };
        let reported_usage = custody
            .as_deref()
            .and_then(|custody| custody.reported_evidence());
        let response = match response_result {
            Ok(response) => response,
            Err(error) => {
                let result = Err(retain_usage(error));
                if let Some(monitor) = monitor {
                    monitor
                        .observe_attempt(request, 1, None, reported_usage, &result)
                        .await;
                }
                return result;
            }
        };
        if (200..300).contains(&response.status_code)
            && response_usage.is_none()
            && let (Some(decoder), Some(custody)) = (stream_decoder.as_ref(), custody.as_deref())
            && !decoder.terminal_usage_regressed()
            && let Some(terminal) = decoder.terminal_usage()
        {
            custody
                .finalize(
                    decoder.reported_usage(),
                    decoder.reported_usage_presence(),
                    terminal,
                )
                .map_err(|error| error.with_provider_incurred_usage(decoder.reported_usage()))?;
        }
        if !(200..300).contains(&response.status_code) {
            let result = Err(retain_usage(status_error(
                driver.dialect,
                "Chat Completions",
                &response,
            )));
            if let Some(monitor) = monitor {
                monitor
                    .observe_attempt(request, 1, None, reported_usage, &result)
                    .await;
            }
            return result;
        }
        if let Some(error) = forwarding.take_error() {
            let result = Err(retain_usage(error));
            if let Some(monitor) = monitor {
                monitor
                    .observe_attempt(request, 1, None, reported_usage, &result)
                    .await;
            }
            return result;
        }
        let parsed_result = if let Some(decoder) = stream_decoder {
            decoder.finish(response.headers, request, driver.provider_id)
        } else {
            driver.dialect.parse_chat_response(
                response,
                request,
                driver.provider_id,
                effective_stream,
            )
        };
        let mut parsed = match parsed_result {
            Ok(parsed) => parsed,
            Err(error) => {
                let result = Err(retain_usage(error));
                if let Some(monitor) = monitor {
                    monitor
                        .observe_attempt(request, 1, None, reported_usage, &result)
                        .await;
                }
                return result;
            }
        };
        let retry = match driver.dialect.build_retry_chat_request(
            request,
            driver.api_key,
            driver.endpoint,
            driver.stream,
            driver.timeout_ms,
            &parsed,
        ) {
            Ok(retry) => retry,
            Err(error) => {
                if let Some(monitor) = monitor {
                    let first_result = Ok(parsed);
                    monitor
                        .observe_attempt(request, 1, None, reported_usage, &first_result)
                        .await;
                }
                return Err(error);
            }
        };
        let Some(retry) = retry else {
            let result = driver
                .dialect
                .require_action_batch(parsed, request)
                .map_err(retain_usage);
            if let Some(monitor) = monitor {
                let observed = match &result {
                    Ok(response) => Ok(response.clone()),
                    Err(error) => Err(error.clone()),
                };
                monitor
                    .observe_attempt(request, 1, None, reported_usage, &observed)
                    .await;
            }
            return result;
        };
        if let Some(monitor) = monitor {
            let first_result = Ok(parsed.clone());
            monitor
                .observe_attempt(request, 1, None, reported_usage, &first_result)
                .await;
            if monitor.required_delivery_failed() {
                return Err(InferenceError::invalid_state(
                    "provider observation acknowledgment unavailable",
                )
                .with_provider_incurred_usage(parsed.usage));
            }
        }
        let mut retry_request = retry.request;
        retry_request.headers.extend(
            driver
                .extra_headers
                .iter()
                .map(|(name, value)| (name.clone(), value.clone())),
        );
        let retry_custody = match monitor {
            Some(monitor) => monitor
                .begin_attempt(request, 2, Some("provider_forced_maap"))
                .await
                .map_err(|error| error.with_provider_incurred_usage(parsed.usage))?,
            None => None,
        };
        let retry_response = {
            let choice = match retry_custody.as_deref() {
                Some(custody) => CustodyChoice::Attempt(custody),
                None => CustodyChoice::None,
            };
            send_unary_exchange(driver.transport, &retry_request, &choice).await
        };
        let retry_response = match retry_response {
            Ok(response) => response,
            Err(error) => {
                let result = Err(error);
                if let Some(monitor) = monitor {
                    monitor
                        .observe_attempt(request, 2, Some("provider_forced_maap"), None, &result)
                        .await;
                }
                return result;
            }
        };
        let retry_usage = driver.dialect.response_usage(&retry_response.body);
        if let Some((usage, presence)) = retry_usage
            && let Some(custody) = retry_custody.as_deref()
        {
            custody.update_reported(usage, presence);
            if (200..300).contains(&retry_response.status_code)
                && let Some(terminal) = driver.dialect.terminal_response_usage(&retry_response.body)
            {
                custody
                    .finalize(usage, presence, terminal)
                    .map_err(|error| error.with_provider_incurred_usage(usage))?;
            }
        }
        let retain_retry_usage = |error: InferenceError| match retry_usage {
            Some((usage, _)) => error.with_provider_incurred_usage(usage),
            None => error,
        };
        if !(200..300).contains(&retry_response.status_code) {
            let result = Err(retain_retry_usage(status_error(
                driver.dialect,
                "Chat Completions",
                &retry_response,
            )));
            if let Some(monitor) = monitor {
                monitor
                    .observe_attempt(
                        request,
                        2,
                        Some("provider_forced_maap"),
                        retry_usage,
                        &result,
                    )
                    .await;
            }
            return result;
        }
        let retry_result = driver.dialect.parse_chat_response(
            retry_response,
            request,
            driver.provider_id,
            retry.stream,
        );
        let retry_parsed = match retry_result {
            Ok(parsed) => parsed,
            Err(error) => {
                let result = Err(retain_retry_usage(error));
                if let Some(monitor) = monitor {
                    monitor
                        .observe_attempt(
                            request,
                            2,
                            Some("provider_forced_maap"),
                            retry_usage,
                            &result,
                        )
                        .await;
                }
                return result;
            }
        };
        parsed = merge_retry_usage(retry_parsed, parsed);
        let result = driver
            .dialect
            .require_action_batch(parsed, request)
            .map_err(retain_retry_usage);
        if let Some(monitor) = monitor {
            monitor
                .observe_attempt(
                    request,
                    2,
                    Some("provider_forced_maap"),
                    retry_usage,
                    &result,
                )
                .await;
        }
        result
    })
}
