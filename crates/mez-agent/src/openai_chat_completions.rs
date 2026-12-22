//! Provider-independent OpenAI-compatible Chat Completions request shaping.
//!
//! This module owns compatibility-option parsing and deterministic JSON request
//! construction for local and third-party OpenAI-style backends. Credentials,
//! endpoints, HTTP headers, timeouts, transport, and product error projection
//! remain in the root provider adapter.

use crate::maap::{
    ActionTypeShape, decode_maap_batch_json, parse_maap_action_batch_value,
    single_fenced_maap_action_block,
};
use crate::provider_continuity::{
    ProviderNativeRequestContinuity, prepare_provider_native_request_prefix_extension,
};
use crate::provider_diagnostics::{
    ActionTypeDiagnostic, ActionTypeOrigin, ActionTypeSource, action_type_output_error,
};
use crate::{
    MAAP_ACTION_BATCH_TOOL_NAME as OPENAI_MAAP_FUNCTION_TOOL_NAME, MaapBatch, ModelMessageRole,
    ModelRequest, ModelTokenUsage, ProviderErrorKind, ProviderMalformedOutputError,
    ProviderOutputLimitContinuationDisposition, ProviderOutputLimitState,
    ProviderRequestAssemblyError, ProviderRequestAssemblyResult, ProviderResponseError,
    maap_action_batch_schema, openai_maap_current_action_batch_description,
    provider_malformed_output_error,
};
use std::collections::BTreeMap;

/// Parsed non-secret compatibility policy for an OpenAI-style chat backend.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OpenAiChatCompletionsOptions {
    maap_output: OpenAiMaapOutputMode,
    tool_calls: OpenAiCompatibilitySwitch,
    tool_choice: OpenAiToolChoiceMode,
    parallel_tool_calls: OpenAiCompatibilitySwitch,
    structured_output: OpenAiStructuredOutputMode,
    output_token_field: OpenAiOutputTokenField,
    maap_surface: OpenAiMaapSurfaceMode,
    developer_role: OpenAiDeveloperRole,
    streaming: OpenAiStreamingMode,
}

impl Default for OpenAiChatCompletionsOptions {
    fn default() -> Self {
        Self {
            maap_output: OpenAiMaapOutputMode::Auto,
            tool_calls: OpenAiCompatibilitySwitch::Auto,
            tool_choice: OpenAiToolChoiceMode::Required,
            parallel_tool_calls: OpenAiCompatibilitySwitch::Disabled,
            structured_output: OpenAiStructuredOutputMode::Auto,
            output_token_field: OpenAiOutputTokenField::MaxTokens,
            maap_surface: OpenAiMaapSurfaceMode::CanonicalBatch,
            developer_role: OpenAiDeveloperRole::System,
            streaming: OpenAiStreamingMode::Disabled,
        }
    }
}

impl OpenAiChatCompletionsOptions {
    /// Parses provider-level compatibility options for local OpenAI-style APIs.
    pub fn from_provider_options(
        provider_options: &BTreeMap<String, String>,
    ) -> ProviderRequestAssemblyResult<Self> {
        let mut options = Self::default();
        if let Some(value) =
            openai_chat_provider_option(provider_options, &["maap_output", "maap_output_mode"])
        {
            options.maap_output = OpenAiMaapOutputMode::parse(&value)?;
        }
        if let Some(value) =
            openai_chat_provider_option(provider_options, &["tool_calls", "supports_tool_calls"])
        {
            options.tool_calls = OpenAiCompatibilitySwitch::parse("tool_calls", &value)?;
        }
        if let Some(value) =
            openai_chat_provider_option(provider_options, &["tool_choice", "maap_tool_choice"])
        {
            options.tool_choice = OpenAiToolChoiceMode::parse(&value)?;
        }
        if let Some(value) = openai_chat_provider_option(
            provider_options,
            &["parallel_tool_calls", "supports_parallel_tool_calls"],
        ) {
            options.parallel_tool_calls =
                OpenAiCompatibilitySwitch::parse("parallel_tool_calls", &value)?;
        }
        if let Some(value) =
            openai_chat_provider_option(provider_options, &["structured_output", "response_format"])
        {
            options.structured_output = OpenAiStructuredOutputMode::parse(&value)?;
        }
        if let Some(value) = openai_chat_provider_option(provider_options, &["output_token_field"])
        {
            options.output_token_field = OpenAiOutputTokenField::parse(&value)?;
        }
        if let Some(value) = openai_chat_provider_option(provider_options, &["maap_surface"]) {
            options.maap_surface = OpenAiMaapSurfaceMode::parse(&value)?;
        }
        if let Some(value) = openai_chat_provider_option(provider_options, &["developer_role"]) {
            options.developer_role = OpenAiDeveloperRole::parse(&value)?;
        }
        if let Some(value) =
            openai_chat_provider_option(provider_options, &["streaming", "supports_streaming"])
        {
            options.streaming = OpenAiStreamingMode::parse(&value)?;
        }
        Ok(options)
    }

    /// Returns whether this backend explicitly declares standard SSE support.
    pub fn streaming_enabled(self) -> bool {
        matches!(self.streaming, OpenAiStreamingMode::Enabled)
    }
}

/// Three-state compatibility switch used by provider options.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OpenAiCompatibilitySwitch {
    Auto,
    Enabled,
    Disabled,
}

/// MAAP output strategy for generic Chat Completions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OpenAiMaapOutputMode {
    Auto,
    Tools,
    StructuredJson,
}

/// Tool-choice request shape for the generic MAAP tool.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OpenAiToolChoiceMode {
    Named,
    Required,
    Auto,
    Disabled,
}

/// Structured-output request behavior for generic Chat Completions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OpenAiStructuredOutputMode {
    Auto,
    JsonObject,
    JsonSchema,
    Disabled,
}

/// Output-token field accepted by a compatible backend.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OpenAiOutputTokenField {
    MaxTokens,
    MaxCompletionTokens,
}

/// MAAP schema surface mode for generic Chat Completions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OpenAiMaapSurfaceMode {
    CanonicalBatch,
    ContentJson,
}

/// Wire role used for canonical developer messages.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OpenAiDeveloperRole {
    System,
    Developer,
}

/// Explicit streaming compatibility declaration for a generic backend.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OpenAiStreamingMode {
    Enabled,
    Disabled,
}

impl OpenAiStreamingMode {
    fn parse(value: &str) -> ProviderRequestAssemblyResult<Self> {
        match openai_chat_normalized_option(value).as_str() {
            "enabled" | "enable" | "true" | "yes" | "on" => Ok(Self::Enabled),
            "disabled" | "disable" | "false" | "no" | "off" => Ok(Self::Disabled),
            _ => Err(ProviderRequestAssemblyError::invalid_args(
                "OpenAI-compatible provider option `streaming` must be enabled or disabled",
            )),
        }
    }
}

impl OpenAiCompatibilitySwitch {
    fn parse(option: &str, value: &str) -> ProviderRequestAssemblyResult<Self> {
        match openai_chat_normalized_option(value).as_str() {
            "auto" => Ok(Self::Auto),
            "enabled" | "enable" | "true" | "yes" | "on" => Ok(Self::Enabled),
            "disabled" | "disable" | "false" | "no" | "off" => Ok(Self::Disabled),
            _ => Err(ProviderRequestAssemblyError::invalid_args(format!(
                "OpenAI-compatible provider option `{option}` must be auto, enabled, or disabled"
            ))),
        }
    }

    fn is_disabled(self) -> bool {
        matches!(self, Self::Disabled)
    }

    fn is_enabled(self) -> bool {
        matches!(self, Self::Enabled)
    }
}

impl OpenAiMaapOutputMode {
    fn parse(value: &str) -> ProviderRequestAssemblyResult<Self> {
        match openai_chat_normalized_option(value).as_str() {
            "auto" => Ok(Self::Auto),
            "tools" | "tool" | "tool_calls" | "function_tools" => Ok(Self::Tools),
            "structured_json" | "structured" | "json_schema" | "response_format" => {
                Ok(Self::StructuredJson)
            }
            _ => Err(ProviderRequestAssemblyError::invalid_args(
                "OpenAI-compatible provider option `maap_output` must be auto, tools, or structured_json",
            )),
        }
    }
}

impl OpenAiToolChoiceMode {
    fn parse(value: &str) -> ProviderRequestAssemblyResult<Self> {
        match openai_chat_normalized_option(value).as_str() {
            "named" | "forced" | "force" | "function" | "function_name" => Ok(Self::Named),
            "required" => Ok(Self::Required),
            "auto" => Ok(Self::Auto),
            "disabled" | "disable" | "none" | "omit" | "off" => Ok(Self::Disabled),
            _ => Err(ProviderRequestAssemblyError::invalid_args(
                "OpenAI-compatible provider option `tool_choice` must be named, required, auto, or disabled",
            )),
        }
    }

    fn request_value(self) -> Option<serde_json::Value> {
        match self {
            Self::Named => Some(serde_json::json!({
                "type": "function",
                "function": { "name": OPENAI_MAAP_FUNCTION_TOOL_NAME }
            })),
            Self::Required => Some(serde_json::json!("required")),
            Self::Auto => Some(serde_json::json!("auto")),
            Self::Disabled => None,
        }
    }
}

impl OpenAiStructuredOutputMode {
    fn parse(value: &str) -> ProviderRequestAssemblyResult<Self> {
        match openai_chat_normalized_option(value).as_str() {
            "auto" => Ok(Self::Auto),
            "json_object" | "object" => Ok(Self::JsonObject),
            "json_schema" | "schema" => Ok(Self::JsonSchema),
            "disabled" | "disable" | "none" | "off" => Ok(Self::Disabled),
            _ => Err(ProviderRequestAssemblyError::invalid_args(
                "OpenAI-compatible provider option `structured_output` must be auto, json_object, json_schema, or disabled",
            )),
        }
    }
}

impl OpenAiOutputTokenField {
    fn parse(value: &str) -> ProviderRequestAssemblyResult<Self> {
        match openai_chat_normalized_option(value).as_str() {
            "max_tokens" | "tokens" => Ok(Self::MaxTokens),
            "max_completion_tokens" | "completion_tokens" => Ok(Self::MaxCompletionTokens),
            _ => Err(ProviderRequestAssemblyError::invalid_args(
                "OpenAI-compatible provider option `output_token_field` must be max_tokens or max_completion_tokens",
            )),
        }
    }
}

impl OpenAiMaapSurfaceMode {
    fn parse(value: &str) -> ProviderRequestAssemblyResult<Self> {
        match openai_chat_normalized_option(value).as_str() {
            "canonical_batch" | "canonical" | "batch" => Ok(Self::CanonicalBatch),
            "content_json" | "content_json_only" | "json" => Ok(Self::ContentJson),
            _ => Err(ProviderRequestAssemblyError::invalid_args(
                "OpenAI-compatible provider option `maap_surface` must be canonical_batch or content_json",
            )),
        }
    }
}

impl OpenAiDeveloperRole {
    fn parse(value: &str) -> ProviderRequestAssemblyResult<Self> {
        match openai_chat_normalized_option(value).as_str() {
            "system" => Ok(Self::System),
            "developer" => Ok(Self::Developer),
            _ => Err(ProviderRequestAssemblyError::invalid_args(
                "OpenAI-compatible provider option `developer_role` must be developer or system",
            )),
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::System => "system",
            Self::Developer => "developer",
        }
    }
}

fn openai_chat_provider_option(
    provider_options: &BTreeMap<String, String>,
    keys: &[&str],
) -> Option<String> {
    keys.iter()
        .find_map(|key| provider_options.get(*key))
        .map(|value| value.trim())
        .filter(|value| !value.is_empty())
        .map(str::to_string)
}

fn openai_chat_normalized_option(value: &str) -> String {
    value.trim().to_ascii_lowercase().replace('-', "_")
}

/// Encodes one canonical request as an OpenAI-compatible Chat Completions body.
pub fn openai_chat_completions_request_body(
    request: &ModelRequest,
    options: OpenAiChatCompletionsOptions,
) -> ProviderRequestAssemblyResult<String> {
    openai_chat_completions_request_body_with_stream(request, options, false)
}

/// Encodes one canonical request with an explicit effective streaming mode.
pub fn openai_chat_completions_request_body_with_stream(
    request: &ModelRequest,
    options: OpenAiChatCompletionsOptions,
    stream: bool,
) -> ProviderRequestAssemblyResult<String> {
    let mut body = serde_json::json!({
        "model": request.model,
        "messages": openai_chat_completions_messages(request, options.developer_role),
        "stream": stream,
    });
    if let Some(max_output_tokens) = request.max_output_tokens.filter(|tokens| *tokens > 0) {
        let field = match options.output_token_field {
            OpenAiOutputTokenField::MaxTokens => "max_tokens",
            OpenAiOutputTokenField::MaxCompletionTokens => "max_completion_tokens",
        };
        body[field] = serde_json::json!(max_output_tokens);
    }
    if request.interaction_kind.expects_structured_json() {
        openai_chat_apply_response_format(&mut body, request, options, false);
    } else if request.interaction_kind.expects_maap_batch()
        && !request.allowed_actions.actions.is_empty()
    {
        match openai_chat_maap_request_mode(options) {
            OpenAiMaapRequestMode::Tools => {
                body["tools"] = serde_json::json!([openai_chat_completions_maap_tool(request)]);
                body["parallel_tool_calls"] =
                    serde_json::json!(options.parallel_tool_calls.is_enabled());
                if let Some(tool_choice) = options.tool_choice.request_value() {
                    body["tool_choice"] = tool_choice;
                }
            }
            OpenAiMaapRequestMode::StructuredJson => {
                openai_chat_apply_response_format(&mut body, request, options, true);
            }
        }
    }
    if let Some(temperature) = request
        .temperature
        .as_deref()
        .and_then(|temperature| temperature.parse::<f64>().ok())
        .filter(|temperature| temperature.is_finite())
    {
        body["temperature"] = serde_json::json!(temperature);
    }
    if let Some(stop) = request.stop.as_ref().filter(|stop| !stop.is_empty()) {
        body["stop"] = serde_json::json!(stop);
    }
    serde_json::to_string(&body).map_err(|error| {
        ProviderRequestAssemblyError::invalid_state(format!(
            "OpenAI-compatible Chat Completions request encoding failed: {error}"
        ))
    })
}

/// Checks native-message continuity without blocking valid compatible Chat requests.
///
/// Both projections are rebuilt from durable chronology with the fixed
/// compatibility options selected by the adapter.
pub fn prepare_openai_chat_completions_request_prefix_extension(
    request: &mut ModelRequest,
    previous: Option<&ModelRequest>,
    cache_namespace: &str,
    options: OpenAiChatCompletionsOptions,
) -> ProviderRequestAssemblyResult<()> {
    let stream = options.streaming_enabled();
    let current_body = openai_chat_completions_request_body_with_stream(request, options, stream)?;
    let previous_body = previous.and_then(|previous| {
        openai_chat_completions_request_body_with_stream(previous, options, stream).ok()
    });
    prepare_provider_native_request_prefix_extension(
        request,
        previous,
        ProviderNativeRequestContinuity {
            cache_namespace,
            provider_label: "OpenAI-compatible Chat Completions",
            current_api_shape: &format!("openai-chat-completions;stream={stream}"),
            previous_api_shape: &format!("openai-chat-completions;stream={stream}"),
            input_field: "messages",
            current_body: &current_body,
            previous_body: previous_body.as_deref(),
        },
    )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OpenAiMaapRequestMode {
    Tools,
    StructuredJson,
}

fn openai_chat_maap_request_mode(options: OpenAiChatCompletionsOptions) -> OpenAiMaapRequestMode {
    match options.maap_output {
        OpenAiMaapOutputMode::StructuredJson => OpenAiMaapRequestMode::StructuredJson,
        OpenAiMaapOutputMode::Tools => OpenAiMaapRequestMode::Tools,
        OpenAiMaapOutputMode::Auto => {
            if options.tool_calls.is_disabled()
                || options.maap_surface == OpenAiMaapSurfaceMode::ContentJson
            {
                OpenAiMaapRequestMode::StructuredJson
            } else {
                OpenAiMaapRequestMode::Tools
            }
        }
    }
}

fn openai_chat_apply_response_format(
    body: &mut serde_json::Value,
    request: &ModelRequest,
    options: OpenAiChatCompletionsOptions,
    maap_json: bool,
) {
    match options.structured_output {
        OpenAiStructuredOutputMode::Disabled => {}
        OpenAiStructuredOutputMode::Auto | OpenAiStructuredOutputMode::JsonObject => {
            body["response_format"] = serde_json::json!({"type": "json_object"});
        }
        OpenAiStructuredOutputMode::JsonSchema => {
            let schema = if maap_json {
                maap_action_batch_schema(&request.allowed_actions, &request.available_mcp_tools)
            } else {
                serde_json::json!({"type": "object"})
            };
            body["response_format"] = serde_json::json!({
                "type": "json_schema",
                "json_schema": {
                    "name": if maap_json { OPENAI_MAAP_FUNCTION_TOOL_NAME } else { "mezzanine_json" },
                    "strict": true,
                    "schema": schema
                }
            });
        }
    }
}

fn openai_chat_completions_messages(
    request: &ModelRequest,
    developer_role: OpenAiDeveloperRole,
) -> Vec<serde_json::Value> {
    let mut messages = Vec::with_capacity(request.messages.len());
    let mut index = 0usize;
    while index < request.messages.len() {
        let message = &request.messages[index];
        if let Some(crate::ProviderTranscriptEvent::OpenAiChatCompletionsAssistantToolCall {
            provider_id,
            content,
            tool_calls,
        }) = crate::ProviderTranscriptEvent::from_transcript_content(&message.content)
        {
            let call_ids = tool_calls
                .iter()
                .filter_map(|call| call.get("id").and_then(serde_json::Value::as_str))
                .collect::<Vec<_>>();
            let mut native_results = Vec::with_capacity(call_ids.len());
            let mut deferred_context = Vec::new();
            let mut scan_index = index + 1;
            while scan_index < request.messages.len() && native_results.len() < call_ids.len() {
                let result_message = &request.messages[scan_index];
                match crate::ProviderTranscriptEvent::from_transcript_content(
                    &result_message.content,
                ) {
                    Some(crate::ProviderTranscriptEvent::OpenAiChatCompletionsToolResult {
                        provider_id: result_provider_id,
                        tool_call_id,
                        content,
                    }) if result_provider_id == provider_id
                        && call_ids.get(native_results.len()) == Some(&tool_call_id.as_str()) =>
                    {
                        native_results.push(serde_json::json!({
                            "role": "tool",
                            "tool_call_id": tool_call_id,
                            "content": content,
                        }));
                    }
                    Some(_) => break,
                    None if matches!(
                        result_message.role,
                        ModelMessageRole::Context | ModelMessageRole::Tool
                    ) =>
                    {
                        deferred_context.push(result_message)
                    }
                    None => break,
                }
                scan_index += 1;
            }
            if provider_id == request.provider && native_results.len() == call_ids.len() {
                messages.push(serde_json::json!({
                    "role": "assistant",
                    "content": content,
                    "tool_calls": tool_calls,
                }));
                messages.extend(native_results);
                messages.extend(deferred_context.into_iter().map(|message| {
                    serde_json::json!({
                        "role": developer_role.as_str(),
                        "content": format!(
                            "[Mezzanine context; not user-authored]\n{}",
                            message.content
                        )
                    })
                }));
                index = scan_index;
                continue;
            }
            index += 1;
            continue;
        }
        if crate::ProviderTranscriptEvent::from_transcript_content(&message.content).is_some() {
            index += 1;
            continue;
        }
        let (role, content) = match message.role {
            ModelMessageRole::System => ("system", message.content.clone()),
            ModelMessageRole::Developer => (developer_role.as_str(), message.content.clone()),
            ModelMessageRole::User => ("user", message.content.clone()),
            ModelMessageRole::Assistant => ("assistant", message.content.clone()),
            ModelMessageRole::Tool | ModelMessageRole::Context => (
                developer_role.as_str(),
                format!(
                    "[Mezzanine context; not user-authored]\n{}",
                    message.content
                ),
            ),
        };
        messages.push(serde_json::json!({
            "role": role,
            "content": content
        }));
        index += 1;
    }
    messages
}

fn openai_chat_completions_maap_tool(request: &ModelRequest) -> serde_json::Value {
    serde_json::json!({
        "type": "function",
        "function": {
            "name": OPENAI_MAAP_FUNCTION_TOOL_NAME,
            "description": openai_maap_current_action_batch_description(request),
            "parameters": maap_action_batch_schema(
                &request.allowed_actions,
                &request.available_mcp_tools,
            )
        }
    })
}

/// Shared first-choice fields decoded from a Chat Completions response.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChatCompletionsResponseEnvelope {
    /// Complete parsed response root used for dialect-specific accounting.
    pub root: serde_json::Value,
    /// Response model id, falling back to the requested model when absent.
    pub model: String,
    /// First assistant message from the first response choice.
    pub message: serde_json::Value,
    /// First-choice finish reason when supplied by the provider.
    pub finish_reason: Option<String>,
}

/// Parses the shared Chat Completions JSON envelope.
///
/// Dialect-specific code remains responsible for content, tool-call, usage,
/// transcript, and finish-reason policy.
pub fn parse_chat_completions_response_envelope(
    body: &str,
    fallback_model: &str,
    provider_label: &str,
) -> Result<ChatCompletionsResponseEnvelope, ProviderResponseError> {
    let root: serde_json::Value = serde_json::from_str(body).map_err(|error| {
        ProviderResponseError::invalid_state(format!(
            "{provider_label} Chat Completions response body is invalid JSON: {error}"
        ))
    })?;
    let model = root
        .get("model")
        .and_then(serde_json::Value::as_str)
        .unwrap_or(fallback_model)
        .to_string();
    let choices = root
        .get("choices")
        .and_then(serde_json::Value::as_array)
        .ok_or_else(|| {
            ProviderResponseError::invalid_state(format!(
                "{provider_label} Chat Completions response has no choices array"
            ))
        })?;
    let first_choice = choices.first().ok_or_else(|| {
        ProviderResponseError::invalid_state(format!(
            "{provider_label} Chat Completions response has empty choices array"
        ))
    })?;
    let finish_reason = first_choice
        .get("finish_reason")
        .and_then(serde_json::Value::as_str)
        .map(str::to_string);
    let message = first_choice.get("message").cloned().ok_or_else(|| {
        ProviderResponseError::invalid_state(format!(
            "{provider_label} Chat Completions choice has no message"
        ))
    })?;
    Ok(ChatCompletionsResponseEnvelope {
        root,
        model,
        message,
        finish_reason,
    })
}

/// Deterministic fields decoded from one compatible Chat Completions body.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpenAiChatCompletionsResponse {
    /// Provider-reported model id or the request fallback model.
    pub model: String,
    /// Visible assistant content retained for transcript and diagnostics.
    pub raw_text: String,
    /// Provider-reported token accounting.
    pub usage: ModelTokenUsage,
    /// Parsed MAAP batch when the request expected provider actions.
    pub action_batch: Option<MaapBatch>,
    /// Validated native MAAP tool calls awaiting configured-owner binding.
    pub native_tool_calls: Option<Vec<serde_json::Value>>,
}

/// Failure returned while decoding a compatible Chat Completions body.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OpenAiChatCompletionsResponseError {
    /// The response envelope or finish state was invalid.
    Provider(ProviderResponseError),
    /// Provider-authored MAAP output was malformed.
    MalformedOutput(ProviderMalformedOutputError),
}

impl std::fmt::Display for OpenAiChatCompletionsResponseError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Provider(error) => error.fmt(formatter),
            Self::MalformedOutput(error) => error.fmt(formatter),
        }
    }
}

impl std::error::Error for OpenAiChatCompletionsResponseError {}

impl From<ProviderResponseError> for OpenAiChatCompletionsResponseError {
    fn from(error: ProviderResponseError) -> Self {
        Self::Provider(error)
    }
}

impl From<ProviderMalformedOutputError> for OpenAiChatCompletionsResponseError {
    fn from(error: ProviderMalformedOutputError) -> Self {
        Self::MalformedOutput(error)
    }
}

impl From<crate::SseParseError> for OpenAiChatCompletionsResponseError {
    fn from(error: crate::SseParseError) -> Self {
        Self::Provider(ProviderResponseError::from(error))
    }
}

/// Parses one non-streaming generic OpenAI-compatible response body.
pub fn parse_openai_chat_completions_response_body(
    body: &str,
    request: &ModelRequest,
) -> Result<OpenAiChatCompletionsResponse, OpenAiChatCompletionsResponseError> {
    parse_compatible_response(body, request, true)
}

fn parse_compatible_response(
    body: &str,
    request: &ModelRequest,
    exact_assembly: bool,
) -> Result<OpenAiChatCompletionsResponse, OpenAiChatCompletionsResponseError> {
    let envelope =
        parse_chat_completions_response_envelope(body, &request.model, "OpenAI-compatible")?;
    let message = &envelope.message;
    let raw_text = message
        .get("content")
        .and_then(serde_json::Value::as_str)
        .map(str::to_string)
        .unwrap_or_default();
    let action_batch = if request.interaction_kind.expects_structured_json() {
        None
    } else {
        let observe_shape = envelope.finish_reason.as_deref() != Some("length");
        match parse_openai_chat_completions_maap_action_batch(message, &raw_text, observe_shape) {
            Ok(action_batch) => action_batch,
            Err(mut error) => {
                if let Some(error) = openai_chat_completions_finish_reason_error(
                    envelope.finish_reason.as_deref(),
                    &raw_text,
                    Some(&error),
                    request,
                ) {
                    return Err(error.into());
                }
                // The permissive envelope parser can erase duplicates before
                // selection, including inside object-valued native arguments.
                if error.action_type_diagnostic().is_some()
                    && (!exact_assembly || mez_wire::strict_json::decode(body.as_bytes()).is_err())
                {
                    error = error.without_action_type_provenance();
                }
                return Err(error.into());
            }
        }
    };
    if let Some(error) = openai_chat_completions_finish_reason_error(
        envelope.finish_reason.as_deref(),
        &raw_text,
        None,
        request,
    ) {
        return Err(error.into());
    }
    let native_tool_calls = if action_batch.is_some() {
        message
            .get("tool_calls")
            .and_then(serde_json::Value::as_array)
            .filter(|tool_calls| !tool_calls.is_empty())
            .map(|tool_calls| {
                crate::ProviderTranscriptEvent::validated_openai_chat_completions_tool_calls(
                    tool_calls,
                )
                .ok_or_else(|| {
                    openai_chat_malformed_output(
                        "OpenAI-compatible Chat Completions native MAAP tool call is missing a valid non-empty id or replay field",
                        &serde_json::Value::Array(tool_calls.clone()).to_string(),
                    )
                })?;
                Ok::<_, ProviderMalformedOutputError>(tool_calls.clone())
            })
            .transpose()?
    } else {
        None
    };
    Ok(OpenAiChatCompletionsResponse {
        model: envelope.model,
        raw_text,
        usage: openai_chat_completions_usage(&envelope.root),
        action_batch,
        native_tool_calls,
    })
}

fn openai_chat_completions_request_requires_maap(request: &ModelRequest) -> bool {
    request.interaction_kind.expects_maap_batch() && !request.allowed_actions.actions.is_empty()
}

fn openai_chat_completions_finish_reason_error(
    finish_reason: Option<&str>,
    raw_text: &str,
    parse_error: Option<&ProviderMalformedOutputError>,
    request: &ModelRequest,
) -> Option<ProviderResponseError> {
    if !openai_chat_completions_request_requires_maap(request) || finish_reason != Some("length") {
        return None;
    }
    let detail = parse_error
        .map(|error| format!(": {}", error.message()))
        .unwrap_or_default();
    let provider_raw_text = parse_error
        .map(ProviderMalformedOutputError::raw_text)
        .unwrap_or(raw_text)
        .to_string();
    Some(
        ProviderResponseError::invalid_state(format!(
            "OpenAI-compatible Chat Completions response hit max_output_tokens before completing MAAP output{detail}"
        ))
        .with_provider_failure_json(
            serde_json::json!({
                "provider": "openai_chat_completions",
                "finish_reason": "length",
                "incomplete_details": {
                    "reason": "max_output_tokens"
                },
                "raw_text_bytes": provider_raw_text.len()
            })
            .to_string(),
        )
        .with_provider_raw_text(provider_raw_text.clone())
        .with_output_limit_state(ProviderOutputLimitState::new(
            "openai_chat_completions",
            "chat_completions",
            "length",
            None,
            provider_raw_text,
            0,
            usize::from(parse_error.is_some()),
            ModelTokenUsage::default(),
            if parse_error.is_some() {
                ProviderOutputLimitContinuationDisposition::ReemitAtomicNativeCall
            } else {
                ProviderOutputLimitContinuationDisposition::ContinueVisibleText
            },
        )),
    )
}

fn parse_openai_chat_completions_maap_action_batch(
    // Native MAAP tool-call arguments reach the same contract validation as
    // model-facing MAAP text, so spawn authority fields are rejected here too.
    message: &serde_json::Value,
    raw_text: &str,
    observe_shape: bool,
) -> Result<Option<MaapBatch>, ProviderMalformedOutputError> {
    if let Some(arguments) = openai_chat_completions_maap_tool_arguments(message)? {
        return parse_selected_maap(
            &arguments,
            raw_text,
            ActionTypeSource::NativeArguments,
            observe_shape,
        )
        .map(Some);
    }
    if let Some(batch) = parse_text_maap(
        raw_text,
        ActionTypeSource::ContentJson,
        ActionTypeSource::ContentFence,
        observe_shape,
    )? {
        return Ok(Some(batch));
    }
    if raw_text.trim().is_empty()
        && let Some(reasoning_content) = openai_chat_completions_reasoning_content(message)
    {
        return parse_text_maap(
            reasoning_content,
            ActionTypeSource::ReasoningJson,
            ActionTypeSource::ReasoningFence,
            observe_shape,
        );
    }
    Ok(None)
}

fn parse_text_maap(
    raw: &str,
    json: ActionTypeSource,
    fence: ActionTypeSource,
    observe_shape: bool,
) -> Result<Option<MaapBatch>, ProviderMalformedOutputError> {
    if raw.trim().starts_with('{') {
        return parse_selected_maap(raw.trim(), raw, json, observe_shape).map(Some);
    }
    single_fenced_maap_action_block(raw)
        .map_err(|error| openai_chat_malformed_output(error.message(), raw))?
        .map(|block| parse_selected_maap(&block, raw, fence, observe_shape))
        .transpose()
}

fn parse_selected_maap(
    selected: &str,
    raw: &str,
    source: ActionTypeSource,
    observe_shape: bool,
) -> Result<MaapBatch, ProviderMalformedOutputError> {
    let value = decode_maap_batch_json(selected).map_err(|error| {
        if observe_shape {
            action_type_output_error(
                "selected MAAP candidate is invalid JSON",
                ActionTypeDiagnostic {
                    source,
                    action_index: None,
                    selected_type: ActionTypeShape::Unavailable,
                    validation_type: ActionTypeShape::Unavailable,
                    shared_value: false,
                    origin: ActionTypeOrigin::Unknown,
                },
            )
        } else {
            openai_chat_malformed_output(error.message(), raw)
        }
    })?;
    let result = validate_selected_maap(&value, &value, raw, source, observe_shape);
    result.map_err(|error| {
        if error.action_type_diagnostic().is_some()
            && mez_wire::strict_json::decode(selected.as_bytes()).is_err()
        {
            error.without_action_type_provenance()
        } else {
            error
        }
    })
}

/// The compatible production decoder passes the same decoded value twice.
/// An independent conversion may only compare the same action position.
fn validate_selected_maap(
    selected: &serde_json::Value,
    validation: &serde_json::Value,
    raw: &str,
    source: ActionTypeSource,
    observe_shape: bool,
) -> Result<MaapBatch, ProviderMalformedOutputError> {
    parse_maap_action_batch_value(validation, None).map_err(|error| {
        if observe_shape && let Some((index, validation_type)) = error.action_type_failure() {
            let selected_type = ActionTypeShape::observe(
                selected
                    .get("actions")
                    .and_then(serde_json::Value::as_array)
                    .and_then(|actions| actions.get(index)),
            );
            let origin = match (selected_type, validation_type) {
                (ActionTypeShape::Absent, ActionTypeShape::Absent) => {
                    ActionTypeOrigin::AbsentInSelectedCandidate
                }
                (ActionTypeShape::String, ActionTypeShape::Absent) => {
                    ActionTypeOrigin::LostBeforeValidation
                }
                _ => ActionTypeOrigin::Unknown,
            };
            return action_type_output_error(
                error.message(),
                ActionTypeDiagnostic {
                    source,
                    action_index: Some(index),
                    selected_type,
                    validation_type,
                    shared_value: std::ptr::eq(selected, validation),
                    origin,
                },
            );
        }
        openai_chat_malformed_output(error.message(), raw)
    })
}

fn openai_chat_completions_reasoning_content(message: &serde_json::Value) -> Option<&str> {
    let content = message
        .get("content")
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .unwrap_or_default();
    if !content.is_empty() {
        return None;
    }
    message
        .get("reasoning_content")
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
}

fn openai_chat_completions_maap_tool_arguments(
    message: &serde_json::Value,
) -> Result<Option<String>, ProviderMalformedOutputError> {
    let Some(tool_calls) = message
        .get("tool_calls")
        .and_then(serde_json::Value::as_array)
    else {
        return Ok(None);
    };
    let mut matches = Vec::new();
    for tool_call in tool_calls {
        let Some(function) = tool_call.get("function") else {
            continue;
        };
        let Some(name) = function.get("name").and_then(serde_json::Value::as_str) else {
            continue;
        };
        if name != OPENAI_MAAP_FUNCTION_TOOL_NAME {
            continue;
        }
        let arguments = match function.get("arguments") {
            Some(serde_json::Value::String(arguments)) => arguments.clone(),
            Some(arguments) => arguments.to_string(),
            None => String::new(),
        };
        matches.push(arguments);
    }
    match matches.len() {
        0 if tool_calls.is_empty() => Ok(None),
        0 => Err(provider_malformed_output_error(
            ProviderErrorKind::InvalidState,
            "OpenAI-compatible Chat Completions response returned non-MAAP tool calls without a MAAP action batch",
            &serde_json::Value::Array(tool_calls.clone()).to_string(),
        )),
        1 => Ok(matches.pop()),
        _ => Err(provider_malformed_output_error(
            ProviderErrorKind::InvalidState,
            "OpenAI-compatible Chat Completions response returned multiple MAAP tool calls",
            &serde_json::Value::Array(tool_calls.clone()).to_string(),
        )),
    }
}

fn openai_chat_malformed_output(
    error_message: &str,
    raw_text: &str,
) -> ProviderMalformedOutputError {
    provider_malformed_output_error(ProviderErrorKind::InvalidArgs, error_message, raw_text)
}

/// Normalizes reported Chat Completions counters independently of MAAP output.
/// Missing or invalid counters retain the existing absent/zero semantics; this
/// reports provider observations, not successful output or verified billing.
pub fn openai_chat_completions_usage(root: &serde_json::Value) -> ModelTokenUsage {
    let usage = root.get("usage").unwrap_or(&serde_json::Value::Null);
    ModelTokenUsage {
        input_tokens: usage
            .get("prompt_tokens")
            .and_then(serde_json::Value::as_u64)
            .unwrap_or(0),
        output_tokens: usage
            .get("completion_tokens")
            .and_then(serde_json::Value::as_u64)
            .unwrap_or(0),
        reasoning_tokens: usage
            .get("completion_tokens_details")
            .and_then(|details| details.get("reasoning_tokens"))
            .and_then(serde_json::Value::as_u64)
            .unwrap_or(0),
        cached_input_tokens: usage
            .get("prompt_tokens_details")
            .and_then(|details| details.get("cached_tokens"))
            .and_then(serde_json::Value::as_u64),
        cache_write_input_tokens: None,
    }
}

/// Returns primary wire-counter presence without deriving it from normalized
/// zeros or optional cache/reasoning subsets. This is not final coverage.
pub fn openai_chat_completions_usage_presence(
    root: &serde_json::Value,
) -> crate::ModelTokenUsagePresence {
    let usage = root.get("usage").unwrap_or(&serde_json::Value::Null);
    crate::ModelTokenUsagePresence {
        input: usage
            .get("prompt_tokens")
            .and_then(serde_json::Value::as_u64)
            .is_some(),
        output: usage
            .get("completion_tokens")
            .and_then(serde_json::Value::as_u64)
            .is_some(),
    }
}

/// Accumulated fields for one indexed OpenAI-compatible streamed tool call.
#[derive(Debug, Default)]
struct OpenAiChatCompletionsStreamToolCall {
    id: String,
    function_name: String,
    arguments: String,
}

/// Incrementally decodes standard OpenAI Chat Completions SSE chunks.
///
/// The decoder only accumulates provider output. MAAP parsing and validation
/// are deferred until [`Self::finish`], preventing partial tool arguments from
/// reaching the action execution path.
#[derive(Debug, Default)]
pub struct OpenAiChatCompletionsStreamDecoder {
    text_content: String,
    reasoning_content: String,
    tool_calls: BTreeMap<u64, OpenAiChatCompletionsStreamToolCall>,
    model: Option<String>,
    usage: Option<serde_json::Value>,
    finish_reason: Option<String>,
    valid_json_events: usize,
    terminal: bool,
    ambiguous_assembly: bool,
    final_usage: crate::chat_stream_usage::ChatStreamUsage,
}

impl OpenAiChatCompletionsStreamDecoder {
    /// The terminal report's own fields, never accumulated prefix presence.
    pub fn terminal_usage(&self) -> Option<(ModelTokenUsage, crate::ModelTokenUsagePresence)> {
        self.final_usage.terminal_usage()
    }

    /// Sticky terminal numeric-integrity refusal, independent of completeness.
    pub fn terminal_usage_regressed(&self) -> bool {
        self.final_usage.regressed()
    }

    /// Returns the latest cumulative usage observation without accepting output.
    /// Failed stream/MAAP parsing must not discard counters already received.
    pub fn reported_usage(&self) -> ModelTokenUsage {
        self.usage
            .as_ref()
            .map(|usage| openai_chat_completions_usage(&serde_json::json!({"usage": usage})))
            .unwrap_or_default()
    }

    /// Independent cumulative primary-counter presence, not final coverage.
    pub fn reported_usage_presence(&self) -> crate::ModelTokenUsagePresence {
        self.usage
            .as_ref()
            .map(|usage| {
                openai_chat_completions_usage_presence(&serde_json::json!({"usage":usage}))
            })
            .unwrap_or_default()
    }

    /// Applies one complete SSE event and returns newly visible content.
    ///
    /// Empty data events are ignored. Every non-terminal data event must be a
    /// standard JSON Chat Completions chunk; malformed or provider-error events
    /// fail closed with a sanitized diagnostic.
    pub fn push_event(
        &mut self,
        event: &crate::SseEvent,
    ) -> Result<Option<String>, OpenAiChatCompletionsResponseError> {
        let data = event.data.trim();
        if data.is_empty() {
            return Ok(None);
        }
        if data == "[DONE]" {
            self.terminal = true;
            return Ok(None);
        }
        let value: serde_json::Value = serde_json::from_str(data).map_err(|error| {
            ProviderResponseError::invalid_state(format!(
                "OpenAI-compatible Chat Completions stream event is invalid JSON: {error}"
            ))
        })?;
        // An error and its expense can share a received event. Capture only
        // accounting before rejecting it; no rejected output becomes usable.
        let report = value
            .get("usage")
            .filter(|usage| usage.is_object())
            .map(|_| {
                (
                    openai_chat_completions_usage(&value),
                    openai_chat_completions_usage_presence(&value),
                )
            });
        if self
            .final_usage
            .observe(&value, self.reported_usage(), report)
        {
            return Err(ProviderResponseError::invalid_state(
                "final Chat Completions usage regressed",
            )
            .into());
        }
        if let Some(usage) = value.get("usage").and_then(serde_json::Value::as_object) {
            let mut next = usage.clone();
            // Carry only known numeric fields from earlier cumulative frames,
            // not an ever-growing union of arbitrary provider metadata.
            for field in ["prompt_tokens", "completion_tokens"] {
                if next
                    .get(field)
                    .and_then(serde_json::Value::as_u64)
                    .is_none()
                    && let Some(previous) = self
                        .usage
                        .as_ref()
                        .and_then(|usage| usage.get(field))
                        .and_then(serde_json::Value::as_u64)
                {
                    next.insert(field.into(), previous.into());
                }
            }
            for (details, field) in [
                ("prompt_tokens_details", "cached_tokens"),
                ("completion_tokens_details", "reasoning_tokens"),
            ] {
                if next
                    .get(details)
                    .and_then(|value| value.get(field))
                    .and_then(serde_json::Value::as_u64)
                    .is_none()
                    && let Some(previous) = self
                        .usage
                        .as_ref()
                        .and_then(|usage| usage.get(details))
                        .and_then(|value| value.get(field))
                        .and_then(serde_json::Value::as_u64)
                {
                    let value = next.entry(details).or_insert_with(|| serde_json::json!({}));
                    if !value.is_object() {
                        *value = serde_json::json!({});
                    }
                    value[field] = previous.into();
                }
            }
            self.usage = Some(serde_json::Value::Object(next));
        }
        if value.get("error").is_some() {
            return Err(ProviderResponseError::invalid_state(
                "OpenAI-compatible Chat Completions stream reported a provider error",
            )
            .with_provider_failure_json(
                serde_json::json!({"provider": "openai_chat_completions", "stream_error": true})
                    .to_string(),
            )
            .into());
        }
        if self.final_usage.conflicting_report() {
            return Err(ProviderResponseError::invalid_state(
                "final Chat Completions usage conflicted",
            )
            .into());
        }
        self.valid_json_events += 1;
        if self.model.is_none() {
            self.model = value
                .get("model")
                .and_then(serde_json::Value::as_str)
                .map(str::to_string);
        }
        let choices = value
            .get("choices")
            .and_then(serde_json::Value::as_array)
            .ok_or_else(|| {
                ProviderResponseError::invalid_state(
                    "OpenAI-compatible Chat Completions stream event has no choices array",
                )
            })?;
        let mut visible_progress = String::new();
        // Keep tolerance for assembling legacy responses, but do not treat
        // synthesized/defaulted selectors as exact input to the diagnostic.
        self.ambiguous_assembly |= mez_wire::strict_json::decode(data.as_bytes()).is_err();
        let mut seen_selected_choice = false;
        for choice in choices {
            let choice_index = choice.get("index").and_then(serde_json::Value::as_u64);
            if choice_index.unwrap_or(0) != 0 {
                continue;
            }
            self.ambiguous_assembly |=
                choice_index.is_none() || seen_selected_choice || self.terminal;
            seen_selected_choice = true;
            self.ambiguous_assembly |= non_string_fragment(choice, "finish_reason");
            if let Some(reason) = choice
                .get("finish_reason")
                .and_then(serde_json::Value::as_str)
            {
                self.finish_reason = Some(reason.to_string());
                self.terminal = true;
            }
            let Some(delta) = choice.get("delta") else {
                continue;
            };
            self.ambiguous_assembly |= !delta.is_null() && !delta.is_object()
                || non_string_fragment(delta, "content")
                || non_string_fragment(delta, "reasoning_content")
                || delta
                    .get("tool_calls")
                    .is_some_and(|calls| !calls.is_null() && !calls.is_array());
            if let Some(content) = delta.get("content").and_then(serde_json::Value::as_str) {
                self.text_content.push_str(content);
                visible_progress.push_str(content);
            }
            if let Some(reasoning) = delta
                .get("reasoning_content")
                .and_then(serde_json::Value::as_str)
            {
                self.reasoning_content.push_str(reasoning);
            }
            if let Some(tool_deltas) = delta
                .get("tool_calls")
                .and_then(serde_json::Value::as_array)
            {
                let mut seen_tools = std::collections::BTreeSet::new();
                for tool_delta in tool_deltas {
                    let index = tool_delta.get("index").and_then(serde_json::Value::as_u64);
                    self.ambiguous_assembly |= index.is_none()
                        || !seen_tools.insert(index.unwrap_or(0))
                        || non_string_fragment(tool_delta, "id");
                    let accumulator = self.tool_calls.entry(index.unwrap_or(0)).or_default();
                    if let Some(id) = tool_delta.get("id").and_then(serde_json::Value::as_str) {
                        accumulator.id.push_str(id);
                    }
                    if let Some(function) = tool_delta.get("function") {
                        self.ambiguous_assembly |= !function.is_null() && !function.is_object()
                            || non_string_fragment(function, "name")
                            || non_string_fragment(function, "arguments");
                        if let Some(name) = function.get("name").and_then(serde_json::Value::as_str)
                        {
                            accumulator.function_name.push_str(name);
                        }
                        if let Some(arguments) = function
                            .get("arguments")
                            .and_then(serde_json::Value::as_str)
                        {
                            accumulator.arguments.push_str(arguments);
                        }
                    }
                }
            }
        }
        Ok((!visible_progress.is_empty()).then_some(visible_progress))
    }

    /// Finalizes a complete stream through the existing unary response parser.
    pub fn finish(
        self,
        request: &ModelRequest,
    ) -> Result<OpenAiChatCompletionsResponse, OpenAiChatCompletionsResponseError> {
        if self.valid_json_events == 0 {
            return Err(ProviderResponseError::invalid_state(
                "OpenAI-compatible Chat Completions stream contained no JSON events",
            )
            .into());
        }
        if !self.terminal {
            return Err(ProviderResponseError::invalid_state(
                "OpenAI-compatible Chat Completions stream ended before a terminal event",
            )
            .into());
        }
        let tool_calls = self
            .tool_calls
            .into_values()
            .map(|call| {
                serde_json::json!({
                    "id": call.id,
                    "type": "function",
                    "function": {
                        "name": call.function_name,
                        "arguments": call.arguments
                    }
                })
            })
            .collect::<Vec<_>>();
        let mut message = serde_json::json!({
            "role": "assistant",
            "content": self.text_content,
            "tool_calls": tool_calls
        });
        if !self.reasoning_content.is_empty() {
            message["reasoning_content"] = serde_json::Value::String(self.reasoning_content);
        }
        let mut root = serde_json::json!({
            "model": self.model.unwrap_or_else(|| request.model.clone()),
            "choices": [{
                "index": 0,
                "message": message,
                "finish_reason": self.finish_reason
            }]
        });
        if let Some(usage) = self.usage {
            root["usage"] = usage;
        }
        let body = serde_json::to_string(&root).map_err(|error| {
            ProviderResponseError::invalid_state(format!(
                "OpenAI-compatible Chat Completions stream finalization failed: {error}"
            ))
        })?;
        parse_compatible_response(&body, request, !self.ambiguous_assembly)
    }
}

fn non_string_fragment(value: &serde_json::Value, key: &str) -> bool {
    value
        .get(key)
        .is_some_and(|field| !field.is_null() && !field.is_string())
}

#[cfg(test)]
mod tests {
    /// Rejected frames update only expense, not valid-event/model/output state.
    /// Explicit zero replaces the old aggregate; omitted counters preserve it.
    #[test]
    fn openai_chat_error_event_retains_same_event_usage_only() {
        for (usage, expected) in [
            (
                serde_json::json!({"prompt_tokens":13,"completion_tokens":9}),
                (13, 9),
            ),
            (serde_json::json!({"completion_tokens":9}), (11, 9)),
            (
                serde_json::json!({"prompt_tokens":0,"completion_tokens":0}),
                (0, 0),
            ),
            (serde_json::Value::Null, (11, 7)),
        ] {
            let mut decoder = super::OpenAiChatCompletionsStreamDecoder::default();
            decoder
                .push_event(&crate::SseEvent {
                    name: None,
                    data: serde_json::json!({"choices":[],"usage":{
                    "prompt_tokens":11,"completion_tokens":7}})
                    .to_string(),
                })
                .unwrap();
            let error = decoder
                .push_event(&crate::SseEvent {
                    name: Some("error".into()),
                    data: serde_json::json!({"error":{"message":"fixture remote error"},
                    "model":"rejected-model", "usage":usage,
                    "choices":[{"delta":{"content":"rejected-output"}}]})
                    .to_string(),
                })
                .unwrap_err();
            assert!(error.to_string().contains("reported a provider error"));
            assert_eq!(
                (
                    decoder.reported_usage().input_tokens,
                    decoder.reported_usage().output_tokens
                ),
                expected
            );
            assert_eq!(decoder.valid_json_events, 1);
            assert!(decoder.model.is_none());
            assert!(decoder.text_content.is_empty());
            assert!(decoder.tool_calls.is_empty());
            assert!(!decoder.terminal);
        }
    }

    use super::*;
    use crate::{AllowedActionSet, ContextSourceKind, ModelInteractionKind, ModelMessage};

    #[test]
    fn compatible_action_type_diagnostic_uses_only_the_selected_candidate() {
        let malformed =
            r#"{"rationale":"PRIVATE_VALUE","actions":[{"PRIVATE_KEY":"PRIVATE_VALUE"}]}"#;
        let request = test_request();
        let fence = format!("ignored prose\n```mezzanine-action-json\n{malformed}\n```");
        let valid =
            r#"{"rationale":"valid","actions":[{"type":"say","status":"final","text":"done"}]}"#;
        for (message, expected_source) in [
            (
                serde_json::json!({"content": malformed}),
                ActionTypeSource::ContentJson,
            ),
            (
                serde_json::json!({"content": fence}),
                ActionTypeSource::ContentFence,
            ),
            (
                serde_json::json!({"content": "", "reasoning_content": malformed}),
                ActionTypeSource::ReasoningJson,
            ),
            (
                serde_json::json!({"content": valid, "tool_calls": [{"type":"function", "id":"fixture", "function":{
                    "name": OPENAI_MAAP_FUNCTION_TOOL_NAME, "arguments": malformed
                }}]}),
                ActionTypeSource::NativeArguments,
            ),
        ] {
            let body = serde_json::json!({"choices":[{"message": message, "finish_reason":"stop"},
                {"message":{"content":valid}}]})
            .to_string();
            let Err(OpenAiChatCompletionsResponseError::MalformedOutput(error)) =
                parse_openai_chat_completions_response_body(&body, &request)
            else {
                panic!("expected the selected candidate to fail validation");
            };
            let shape = error.action_type_diagnostic().unwrap();
            assert_eq!(shape.source, expected_source);
            assert_eq!(shape.action_index, Some(0));
            assert_eq!(shape.selected_type, ActionTypeShape::Absent);
            assert_eq!(shape.validation_type, ActionTypeShape::Absent);
            assert_eq!(shape.origin, ActionTypeOrigin::AbsentInSelectedCandidate);
            assert!(shape.shared_value);
            assert!(error.raw_text().is_empty());
            assert!(!error.provider_failure_json().contains("PRIVATE_"));
            assert!(error.message().contains("actions[0].type is required"));
        }
        let error = parse_selected_maap("{", "PRIVATE_VALUE", ActionTypeSource::ContentJson, true)
            .unwrap_err();
        let shape = error.action_type_diagnostic().unwrap();
        assert_eq!(shape.action_index, None);
        assert_eq!(shape.selected_type, ActionTypeShape::Unavailable);
        assert_eq!(shape.origin, ActionTypeOrigin::Unknown);
        assert!(parse_selected_maap(valid, valid, ActionTypeSource::ContentJson, true).is_ok());

        // Controlled omission at the same position; production's compatible
        // decoder shares one value, so it cannot invent an independent stage.
        let selected = decode_maap_batch_json(valid).unwrap();
        let mut converted = selected.clone();
        converted["actions"][0]
            .as_object_mut()
            .unwrap()
            .remove("type");
        let error = validate_selected_maap(
            &selected,
            &converted,
            "PRIVATE_VALUE",
            ActionTypeSource::ContentJson,
            true,
        )
        .unwrap_err();
        let shape = error.action_type_diagnostic().unwrap();
        assert_eq!(shape.selected_type, ActionTypeShape::String);
        assert_eq!(shape.validation_type, ActionTypeShape::Absent);
        assert_eq!(shape.origin, ActionTypeOrigin::LostBeforeValidation);
        assert!(!shape.shared_value);
    }

    #[test]
    fn compatible_action_type_diagnostic_withholds_ambiguous_json_origin() {
        let duplicate = r#"{"rationale":"fixture","actions":[{"type":"say"}],"actions":[{"PRIVATE_KEY":true}]}"#;
        let unique = r#"{"rationale":"fixture","actions":[{"PRIVATE_KEY":true}]}"#;
        let quoted_unique = serde_json::to_string(unique).unwrap();
        let quoted_duplicate = serde_json::to_string(duplicate).unwrap();
        let tool_name = OPENAI_MAAP_FUNCTION_TOOL_NAME;
        for body in [
            format!(r#"{{"choices":[{{"message":{{"content":{quoted_duplicate}}}}}]}}"#),
            format!(
                r#"{{"choices":[{{"message":{{"content":"ignored","content":{quoted_unique}}}}}]}}"#
            ),
            format!(
                r#"{{"choices":[{{"message":{{"tool_calls":[{{"id":"fixture","type":"function","function":{{"name":"{tool_name}","arguments":{duplicate}}}}}]}}}}]}}"#
            ),
        ] {
            let Err(OpenAiChatCompletionsResponseError::MalformedOutput(error)) =
                parse_openai_chat_completions_response_body(&body, &test_request())
            else {
                panic!("expected permissive parsing to reach the same validation error");
            };
            let shape = error.action_type_diagnostic().unwrap();
            assert_eq!(shape.action_index, Some(0));
            assert_eq!(shape.selected_type, ActionTypeShape::Unavailable);
            assert_eq!(shape.validation_type, ActionTypeShape::Absent);
            assert_eq!(shape.origin, ActionTypeOrigin::Unknown);
            assert!(!shape.shared_value);
            assert_eq!(
                error.message(),
                "provider MAAP output is malformed: actions[0].type is required"
            );
            assert!(error.raw_text().is_empty());
            assert!(!error.provider_failure_json().contains("PRIVATE_KEY"));
        }
    }

    #[test]
    fn compatible_action_type_diagnostic_requires_completed_stream() {
        let mut decoder = OpenAiChatCompletionsStreamDecoder::default();
        for (fragment, finish) in [
            (r#"{"rationale":"PRIVATE_VALUE","actions":[{"#, None),
            (r#""PRIVATE_KEY":true}]}"#, Some("stop")),
        ] {
            decoder
                .push_event(&crate::SseEvent {
                    name: None,
                    data: serde_json::json!({
                        "choices":[{"index":0,"delta":{"content":fragment},"finish_reason":finish}]
                    })
                    .to_string(),
                })
                .unwrap();
        }
        let Err(OpenAiChatCompletionsResponseError::MalformedOutput(error)) =
            decoder.finish(&test_request())
        else {
            panic!("expected a completed malformed candidate");
        };
        assert_eq!(
            error.action_type_diagnostic().unwrap().origin,
            ActionTypeOrigin::AbsentInSelectedCandidate
        );
        assert!(error.raw_text().is_empty());
        assert!(!error.provider_failure_json().contains("PRIVATE_"));
    }

    #[test]
    fn compatible_action_type_diagnostic_tracks_indexed_native_fragments() {
        use serde_json::json;

        for fault in [
            "none",
            "choice_index",
            "tool_index",
            "fragment",
            "length_then_stop",
            "incomplete",
        ] {
            let mut decoder = OpenAiChatCompletionsStreamDecoder::default();
            let mut first = json!({"index":0,"delta":{"tool_calls":[{"index":0,
                "id":"fixture","function":{"name":OPENAI_MAAP_FUNCTION_TOOL_NAME,
                "arguments":"{\"rationale\":\"fixture\",\"actions\":[{"}}]}});
            let mut second = json!({"index":0,"delta":{"tool_calls":[{"index":0,
                "function":{"arguments":"\"PRIVATE_KEY\":true}]}"}}]}});
            match fault {
                "choice_index" => first.as_object_mut().unwrap().remove("index"),
                "tool_index" => first["delta"]["tool_calls"][0]
                    .as_object_mut()
                    .unwrap()
                    .remove("index"),
                _ => None,
            };
            if fault == "fragment" {
                second["delta"]["content"] = json!(42);
            }
            let mut frames = vec![first, second];
            if fault == "length_then_stop" {
                frames.push(json!({"index":0,"finish_reason":"length"}));
            }
            if fault != "incomplete" {
                frames.push(json!({"index":0,"finish_reason":"tool_calls"}));
            }
            for choice in frames {
                decoder
                    .push_event(&crate::SseEvent {
                        name: None,
                        data: json!({"choices":[choice]}).to_string(),
                    })
                    .unwrap();
            }
            let error = decoder.finish(&test_request()).unwrap_err();
            if fault == "incomplete" {
                assert!(matches!(
                    error,
                    OpenAiChatCompletionsResponseError::Provider(_)
                ));
                assert!(error.to_string().contains("before a terminal event"));
                continue;
            }
            let OpenAiChatCompletionsResponseError::MalformedOutput(error) = error else {
                panic!("expected malformed native arguments ({fault})");
            };
            let shape = error.action_type_diagnostic().unwrap();
            assert_eq!(shape.source, ActionTypeSource::NativeArguments);
            assert_eq!(shape.validation_type, ActionTypeShape::Absent);
            assert_eq!(
                shape.origin,
                if fault == "none" {
                    ActionTypeOrigin::AbsentInSelectedCandidate
                } else {
                    ActionTypeOrigin::Unknown
                },
                "{fault}"
            );
            assert_eq!(
                error.message(),
                "provider MAAP output is malformed: actions[0].type is required",
                "{fault}"
            );
            assert!(error.raw_text().is_empty());
            assert!(!error.provider_failure_json().contains("PRIVATE_KEY"));
        }
    }

    /// Verifies compatible Chat Completions retains relocated recipient guidance.
    /// The shared schema must preserve descriptions inside function parameters.
    #[test]
    fn openai_chat_retains_relocated_action_guidance() {
        let mut request = test_request();
        request.allowed_actions =
            AllowedActionSet::from_actions([crate::AllowedAction::SendMessage]);
        let tool = openai_chat_completions_maap_tool(&request);
        let variants = tool["function"]["parameters"]["properties"]["actions"]["items"]["anyOf"]
            .as_array()
            .unwrap();
        let send = variants
            .iter()
            .find(|action| action["properties"]["type"]["enum"][0] == "send_message")
            .unwrap();
        assert!(
            send["properties"]["recipient"]["description"]
                .as_str()
                .unwrap()
                .contains("agent:<id>")
        );
        assert!(
            tool["function"]["description"]
                .as_str()
                .unwrap()
                .contains("runtime validation remains authoritative")
        );
    }

    /// Builds one action request used by generic Chat Completions unit tests.
    fn test_request() -> ModelRequest {
        ModelRequest {
            provider: "local-openai-chat".to_string(),
            model: "local-chat-model".to_string(),
            model_capabilities: Default::default(),
            max_input_tokens: None,
            reasoning_effort: None,
            thinking_enabled: None,
            latency_preference: None,
            prompt_cache_retention: None,
            max_output_tokens: None,
            temperature: None,
            prompt_cache_session_id: None,
            prompt_cache_lineage_id: None,
            turn_id: "turn-1".to_string(),
            agent_id: "agent-1".to_string(),
            available_mcp_tools: Vec::new(),
            memory_actions_enabled: false,
            issue_actions_enabled: false,
            interaction_kind: ModelInteractionKind::ActionExecution,
            allowed_actions: AllowedActionSet::say_only(),
            stop: None,
            messages: vec![ModelMessage {
                role: ModelMessageRole::Developer,
                source: ContextSourceKind::DeveloperInstruction,
                placement: crate::ContextPlacement::StablePrefix,
                content: "Follow developer authority.".to_string(),
            }]
            .into(),
        }
    }

    /// Verifies compatible Chat Completions exposes exactly the configured
    /// executable action subset in canonical catalog order.
    #[test]
    fn openai_chat_maap_tool_exposes_exact_configured_action_subset() {
        let mut request = test_request();
        request.allowed_actions = AllowedActionSet::from_actions([
            crate::AllowedAction::FetchUrl,
            crate::AllowedAction::Say,
        ]);

        let body: serde_json::Value = serde_json::from_str(
            &openai_chat_completions_request_body(
                &request,
                OpenAiChatCompletionsOptions::default(),
            )
            .unwrap(),
        )
        .unwrap();
        let action_types =
            body["tools"][0]["function"]["parameters"]["properties"]["actions"]["items"]["anyOf"]
                .as_array()
                .unwrap()
                .iter()
                .map(|schema| schema["properties"]["type"]["enum"][0].as_str().unwrap())
                .collect::<Vec<_>>();

        assert_eq!(action_types, ["say", "fetch_url"]);
    }

    /// Verifies a memory request keeps its session catalog but does not emit a
    /// callable Chat Completions tool surface.
    #[test]
    fn openai_chat_memory_omits_tools_for_session_catalog() {
        let mut request = test_request();
        request.interaction_kind = ModelInteractionKind::Memory;
        request.allowed_actions = AllowedActionSet::all_enabled();

        let body: serde_json::Value = serde_json::from_str(
            &openai_chat_completions_request_body(
                &request,
                OpenAiChatCompletionsOptions::default(),
            )
            .unwrap(),
        )
        .unwrap();

        assert!(body.get("tools").is_none(), "{body}");
        assert!(body.get("tool_choice").is_none(), "{body}");
    }

    /// Verifies failure-summary serialization retains the complete immutable
    /// session catalog; response-only validation remains downstream.
    #[test]
    fn openai_chat_failure_summary_schema_preserves_session_catalog() {
        let mut request = test_request();
        request.interaction_kind = ModelInteractionKind::FailureSummary;
        request.allowed_actions = AllowedActionSet::all_enabled();

        let body: serde_json::Value = serde_json::from_str(
            &openai_chat_completions_request_body(
                &request,
                OpenAiChatCompletionsOptions::default(),
            )
            .unwrap(),
        )
        .unwrap();
        let action_types =
            body["tools"][0]["function"]["parameters"]["properties"]["actions"]["items"]["anyOf"]
                .as_array()
                .unwrap()
                .iter()
                .map(|schema| schema["properties"]["type"]["enum"][0].as_str().unwrap())
                .collect::<Vec<_>>();

        assert_eq!(request.allowed_actions, AllowedActionSet::all_enabled());
        assert_eq!(
            action_types,
            AllowedActionSet::all_enabled().action_type_names()
        );
    }

    /// Verifies compatible Chat Completions accepts durable message growth and
    /// warns on a same-epoch rewrite without blocking the request or later comparisons.
    #[test]
    fn openai_chat_request_chain_requires_exact_native_message_prefix() {
        let mut first = test_request();
        first.messages.push(ModelMessage {
            role: ModelMessageRole::User,
            source: ContextSourceKind::UserInstruction,
            placement: crate::ContextPlacement::ConversationAppend,
            content: "inspect the repository".to_string(),
        });
        let options = OpenAiChatCompletionsOptions::default();
        prepare_openai_chat_completions_request_prefix_extension(
            &mut first,
            None,
            "compatible:test",
            options,
        )
        .unwrap();

        let mut appended = first.clone();
        appended.messages.push(ModelMessage {
            role: ModelMessageRole::Context,
            source: ContextSourceKind::RuntimeHint,
            placement: crate::ContextPlacement::ConversationAppend,
            content: "cwd=/repo".to_string(),
        });
        prepare_openai_chat_completions_request_prefix_extension(
            &mut appended,
            Some(&first),
            "compatible:test",
            options,
        )
        .unwrap();
        let first_body: serde_json::Value = serde_json::from_str(
            &openai_chat_completions_request_body_with_stream(&first, options, false).unwrap(),
        )
        .unwrap();
        let appended_body: serde_json::Value = serde_json::from_str(
            &openai_chat_completions_request_body_with_stream(&appended, options, false).unwrap(),
        )
        .unwrap();
        assert_eq!(
            first_body["messages"].as_array().unwrap().as_slice(),
            &appended_body["messages"].as_array().unwrap()[..2]
        );

        let mut rewritten = test_request();
        rewritten.messages.push(ModelMessage {
            role: ModelMessageRole::User,
            source: ContextSourceKind::UserInstruction,
            placement: crate::ContextPlacement::ConversationAppend,
            content: "rewrite the repository request".to_string(),
        });
        prepare_openai_chat_completions_request_prefix_extension(
            &mut rewritten,
            Some(&first),
            "compatible:test",
            options,
        )
        .unwrap();
        assert_eq!(
            rewritten.messages.provider_continuity_warning(),
            Some("canonical_input_rewritten")
        );
        let mut next = rewritten.clone();
        prepare_openai_chat_completions_request_prefix_extension(
            &mut next,
            Some(&rewritten),
            "compatible:test",
            options,
        )
        .unwrap();
        assert_eq!(next.messages.provider_continuity_warning(), None);
    }

    /// Verifies OpenAI-compatible Chat Completions can preserve the canonical
    /// developer role on modern APIs while retaining the default system-role
    /// fallback required by older compatible backends.
    #[test]
    fn openai_chat_completions_messages_support_configurable_developer_role() {
        let request = test_request();

        let default_messages =
            openai_chat_completions_messages(&request, OpenAiDeveloperRole::System);
        assert_eq!(default_messages[0]["role"], "system");

        let developer_messages =
            openai_chat_completions_messages(&request, OpenAiDeveloperRole::Developer);
        assert_eq!(developer_messages[0]["role"], "developer");
    }

    /// Verifies canonical action evidence without a validated native call id is
    /// retained once in chronology through an explicitly neutral wrapper.
    ///
    /// Generic Chat Completions must never manufacture native tool identity or
    /// emit an unpaired `role: tool` message because strict compatible APIs
    /// reject that request shape.
    #[test]
    fn openai_chat_completions_wraps_unpaired_action_evidence_as_neutral_context() {
        let mut request = test_request();
        for message in [
            ModelMessage {
                role: ModelMessageRole::User,
                source: ContextSourceKind::UserInstruction,
                placement: crate::ContextPlacement::ConversationAppend,
                content: "USER_MARKER".to_string(),
            },
            ModelMessage {
                role: ModelMessageRole::Assistant,
                source: ContextSourceKind::TranscriptAssistant,
                placement: crate::ContextPlacement::ConversationAppend,
                content: "ASSISTANT_MARKER".to_string(),
            },
            ModelMessage {
                role: ModelMessageRole::Tool,
                source: ContextSourceKind::ActionResult,
                placement: crate::ContextPlacement::ConversationAppend,
                content: "CURRENT_ACTION_RESULT_MARKER".to_string(),
            },
            ModelMessage {
                role: ModelMessageRole::Tool,
                source: ContextSourceKind::TranscriptTool,
                placement: crate::ContextPlacement::ConversationAppend,
                content: "HISTORICAL_TOOL_RESULT_MARKER".to_string(),
            },
        ] {
            request.messages.push(message);
        }

        for (developer_role, expected_role) in [
            (OpenAiDeveloperRole::System, "system"),
            (OpenAiDeveloperRole::Developer, "developer"),
        ] {
            let messages = openai_chat_completions_messages(&request, developer_role);
            assert!(messages.iter().all(|message| message["role"] != "tool"));
            for marker in [
                "CURRENT_ACTION_RESULT_MARKER",
                "HISTORICAL_TOOL_RESULT_MARKER",
            ] {
                let matches = messages
                    .iter()
                    .filter(|message| {
                        message["content"]
                            .as_str()
                            .is_some_and(|content| content.contains(marker))
                    })
                    .collect::<Vec<_>>();
                assert_eq!(matches.len(), 1, "unexpected projection for {marker}");
                assert_eq!(matches[0]["role"], expected_role);
                assert!(
                    matches[0]["content"]
                        .as_str()
                        .unwrap()
                        .starts_with("[Mezzanine context; not user-authored]\n")
                );
            }
            let rendered = serde_json::to_string(&messages).unwrap();
            let ordered_markers = [
                "USER_MARKER",
                "ASSISTANT_MARKER",
                "CURRENT_ACTION_RESULT_MARKER",
                "HISTORICAL_TOOL_RESULT_MARKER",
            ];
            let positions = ordered_markers
                .map(|marker| rendered.find(marker).unwrap())
                .to_vec();
            assert!(positions.windows(2).all(|pair| pair[0] < pair[1]));
        }
    }

    /// Verifies a complete owner-matched native chain is replayed as one
    /// assistant declaration immediately followed by its matching tool result.
    #[test]
    fn openai_chat_completions_replays_complete_native_tool_chain() {
        let mut request = test_request();
        let arguments = serde_json::json!({
            "rationale": "inspect native continuity",
            "actions": [{
                "type": "say",
                "status": "final",
                "content_type": "text/plain; charset=utf-8",
                "text": "done"
            }]
        })
        .to_string();
        let assistant =
            crate::ProviderTranscriptEvent::validated_openai_chat_completions_assistant_tool_call(
                request.provider.clone(),
                "visible assistant text".to_string(),
                vec![serde_json::json!({
                    "id": "call-native-1",
                    "type": "function",
                    "function": {
                        "name": OPENAI_MAAP_FUNCTION_TOOL_NAME,
                        "arguments": arguments
                    }
                })],
            )
            .unwrap();
        let result = crate::ProviderTranscriptEvent::OpenAiChatCompletionsToolResult {
            provider_id: request.provider.clone(),
            tool_call_id: "call-native-1".to_string(),
            content: "[action_result action-1 say succeeded]".to_string(),
        };
        for event in [assistant, result] {
            request.messages.push(ModelMessage {
                role: ModelMessageRole::System,
                source: ContextSourceKind::TranscriptTool,
                placement: crate::ContextPlacement::ConversationAppend,
                content: event.to_transcript_content(),
            });
        }
        request.messages.push(ModelMessage {
            role: ModelMessageRole::User,
            source: ContextSourceKind::UserInstruction,
            placement: crate::ContextPlacement::ConversationAppend,
            content: "continue".to_string(),
        });

        let messages = openai_chat_completions_messages(&request, OpenAiDeveloperRole::Developer);
        let assistant_index = messages
            .iter()
            .position(|message| message["tool_calls"][0]["id"] == "call-native-1")
            .unwrap();

        assert_eq!(messages[assistant_index]["role"], "assistant");
        assert_eq!(
            messages[assistant_index]["content"],
            "visible assistant text"
        );
        assert_eq!(messages[assistant_index + 1]["role"], "tool");
        assert_eq!(
            messages[assistant_index + 1]["tool_call_id"],
            "call-native-1"
        );
        assert_eq!(messages[assistant_index + 2]["content"], "continue");
        assert!(
            serde_json::to_string(&messages)
                .unwrap()
                .find(crate::PROVIDER_TRANSCRIPT_EVENT_MARKER)
                .is_none()
        );
    }

    /// Verifies an incomplete native chain never emits an orphan tool message.
    /// Context assembly retains the neutral execution projection for this case;
    /// the renderer independently drops malformed hidden native fragments.
    #[test]
    fn openai_chat_completions_drops_incomplete_native_tool_chain() {
        let mut request = test_request();
        let assistant =
            crate::ProviderTranscriptEvent::validated_openai_chat_completions_assistant_tool_call(
                request.provider.clone(),
                String::new(),
                vec![serde_json::json!({
                    "id": "call-missing-result",
                    "type": "function",
                    "function": {
                        "name": OPENAI_MAAP_FUNCTION_TOOL_NAME,
                        "arguments": "{}"
                    }
                })],
            )
            .unwrap();
        request.messages.push(ModelMessage {
            role: ModelMessageRole::System,
            source: ContextSourceKind::TranscriptTool,
            placement: crate::ContextPlacement::ConversationAppend,
            content: assistant.to_transcript_content(),
        });
        request.messages.push(ModelMessage {
            role: ModelMessageRole::Tool,
            source: ContextSourceKind::ActionResult,
            placement: crate::ContextPlacement::ConversationAppend,
            content: "neutral result fallback".to_string(),
        });

        let messages = openai_chat_completions_messages(&request, OpenAiDeveloperRole::Developer);

        assert!(messages.iter().all(|message| message["role"] != "tool"));
        assert!(messages.iter().any(|message| {
            message["content"]
                .as_str()
                .is_some_and(|content| content.contains("neutral result fallback"))
        }));
        assert!(
            !serde_json::to_string(&messages)
                .unwrap()
                .contains("call-missing-result")
        );
    }

    /// Verifies legacy Chat Completions tool-result reduction keeps the native
    /// envelope while the assembled request carries only validated metadata.
    #[test]
    fn openai_chat_completions_replays_reduced_legacy_tool_results() {
        let mut request = test_request();
        let assistant =
            crate::ProviderTranscriptEvent::validated_openai_chat_completions_assistant_tool_call(
                request.provider.clone(),
                String::new(),
                vec![serde_json::json!({
                    "id": "call-legacy-1",
                    "type": "function",
                    "function": {
                        "name": OPENAI_MAAP_FUNCTION_TOOL_NAME,
                        "arguments": "{}"
                    }
                })],
            )
            .unwrap();
        let legacy = crate::ProviderTranscriptEvent::OpenAiChatCompletionsToolResult {
            provider_id: request.provider.clone(),
            tool_call_id: "call-legacy-1".to_string(),
            content: "[action_result a1 shell_command succeeded]\nerror_code: shell_failed\noutput:\nchat-legacy-secret-sentinel"
                .to_string(),
        };
        let reduced = legacy.sanitized_for_historical_replay().unwrap();
        for event in [assistant, reduced] {
            request.messages.push(ModelMessage {
                role: ModelMessageRole::System,
                source: ContextSourceKind::TranscriptTool,
                placement: crate::ContextPlacement::ConversationAppend,
                content: event.to_transcript_content(),
            });
        }
        request.messages.push(ModelMessage {
            role: ModelMessageRole::User,
            source: ContextSourceKind::UserInstruction,
            placement: crate::ContextPlacement::ConversationAppend,
            content: "continue".to_string(),
        });

        let messages = openai_chat_completions_messages(&request, OpenAiDeveloperRole::Developer);
        let rendered = serde_json::to_string(&messages).unwrap();
        let tool_index = messages
            .iter()
            .position(|message| message["tool_call_id"] == "call-legacy-1")
            .expect("reduced legacy tool result must keep its envelope");

        assert_eq!(messages[tool_index]["role"], "tool");
        let content = messages[tool_index]["content"].as_str().unwrap();
        assert!(content.contains("error_code: shell_failed"), "{content}");
        assert!(content.contains("historical_output: omitted"), "{content}");
        assert!(!rendered.contains("chat-legacy-secret-sentinel"));
    }

    /// Verifies runtime-derived context between hidden native records is moved
    /// after the complete assistant/tool pair on the Chat Completions wire.
    ///
    /// MCP search and manifest evidence can settle before the native result is
    /// appended. The provider request must preserve that evidence without
    /// breaking the adjacency required by Chat Completions tool continuity.
    #[test]
    fn openai_chat_completions_defers_interleaved_context_until_after_native_results() {
        let mut request = test_request();
        let assistant =
            crate::ProviderTranscriptEvent::validated_openai_chat_completions_assistant_tool_call(
                request.provider.clone(),
                String::new(),
                vec![serde_json::json!({
                    "id": "call-interleaved-1",
                    "type": "function",
                    "function": {
                        "name": OPENAI_MAAP_FUNCTION_TOOL_NAME,
                        "arguments": "{}"
                    }
                })],
            )
            .unwrap();
        let result = crate::ProviderTranscriptEvent::OpenAiChatCompletionsToolResult {
            provider_id: request.provider.clone(),
            tool_call_id: "call-interleaved-1".to_string(),
            content: "native result".to_string(),
        };
        for message in [
            ModelMessage {
                role: ModelMessageRole::System,
                source: ContextSourceKind::TranscriptTool,
                placement: crate::ContextPlacement::ConversationAppend,
                content: assistant.to_transcript_content(),
            },
            ModelMessage {
                role: ModelMessageRole::Context,
                source: ContextSourceKind::McpRetrievedManifest,
                placement: crate::ContextPlacement::ConversationAppend,
                content: "INTERLEAVED_MANIFEST".to_string(),
            },
            ModelMessage {
                role: ModelMessageRole::System,
                source: ContextSourceKind::TranscriptTool,
                placement: crate::ContextPlacement::ConversationAppend,
                content: result.to_transcript_content(),
            },
        ] {
            request.messages.push(message);
        }

        let messages = openai_chat_completions_messages(&request, OpenAiDeveloperRole::Developer);
        let assistant_index = messages
            .iter()
            .position(|message| message["tool_calls"][0]["id"] == "call-interleaved-1")
            .unwrap();

        assert_eq!(messages[assistant_index]["role"], "assistant");
        assert_eq!(messages[assistant_index + 1]["role"], "tool");
        assert_eq!(
            messages[assistant_index + 1]["tool_call_id"],
            "call-interleaved-1"
        );
        assert_eq!(messages[assistant_index + 2]["role"], "developer");
        assert!(
            messages[assistant_index + 2]["content"]
                .as_str()
                .unwrap()
                .contains("INTERLEAVED_MANIFEST")
        );
    }

    /// Verifies invalid compatibility values fail at the lower request-policy
    /// boundary with the stable invalid-argument category used by root error
    /// projection.
    #[test]
    fn openai_chat_completions_options_reject_invalid_values() {
        let options = BTreeMap::from([("developer_role".to_string(), "operator".to_string())]);

        let error = OpenAiChatCompletionsOptions::from_provider_options(&options).unwrap_err();

        assert_eq!(
            error.kind(),
            crate::ProviderRequestAssemblyErrorKind::InvalidArgs
        );
        assert!(error.message().contains("developer or system"));
    }

    /// Verifies generic streaming remains disabled by omission, accepts the
    /// documented string aliases, and rejects automatic capability guessing.
    #[test]
    fn openai_chat_completions_streaming_option_is_explicit() {
        let defaults = OpenAiChatCompletionsOptions::default();
        assert!(!defaults.streaming_enabled());

        for value in ["enabled", "enable", "true", "yes", "on"] {
            let options = BTreeMap::from([("streaming".to_string(), value.to_string())]);
            assert!(
                OpenAiChatCompletionsOptions::from_provider_options(&options)
                    .unwrap()
                    .streaming_enabled()
            );
        }
        for value in ["disabled", "disable", "false", "no", "off"] {
            let options = BTreeMap::from([("streaming".to_string(), value.to_string())]);
            assert!(
                !OpenAiChatCompletionsOptions::from_provider_options(&options)
                    .unwrap()
                    .streaming_enabled()
            );
        }

        let options = BTreeMap::from([("streaming".to_string(), "auto".to_string())]);
        let error = OpenAiChatCompletionsOptions::from_provider_options(&options).unwrap_err();
        assert!(error.message().contains("must be enabled or disabled"));
    }

    /// Verifies the stream-aware request builder changes only the explicit
    /// wire streaming field while the legacy wrapper remains unary.
    #[test]
    fn openai_chat_completions_request_body_uses_effective_stream_mode() {
        let request = test_request();
        let options = OpenAiChatCompletionsOptions::default();

        let unary: serde_json::Value =
            serde_json::from_str(&openai_chat_completions_request_body(&request, options).unwrap())
                .unwrap();
        let streaming: serde_json::Value = serde_json::from_str(
            &openai_chat_completions_request_body_with_stream(&request, options, true).unwrap(),
        )
        .unwrap();

        assert_eq!(unary["stream"], false);
        assert_eq!(streaming["stream"], true);
        assert!(streaming.get("stream_options").is_none());
    }

    /// Verifies standard SSE chunks can fragment a MAAP function name and
    /// arguments without exposing or parsing the call before finalization.
    #[test]
    fn openai_chat_completions_stream_accumulates_fragmented_tool_call() {
        let request = test_request();
        let arguments = serde_json::json!({
            "rationale": "streamed generic action",
            "actions": [{
                "type": "say",
                "status": "final",
                "content_type": "text/plain; charset=utf-8",
                "text": "done"
            }]
        })
        .to_string();
        let split = arguments.len() / 2;
        let mut decoder = OpenAiChatCompletionsStreamDecoder::default();
        let first = serde_json::json!({
            "model": "stream-model",
            "choices": [{
                "index": 0,
                "delta": {"tool_calls": [{
                    "index": 0,
                    "id": "call_1",
                    "type": "function",
                    "function": {
                        "name": "submit_maap_",
                        "arguments": &arguments[..split]
                    }
                }]},
                "finish_reason": null
            }]
        });
        let second = serde_json::json!({
            "choices": [{
                "index": 0,
                "delta": {"tool_calls": [{
                    "index": 0,
                    "function": {
                        "name": "action_batch",
                        "arguments": &arguments[split..]
                    }
                }]},
                "finish_reason": "tool_calls"
            }],
            "usage": {"prompt_tokens": 11, "completion_tokens": 7}
        });

        assert_eq!(
            decoder
                .push_event(&crate::SseEvent {
                    name: None,
                    data: first.to_string(),
                })
                .unwrap(),
            None
        );
        decoder
            .push_event(&crate::SseEvent {
                name: None,
                data: second.to_string(),
            })
            .unwrap();
        let response = decoder.finish(&request).unwrap();

        assert_eq!(response.model, "stream-model");
        assert_eq!(response.usage.input_tokens, 11);
        assert_eq!(response.usage.output_tokens, 7);
        assert_eq!(
            response.native_tool_calls.as_ref().unwrap()[0]["id"],
            "call_1"
        );
        assert_eq!(
            response.action_batch.unwrap().rationale,
            "streamed generic action"
        );
    }

    /// Verifies unary native MAAP parsing retains the exact call object while
    /// rejecting a recognized call whose missing identity cannot be replayed.
    #[test]
    fn openai_chat_completions_native_tool_calls_require_and_retain_ids() {
        let request = test_request();
        let arguments = serde_json::json!({
            "rationale": "retain native identity",
            "actions": [{
                "type": "say",
                "status": "final",
                "content_type": "text/plain; charset=utf-8",
                "text": "done"
            }]
        })
        .to_string();
        let body = |id: Option<&str>| {
            let mut call = serde_json::json!({
                "type": "function",
                "function": {
                    "name": OPENAI_MAAP_FUNCTION_TOOL_NAME,
                    "arguments": arguments
                }
            });
            if let Some(id) = id {
                call["id"] = serde_json::Value::String(id.to_string());
            }
            serde_json::json!({
                "model": "local-chat-model",
                "choices": [{
                    "finish_reason": "tool_calls",
                    "message": {
                        "role": "assistant",
                        "content": "",
                        "tool_calls": [call]
                    }
                }]
            })
            .to_string()
        };

        let parsed =
            parse_openai_chat_completions_response_body(&body(Some("call-unary-1")), &request)
                .unwrap();
        assert_eq!(
            parsed.native_tool_calls.as_ref().unwrap()[0]["id"],
            "call-unary-1"
        );

        let error = parse_openai_chat_completions_response_body(&body(None), &request).unwrap_err();
        assert!(error.to_string().contains("valid non-empty id"));
    }

    /// Verifies incomplete or malformed streams fail closed instead of
    /// projecting partial visible text as a successful provider response.
    #[test]
    fn openai_chat_completions_stream_requires_valid_terminal_json() {
        let request = test_request();
        let mut truncated = OpenAiChatCompletionsStreamDecoder::default();
        truncated
            .push_event(&crate::SseEvent {
                name: None,
                data: serde_json::json!({
                    "choices": [{
                        "index": 0,
                        "delta": {"content": "partial"},
                        "finish_reason": null
                    }]
                })
                .to_string(),
            })
            .unwrap();
        let error = truncated.finish(&request).unwrap_err();
        assert!(error.to_string().contains("before a terminal event"));

        let mut malformed = OpenAiChatCompletionsStreamDecoder::default();
        let error = malformed
            .push_event(&crate::SseEvent {
                name: None,
                data: "not-json".to_string(),
            })
            .unwrap_err();
        assert!(error.to_string().contains("invalid JSON"));
    }

    /// Verifies hallucinated or unsupported compatible tool calls fail as
    /// malformed provider output and retain the raw call for product-level
    /// diagnostics.
    #[test]
    fn openai_chat_completions_non_maap_tool_calls_are_malformed_output() {
        let message = serde_json::json!({
            "tool_calls": [
                {
                    "type": "function",
                    "function": {
                        "name": "unexpected_tool",
                        "arguments": {"value": true}
                    }
                }
            ]
        });

        let error = openai_chat_completions_maap_tool_arguments(&message).unwrap_err();

        assert!(error.message().contains("non-MAAP tool calls"));
        assert!(error.raw_text().contains("unexpected_tool"));
    }
}
