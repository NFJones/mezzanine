//! Provider wire error vocabulary for the inference leaf.
//!
//! This is deliberately a closed vocabulary that mirrors the classes the
//! product error type already exposes, so a dialect classifies what it observed
//! on the wire and the product maps it onto its own error type and retry
//! policy. No leaf value implies a retry decision on its own.

use std::fmt;

/// Classification of one inference failure as seen from the wire layer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InferenceErrorKind {
    /// Invalid model- or caller-authored arguments.
    InvalidArgs,
    /// Invalid provider or driver state.
    InvalidState,
    /// Invalid configuration.
    Config,
    /// A transport or operating-system I/O failure.
    Io,
    /// A conflicting operation.
    Conflict,
    /// A missing provider-side resource.
    NotFound,
    /// A forbidden provider operation.
    Forbidden,
    /// A provider rate-limit rejection.
    RateLimited,
    /// A trusted local budget owner suspended inference.
    BudgetSuspended,
    /// The dialect does not implement the requested wire feature.
    NotImplemented,
}

impl InferenceErrorKind {
    /// Stable lowercase token for diagnostics and product mapping.
    pub fn as_token(self) -> &'static str {
        match self {
            Self::InvalidArgs => "invalid_args",
            Self::InvalidState => "invalid_state",
            Self::Config => "config",
            Self::Io => "io",
            Self::Conflict => "conflict",
            Self::NotFound => "not_found",
            Self::Forbidden => "forbidden",
            Self::RateLimited => "rate_limited",
            Self::BudgetSuspended => "budget_suspended",
            Self::NotImplemented => "not_implemented",
        }
    }
}

impl From<mez_agent::provider_error::ProviderErrorKind> for InferenceErrorKind {
    fn from(kind: mez_agent::provider_error::ProviderErrorKind) -> Self {
        use mez_agent::provider_error::ProviderErrorKind as Provider;
        match kind {
            Provider::InvalidArgs => Self::InvalidArgs,
            Provider::InvalidState => Self::InvalidState,
            Provider::Config => Self::Config,
            Provider::Io => Self::Io,
            Provider::Conflict => Self::Conflict,
            Provider::NotFound => Self::NotFound,
            Provider::Forbidden => Self::Forbidden,
            Provider::RateLimited => Self::RateLimited,
            Provider::BudgetSuspended => Self::BudgetSuspended,
            Provider::NotImplemented => Self::NotImplemented,
        }
    }
}

impl From<InferenceErrorKind> for mez_agent::provider_error::ProviderErrorKind {
    fn from(kind: InferenceErrorKind) -> Self {
        use mez_agent::provider_error::ProviderErrorKind as Provider;
        match kind {
            InferenceErrorKind::InvalidArgs => Provider::InvalidArgs,
            InferenceErrorKind::InvalidState => Provider::InvalidState,
            InferenceErrorKind::Config => Provider::Config,
            InferenceErrorKind::Io => Provider::Io,
            InferenceErrorKind::Conflict => Provider::Conflict,
            InferenceErrorKind::NotFound => Provider::NotFound,
            InferenceErrorKind::Forbidden => Provider::Forbidden,
            InferenceErrorKind::RateLimited => Provider::RateLimited,
            InferenceErrorKind::BudgetSuspended => Provider::BudgetSuspended,
            InferenceErrorKind::NotImplemented => Provider::NotImplemented,
        }
    }
}

/// Bounded provider diagnostics retained by the leaf and handed to the product.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ProviderDiagnostics {
    raw_text: Option<String>,
    failure_json: Option<String>,
    incurred_usage: Option<mez_agent::ModelTokenUsage>,
    output_limit_state: Option<Box<mez_agent::ProviderOutputLimitState>>,
    action_type_diagnostic: Option<mez_agent::provider_diagnostics::ActionTypeDiagnostic>,
}

/// One inference failure with its class, message and provider diagnostics.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InferenceError {
    kind: InferenceErrorKind,
    message: String,
    diagnostics: Option<Box<ProviderDiagnostics>>,
}

impl InferenceError {
    /// Builds an error from an explicit class and message.
    pub fn new(kind: InferenceErrorKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
            diagnostics: None,
        }
    }

    /// Returns the failure class.
    pub fn kind(&self) -> InferenceErrorKind {
        self.kind
    }

    /// Returns the human-readable message.
    pub fn message(&self) -> &str {
        &self.message
    }

    /// The driver or the request was not in a usable shape.
    pub fn invalid_state(message: impl Into<String>) -> Self {
        Self::new(InferenceErrorKind::InvalidState, message)
    }

    /// The caller supplied invalid arguments.
    pub fn invalid_args(message: impl Into<String>) -> Self {
        Self::new(InferenceErrorKind::InvalidArgs, message)
    }

    /// The transport failed.
    pub fn io(message: impl Into<String>) -> Self {
        Self::new(InferenceErrorKind::Io, message)
    }

    /// The dialect does not implement the requested wire feature.
    pub fn not_implemented(message: impl Into<String>) -> Self {
        Self::new(InferenceErrorKind::NotImplemented, message)
    }

    /// Budget admission refused the attempt.
    pub fn budget_suspended(message: impl Into<String>) -> Self {
        Self::new(InferenceErrorKind::BudgetSuspended, message)
    }

    /// Attach sanitized provider response text for runtime failure handling.
    pub fn with_provider_raw_text(mut self, raw_text: impl Into<String>) -> Self {
        let raw_text = mez_agent::sanitize_provider_diagnostic_text(&raw_text.into());
        if !raw_text.is_empty() {
            self.diagnostics
                .get_or_insert_with(Default::default)
                .raw_text = Some(raw_text);
        }
        self
    }

    /// Return raw provider response text attached to this error, when present.
    pub fn provider_raw_text(&self) -> Option<&str> {
        self.diagnostics
            .as_ref()
            .and_then(|diagnostics| diagnostics.raw_text.as_deref())
    }

    /// Attach a structured provider failure object for audit diagnostics.
    pub fn with_provider_failure_json(mut self, failure_json: impl Into<String>) -> Self {
        let failure_json = mez_agent::sanitize_provider_failure_payload_json(&failure_json.into());
        if !failure_json.is_empty() {
            self.diagnostics
                .get_or_insert_with(Default::default)
                .failure_json = Some(failure_json);
        }
        self
    }

    /// Return the structured provider failure object, when one was attached.
    pub fn provider_failure_json(&self) -> Option<&str> {
        self.diagnostics
            .as_ref()
            .and_then(|diagnostics| diagnostics.failure_json.as_deref())
    }

    /// Returns the bounded MAAP action-type evidence from the response decoder.
    pub fn action_type_diagnostic(
        &self,
    ) -> Option<mez_agent::provider_diagnostics::ActionTypeDiagnostic> {
        self.diagnostics.as_ref()?.action_type_diagnostic
    }

    /// Retains total observed expense without changing failure semantics.
    pub fn with_provider_incurred_usage(mut self, usage: mez_agent::ModelTokenUsage) -> Self {
        self.diagnostics
            .get_or_insert_with(Default::default)
            .incurred_usage = Some(usage);
        self
    }

    /// Returns explicit incurred expense, otherwise the default zero counters.
    pub fn provider_incurred_usage(&self) -> mez_agent::ModelTokenUsage {
        self.diagnostics
            .as_ref()
            .and_then(|diagnostics| diagnostics.incurred_usage)
            .unwrap_or_default()
    }

    /// Returns explicit incurred expense only when the provider reported it.
    ///
    /// Absence and zero are different facts: a caller must not manufacture
    /// expense that was never observed.
    pub fn explicit_incurred_usage(&self) -> Option<mez_agent::ModelTokenUsage> {
        self.diagnostics
            .as_ref()
            .and_then(|diagnostics| diagnostics.incurred_usage)
    }

    /// Retains bounded output-limit continuation state for caller recovery.
    pub fn with_provider_output_limit_state(
        mut self,
        state: mez_agent::ProviderOutputLimitState,
    ) -> Self {
        self.diagnostics
            .get_or_insert_with(Default::default)
            .output_limit_state = Some(Box::new(state));
        self
    }

    /// Returns bounded output-limit continuation state when one was attached.
    pub fn provider_output_limit_state(&self) -> Option<&mez_agent::ProviderOutputLimitState> {
        self.diagnostics
            .as_ref()
            .and_then(|diagnostics| diagnostics.output_limit_state.as_deref())
    }
}

impl fmt::Display for InferenceError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for InferenceError {}

impl From<mez_agent::SseParseError> for InferenceError {
    fn from(error: mez_agent::SseParseError) -> Self {
        Self::invalid_state(error.message())
    }
}

impl From<mez_agent::ProviderResponseError> for InferenceError {
    fn from(error: mez_agent::ProviderResponseError) -> Self {
        let mut converted = Self::invalid_state(mez_agent::sanitize_provider_primary_error_text(
            error.message(),
        ));
        if let Some(failure_json) = error.provider_failure_json() {
            converted = converted.with_provider_failure_json(failure_json.to_string());
        }
        if let Some(raw_text) = error.provider_raw_text() {
            converted = converted.with_provider_raw_text(raw_text.to_string());
        }
        if let Some(state) = error.output_limit_state() {
            converted = converted.with_provider_output_limit_state(state.clone());
        }
        if let Some(usage) = error.incurred_usage() {
            converted = converted.with_provider_incurred_usage(usage);
        }
        converted
    }
}

impl From<mez_agent::ProviderHttpError> for InferenceError {
    fn from(error: mez_agent::ProviderHttpError) -> Self {
        use mez_agent::ProviderHttpErrorKind as Kind;
        let kind = match error.kind() {
            Kind::InvalidArgs => InferenceErrorKind::InvalidArgs,
            Kind::InvalidState => InferenceErrorKind::InvalidState,
            Kind::Io => InferenceErrorKind::Io,
            Kind::Timeout(phase) => {
                return Self::invalid_state(error.message()).with_provider_failure_json(
                    mez_agent::provider_http_timeout_failure_json(phase.as_str()),
                );
            }
        };
        Self::new(kind, error.message())
    }
}

impl From<mez_agent::ProviderMalformedOutputError> for InferenceError {
    fn from(error: mez_agent::ProviderMalformedOutputError) -> Self {
        let mut converted = Self::new(InferenceErrorKind::from(error.kind()), error.message())
            .with_provider_raw_text(error.raw_text())
            .with_provider_failure_json(error.provider_failure_json());
        if let Some(diagnostic) = error.action_type_diagnostic() {
            converted
                .diagnostics
                .get_or_insert_with(Default::default)
                .action_type_diagnostic = Some(diagnostic);
        }
        converted
    }
}

impl From<mez_agent::OpenAiChatCompletionsResponseError> for InferenceError {
    fn from(error: mez_agent::OpenAiChatCompletionsResponseError) -> Self {
        use mez_agent::OpenAiChatCompletionsResponseError as Response;
        match error {
            Response::Provider(error) => Self::from(error),
            Response::MalformedOutput(error) => Self::from(error),
        }
    }
}

impl From<mez_agent::AnthropicResponseError> for InferenceError {
    fn from(error: mez_agent::AnthropicResponseError) -> Self {
        use mez_agent::AnthropicResponseError as Response;
        match error {
            Response::Provider(error) => Self::from(error),
            Response::MalformedOutput(error) => Self::from(error),
        }
    }
}

impl From<mez_agent::DeepSeekResponseError> for InferenceError {
    fn from(error: mez_agent::DeepSeekResponseError) -> Self {
        match error {
            mez_agent::DeepSeekResponseError::Provider(error) => Self::from(error),
            mez_agent::DeepSeekResponseError::MalformedOutput(error) => Self::from(error),
        }
    }
}

impl From<mez_agent::ProviderRequestAssemblyError> for InferenceError {
    fn from(error: mez_agent::ProviderRequestAssemblyError) -> Self {
        use mez_agent::ProviderRequestAssemblyErrorKind as Kind;
        let kind = match error.kind() {
            Kind::InvalidArgs => InferenceErrorKind::InvalidArgs,
            Kind::InvalidState => InferenceErrorKind::InvalidState,
        };
        Self::new(kind, error.to_string())
    }
}

impl From<mez_agent::ProviderEndpointError> for InferenceError {
    fn from(error: mez_agent::ProviderEndpointError) -> Self {
        use mez_agent::ProviderEndpointErrorKind as Kind;
        let kind = match error.kind() {
            Kind::InvalidArgs => InferenceErrorKind::InvalidArgs,
            Kind::InvalidState => InferenceErrorKind::InvalidState,
        };
        Self::new(kind, error.to_string())
    }
}

/// Result alias for the inference leaf.
pub type Result<T> = std::result::Result<T, InferenceError>;

/// Relocated modules refer to the product error vocabulary by these names.
pub use self::{InferenceError as MezError, InferenceErrorKind as MezErrorKind};
