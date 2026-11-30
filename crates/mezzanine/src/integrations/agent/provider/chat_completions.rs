//! Provider-neutral Chat Completions transport shell.
//!
//! This module owns the shared Chat Completions provider mechanics: bearer
//! credential storage, provider identity guards, endpoint/timeout/stream
//! settings, HTTP dispatch, status-code wrapping, model-list execution, and
//! retry accounting. Provider-specific wire shape and policy are delegated to a
//! `ChatCompletionsDialect` implementation so DeepSeek behavior does not become
//! the default for every OpenAI-compatible backend.

#[cfg(test)]
use super::ModelProvider;
use super::{
    AsyncModelProvider, DEFAULT_PROVIDER_TIMEOUT_MS, ExposeSecret, MezError, ModelRequest,
    ModelResponse, ProviderHttpRequest, ProviderHttpResponse, ProviderModelCatalog,
    ProviderWireObservationContext, Result, SecretString, parse_openai_models_http_body,
    provider_quota_usage_from_headers, validate_non_empty,
};
use crate::integrations::http::AsyncProviderHttpTransport;
#[cfg(test)]
use crate::integrations::http::ProviderHttpTransport;
use mez_agent::provider_catalog_reasoning_levels;
use serde_json::Value;
use std::collections::BTreeMap;
use std::future::Future;
use std::pin::Pin;

/// Pre-authorized custody for one wire attempt.
///
/// The product admits the attempt and captures the retirement owner before the
/// leaf is asked to issue the exchange; the leaf then hands the concrete send
/// future back here so settlement stays in product.
pub use mez_inference::chat_dialect::ChatCompletionsDialect;

/// Keeps the product refusal while transferring the leaf expense record.
///
/// Presence comes from the leaf explicit-usage record, never from counters:
/// a reasoning-only or cache-only report is still real expense.
fn prefer_product_error(product: MezError, leaf: &mez_inference::InferenceError) -> MezError {
    match (
        leaf.explicit_incurred_usage(),
        product.explicit_provider_incurred_usage(),
    ) {
        (Some(usage), None) => product.with_provider_incurred_usage(usage),
        _ => product,
    }
}

#[cfg(test)]
impl<T: AsyncProviderHttpTransport>
    ChatCompletionsProvider<T, mez_inference::openai_chat_completions::OpenAiChatCompletionsDialect>
{
    /// Exercise the real dialect option; the shell stream flag does not override it.
    pub(crate) fn with_streaming_options_for_test(mut self, stream: bool) -> Result<Self> {
        self.dialect =
            mez_inference::openai_chat_completions::OpenAiChatCompletionsDialect::from_provider_options(
                &BTreeMap::from([(
                    "streaming".into(),
                    if stream { "enabled" } else { "disabled" }.into(),
                )]),
            )?;
        Ok(self)
    }
}

/// Carries shared Chat Completions provider state.
#[derive(Debug, Clone)]
pub struct ChatCompletionsProvider<T, D> {
    pub(in crate::integrations::agent) api_key: Option<SecretString>,
    pub(in crate::integrations::agent) provider_id: String,
    pub(in crate::integrations::agent) endpoint: String,
    pub(in crate::integrations::agent) extra_headers: BTreeMap<String, String>,
    pub(in crate::integrations::agent) stream: bool,
    pub(in crate::integrations::agent) timeout_ms: u64,
    pub(in crate::integrations::agent) transport: T,
    dialect: D,
}

impl<T, D> ChatCompletionsProvider<T, D>
where
    D: ChatCompletionsDialect,
{
    /// Creates a new Chat Completions provider with the given API key.
    pub fn new(api_key: impl Into<SecretString>, transport: T) -> Result<Self> {
        let api_key = api_key.into();
        let dialect = D::default();
        validate_non_empty(dialect.credential_label(), api_key.expose_secret())?;
        Self::with_optional_auth_and_dialect(Some(api_key), transport, dialect)
    }

    /// Creates a Chat Completions provider without bearer authentication.
    pub fn without_auth(transport: T) -> Result<Self> {
        Self::with_optional_auth(None, transport)
    }

    /// Creates a Chat Completions provider with optional bearer authentication.
    pub fn with_optional_auth(api_key: Option<SecretString>, transport: T) -> Result<Self> {
        Self::with_optional_auth_and_dialect(api_key, transport, D::default())
    }

    /// Creates a Chat Completions provider with an explicit dialect instance.
    pub(in crate::integrations::agent) fn with_optional_auth_and_dialect(
        api_key: Option<SecretString>,
        transport: T,
        dialect: D,
    ) -> Result<Self> {
        if let Some(api_key) = api_key.as_ref() {
            validate_non_empty(dialect.credential_label(), api_key.expose_secret())?;
        }
        Ok(Self {
            api_key,
            provider_id: dialect.default_provider_id().to_string(),
            endpoint: dialect.default_chat_endpoint().to_string(),
            extra_headers: BTreeMap::new(),
            stream: false,
            timeout_ms: DEFAULT_PROVIDER_TIMEOUT_MS,
            transport,
            dialect,
        })
    }

    /// Returns the configured provider id guarded by this provider instance.
    pub fn provider_id(&self) -> &str {
        &self.provider_id
    }

    /// Returns whether this provider will stream one concrete request.
    pub(crate) fn streams_request(&self, request: &ModelRequest) -> bool {
        self.dialect.effective_stream(request, self.stream)
    }

    /// Overrides the runtime provider identity accepted by request guards.
    pub fn with_provider_id(mut self, provider_id: impl Into<String>) -> Result<Self> {
        let provider_id = provider_id.into();
        validate_non_empty("provider id", &provider_id)?;
        self.provider_id = provider_id;
        Ok(self)
    }

    /// Enables or disables streaming for this provider.
    #[cfg(test)]
    pub fn with_stream(mut self, stream: bool) -> Self {
        self.stream = stream;
        self
    }

    /// Overrides the default endpoint URL for this provider.
    pub fn with_endpoint(mut self, endpoint: impl Into<String>) -> Self {
        self.endpoint = endpoint.into();
        self
    }

    /// Adds non-secret provider routing headers to every request and catalog lookup.
    pub fn with_extra_headers(mut self, extra_headers: BTreeMap<String, String>) -> Result<Self> {
        for (name, value) in &extra_headers {
            validate_non_empty("Chat Completions provider extra header name", name)?;
            validate_non_empty("Chat Completions provider extra header value", value)?;
        }
        self.extra_headers = extra_headers;
        Ok(self)
    }

    /// Sets the request timeout in milliseconds.
    pub fn with_timeout(mut self, timeout_ms: u64) -> Self {
        self.timeout_ms = timeout_ms;
        self
    }

    /// Derives this provider's chat endpoint from a configured base URL.
    pub fn chat_endpoint_for_base_url(&self, base_url: &str) -> Result<String> {
        self.dialect
            .chat_endpoint_for_base_url(base_url)
            .map_err(MezError::from)
    }

    /// Returns the bearer credential as a borrowed secret string.
    fn api_key_secret(&self) -> Option<&str> {
        self.api_key.as_ref().map(|api_key| api_key.expose_secret())
    }

    /// Adds provider-owned non-secret routing headers without replacing wire headers.
    fn apply_extra_headers(&self, request: &mut ProviderHttpRequest) {
        request.headers.extend(
            self.extra_headers
                .iter()
                .map(|(name, value)| (name.clone(), value.clone())),
        );
    }

    /// Builds a provider-identity mismatch error for this dialect.
    /// Merges the first attempt usage into the retry response that produced it.
    #[cfg(test)]
    fn merge_retry_usage(&self, retry: ModelResponse, previous: ModelResponse) -> ModelResponse {
        mez_inference::driver::merge_retry_usage(retry, previous)
    }

    fn provider_mismatch_error(&self) -> MezError {
        MezError::invalid_args(format!(
            "{} provider received a request for a different provider",
            self.dialect.provider_label()
        ))
    }

    /// Builds a provider status-code error with sanitized failure metadata.
    fn provider_status_error(&self, surface: &str, response: &ProviderHttpResponse) -> MezError {
        let mut failure = serde_json::from_str::<Value>(
            &self
                .dialect
                .provider_failure_json(Some(response.status_code), &response.body),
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
        MezError::invalid_state(format!(
            "{} {surface} API returned status {}: {}",
            self.dialect.provider_label(),
            response.status_code,
            self.dialect.provider_error_detail(&response.body)
        ))
        .with_provider_failure_json(failure.to_string())
    }

    /// Parses a successful model catalog response into shared catalog metadata.
    fn model_catalog_from_response(
        &self,
        response: ProviderHttpResponse,
    ) -> Result<ProviderModelCatalog> {
        let models = parse_openai_models_http_body(&response.body)?;
        let reasoning_levels = provider_catalog_reasoning_levels(&models);
        let quota_usage = provider_quota_usage_from_headers(&response.headers);
        Ok(ProviderModelCatalog {
            provider: self.provider_id().to_string(),
            source: "provider".to_string(),
            models,
            reasoning_levels,
            quota_usage,
        })
    }
}

#[cfg(test)]
impl<T, D> ModelProvider for ChatCompletionsProvider<T, D>
where
    T: ProviderHttpTransport,
    D: ChatCompletionsDialect,
{
    fn provider_id(&self) -> &str {
        self.provider_id()
    }

    fn api_compatibility(&self) -> mez_agent::ProviderApiCompatibility {
        self.dialect.api_compatibility()
    }

    fn list_models(&self) -> Result<ProviderModelCatalog> {
        let mut http_request = self.dialect.build_models_request(
            self.api_key_secret(),
            &self.endpoint,
            self.timeout_ms,
        )?;
        self.apply_extra_headers(&mut http_request);
        let response = self.transport.send(&http_request)?;
        if !(200..300).contains(&response.status_code) {
            return Err(self.provider_status_error("Models", &response));
        }
        self.model_catalog_from_response(response)
    }

    fn send_request(&self, request: &ModelRequest) -> Result<ModelResponse> {
        if request.provider != ModelProvider::provider_id(self) {
            return Err(self.provider_mismatch_error());
        }
        let mut http_request = self.dialect.build_chat_request(
            request,
            self.api_key_secret(),
            &self.endpoint,
            self.stream,
            self.timeout_ms,
        )?;
        self.apply_extra_headers(&mut http_request);
        let response = self.transport.send(&http_request)?;
        if !(200..300).contains(&response.status_code) {
            return Err(self.provider_status_error("Chat Completions", &response));
        }
        let mut parsed = self.dialect.parse_chat_response(
            response,
            request,
            ModelProvider::provider_id(self),
            self.dialect.effective_stream(request, self.stream),
        )?;
        if let Some(retry) = self.dialect.build_retry_chat_request(
            request,
            self.api_key_secret(),
            &self.endpoint,
            self.stream,
            self.timeout_ms,
            &parsed,
        )? {
            let mut retry_request = retry.request;
            self.apply_extra_headers(&mut retry_request);
            let retry_response = self.transport.send(&retry_request)?;
            if !(200..300).contains(&retry_response.status_code) {
                return Err(self.provider_status_error("Chat Completions", &retry_response));
            }
            let retry_parsed = self.dialect.parse_chat_response(
                retry_response,
                request,
                ModelProvider::provider_id(self),
                retry.stream,
            )?;
            parsed = self.merge_retry_usage(retry_parsed, parsed);
        }
        self.dialect
            .require_action_batch(parsed, request)
            .map_err(MezError::from)
    }
}

impl<T, D> AsyncModelProvider for ChatCompletionsProvider<T, D>
where
    T: AsyncProviderHttpTransport,
    D: ChatCompletionsDialect,
{
    fn provider_id(&self) -> &str {
        self.provider_id()
    }

    fn api_compatibility(&self) -> mez_agent::ProviderApiCompatibility {
        self.dialect.api_compatibility()
    }

    fn cache_namespace(&self) -> String {
        super::provider_cache_namespace(self.provider_id(), &self.endpoint)
    }

    fn prepare_request_prefix_extension(
        &self,
        request: &mut ModelRequest,
        previous: Option<&ModelRequest>,
    ) -> Result<()> {
        self.dialect
            .prepare_request_prefix_extension(
                request,
                previous,
                &self.cache_namespace(),
                self.stream,
            )
            .map_err(MezError::from)
    }

    fn list_models_async<'a>(
        &'a self,
    ) -> Pin<Box<dyn Future<Output = Result<ProviderModelCatalog>> + Send + 'a>> {
        Box::pin(async move {
            let mut http_request = self.dialect.build_models_request(
                self.api_key_secret(),
                &self.endpoint,
                self.timeout_ms,
            )?;
            self.apply_extra_headers(&mut http_request);
            let response = self.transport.send_async(&http_request).await?;
            if !(200..300).contains(&response.status_code) {
                return Err(self.provider_status_error("Models", &response));
            }
            self.model_catalog_from_response(response)
        })
    }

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
        self.send_request_async_with_progress_and_observation(request, progress, None)
    }

    fn send_request_async_with_progress_and_observation<'a>(
        &'a self,
        request: &'a ModelRequest,
        progress: Option<tokio::sync::mpsc::Sender<mez_agent::StreamingSayEvent>>,
        observation: Option<ProviderWireObservationContext<'a>>,
    ) -> Pin<Box<dyn Future<Output = Result<ModelResponse>> + Send + 'a>> {
        Box::pin(async move {
            if request.provider != AsyncModelProvider::provider_id(self) {
                return Err(self.provider_mismatch_error());
            }
            let monitor = observation
                .as_ref()
                .map(super::chat_driver_adapter::ObservationMonitor::new);
            let driven = mez_inference::driver::drive_chat_request(
                mez_inference::driver::ChatDriver {
                    dialect: &self.dialect,
                    transport: &self.transport,
                    api_key: self.api_key_secret(),
                    provider_id: AsyncModelProvider::provider_id(self),
                    endpoint: self.endpoint.as_str(),
                    extra_headers: &self.extra_headers,
                    stream: self.stream,
                    timeout_ms: self.timeout_ms,
                },
                request,
                progress,
                monitor
                    .as_ref()
                    .map(|monitor| monitor as &dyn mez_inference::custody::AttemptMonitor),
            )
            .await;
            match driven {
                Ok(response) => Ok(response),
                Err(error) => Err(
                    match monitor
                        .as_ref()
                        .and_then(|monitor| monitor.take_product_error())
                    {
                        Some(product) => prefer_product_error(product, &error),
                        None => MezError::from(error),
                    },
                ),
            }
        })
    }
}

#[cfg(test)]
mod prefer_product_error_tests {
    use super::prefer_product_error;
    use crate::error::MezError;

    #[test]
    fn transfers_a_reasoning_only_leaf_expense_record() {
        let usage = mez_agent::ModelTokenUsage {
            reasoning_tokens: 7,
            ..Default::default()
        };
        let leaf = mez_inference::error::InferenceError::invalid_state("refused")
            .with_provider_incurred_usage(usage);
        let merged = prefer_product_error(MezError::invalid_state("refusal"), &leaf);
        assert_eq!(merged.provider_incurred_usage().reasoning_tokens, 7);
        assert_eq!(merged.provider_incurred_usage().input_tokens, 0);
    }

    #[test]
    fn keeps_a_product_error_that_already_carries_expense() {
        let leaf_usage = mez_agent::ModelTokenUsage {
            reasoning_tokens: 7,
            ..Default::default()
        };
        let leaf = mez_inference::error::InferenceError::invalid_state("refused")
            .with_provider_incurred_usage(leaf_usage);
        let product_usage = mez_agent::ModelTokenUsage {
            input_tokens: 10,
            ..Default::default()
        };
        let product =
            MezError::invalid_state("refusal").with_provider_incurred_usage(product_usage);
        let merged = prefer_product_error(product, &leaf);
        assert_eq!(merged.provider_incurred_usage().input_tokens, 10);
        assert_eq!(merged.provider_incurred_usage().reasoning_tokens, 0);
    }
}
