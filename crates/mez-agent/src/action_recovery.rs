//! Provider-independent MAAP action recovery policy.
//!
//! This module validates provider-emitted actions against the active request
//! surface and shapes non-effecting capability and repair continuations.
//! Product turn runners retain provider transport, retry budgets, durable
//! request promotion, and product-error projection.

use std::{collections::BTreeSet, fmt};

use crate::{
    AgentActionPayload, AgentCapability, AgentTurnNegotiation, AllowedAction, AllowedActionSet,
    CapabilityAvailability, CapabilityRequest, ContextSourceKind, MaapBatch, ModelInteractionKind,
    ModelMessage, ModelMessageRole, ModelRequest, ProviderTranscriptEvent, decide_capabilities,
    select_model_interaction_kind,
};

/// Maximum previous-response bytes included in one ephemeral MAAP repair prompt.
const MAAP_REPAIR_RAW_TEXT_LIMIT_BYTES: usize = 12 * 1024;

/// Prefix for bounded MAAP repair facts retained in durable chronology.
pub const MAAP_REPAIR_EVIDENCE_PREFIX: &str = "[MAAP repair evidence]\n";

/// Prefix for the ephemeral controller repair prompt, not the durable fact.
const MAAP_REPAIR_STATE_PREFIX: &str = "[MAAP repair state]\n";

/// Prefix for request-local guidance derived from the current repair state.
pub(crate) const MAAP_REPAIR_GUIDANCE_PREFIX: &str = "[MAAP missing-type correction]\n";

/// Result returned by provider-independent action recovery policy.
pub type ActionRecoveryResult<T> = Result<T, ActionRecoveryError>;

/// A deterministic action-surface or capability-negotiation failure.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActionRecoveryError {
    message: String,
}

impl ActionRecoveryError {
    /// Creates an invalid action-recovery failure with a stable diagnostic.
    fn invalid_args(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }

    /// Returns the stable model-facing diagnostic.
    pub fn message(&self) -> &str {
        &self.message
    }
}

impl fmt::Display for ActionRecoveryError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for ActionRecoveryError {}

/// Borrowed canonical inputs used to plan one provider batch continuation.
#[derive(Debug, Clone, Copy)]
pub struct BatchContinuationInput<'a> {
    /// Request that produced the current provider response.
    pub response_request: &'a ModelRequest,
    /// Raw provider response retained for an ephemeral repair excerpt.
    pub response_raw_text: &'a str,
    /// Parsed provider-authored MAAP batch.
    pub batch: &'a MaapBatch,
    /// Active request whose concrete action surface must be enforced.
    pub active_request: &'a ModelRequest,
}

/// Product validation failure retained across lower continuation planning.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BatchValidationFailure<Error> {
    /// Product error returned unchanged to the composition adapter.
    pub error: Error,
    /// Stable model-facing diagnostic used to construct repair context.
    pub message: String,
}

impl<Error> BatchValidationFailure<Error> {
    /// Preserves one product validation error and its model-facing diagnostic.
    pub fn new(error: Error, message: impl Into<String>) -> Self {
        Self {
            error,
            message: message.into(),
        }
    }
}

/// Non-terminal continuation decision for one parsed MAAP batch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BatchContinuationPlan {
    /// Send another capability or repair request before executing effects.
    Continue(Box<ModelRequest>),
    /// Execute the validated batch through product runtime adapters.
    Execute,
}

/// Stable identity for one capability continuation and its resulting surface.
///
/// The signature intentionally excludes model-authored reasons and accumulated
/// controller messages. Repeating the same requested capabilities with the
/// same resulting interaction and action surface cannot make execution
/// progress, even if prose changes between rounds.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct CapabilityContinuationSignature {
    capabilities: Vec<AgentCapability>,
    interaction_kind: String,
    allowed_actions: Vec<String>,
}

impl CapabilityContinuationSignature {
    /// Returns a stable diagnostic without reproducing model-authored text.
    pub(crate) fn diagnostic(&self) -> String {
        format!(
            "capabilities={} interaction={} allowed_actions={}",
            self.capabilities
                .iter()
                .map(|capability| capability.as_str())
                .collect::<Vec<_>>()
                .join(","),
            self.interaction_kind,
            self.allowed_actions.join(",")
        )
    }
}

/// Normalizes a capability batch and the continuation surface it produced.
pub(crate) fn capability_continuation_signature(
    batch: &MaapBatch,
    continuation: &ModelRequest,
) -> Option<CapabilityContinuationSignature> {
    let (requests, _) = capability_requests_and_incompatible_actions(batch);
    if requests.is_empty() {
        return None;
    }
    let mut capabilities = requests
        .into_iter()
        .map(|request| request.capability)
        .collect::<Vec<_>>();
    capabilities.sort_unstable();
    capabilities.dedup();
    Some(CapabilityContinuationSignature {
        capabilities,
        interaction_kind: continuation.interaction_kind.as_str().to_string(),
        allowed_actions: continuation
            .allowed_actions
            .action_type_names()
            .into_iter()
            .map(str::to_string)
            .collect(),
    })
}

/// Error retained when batch continuation cannot recover within its budget.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BatchContinuationError<ProductError> {
    /// Lower-owned action-surface or capability-negotiation failure.
    Recovery(ActionRecoveryError),
    /// Product-owned MAAP validation failure.
    Product(ProductError),
}

/// Terminal rejection of one provider batch after recovery is exhausted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BatchContinuationRejection<ProductError> {
    /// Original lower or product validation error.
    pub error: BatchContinuationError<ProductError>,
    /// Stable failure-summary stage identifying the rejected boundary.
    pub stage: &'static str,
}

/// Validates that the provider emitted only actions exposed in the active
/// request schema.
pub fn validate_batch_allowed_actions(
    batch: &MaapBatch,
    request: &ModelRequest,
) -> ActionRecoveryResult<()> {
    for action in &batch.actions {
        let action_type = action.action_type();
        let Some(allowed_action) = AllowedAction::from_action_type(action_type) else {
            return Err(ActionRecoveryError::invalid_args(format!(
                "maap action type {action_type} is not part of the provider action surface"
            )));
        };
        if !request.allowed_actions.contains(allowed_action) {
            return Err(ActionRecoveryError::invalid_args(format!(
                "maap action type {action_type} is not allowed during {} interaction",
                request.interaction_kind.as_str()
            )));
        }
    }
    Ok(())
}

/// Builds a capability continuation when a valid action is absent from the
/// current action surface.
pub fn disallowed_action_capability_continuation_request(
    previous_request: &ModelRequest,
    batch: &MaapBatch,
    validation_error: &str,
) -> Option<ModelRequest> {
    if !previous_request
        .allowed_actions
        .contains(AllowedAction::RequestCapability)
    {
        return None;
    }

    let mut requests = Vec::new();
    for action in &batch.actions {
        let action_type = action.action_type();
        let allowed_action = AllowedAction::from_action_type(action_type)?;
        if previous_request.allowed_actions.contains(allowed_action) {
            continue;
        }
        let capability = capability_for_allowed_action(allowed_action)?;
        if requests
            .iter()
            .any(|request: &CapabilityRequest| request.capability == capability)
        {
            continue;
        }
        requests.push(CapabilityRequest {
            capability,
            reason: format!(
                "needed to retry `{action_type}` after current action-surface validation rejected it: {validation_error}"
            ),
        });
    }

    if requests.is_empty() {
        return None;
    }

    let mut request = capability_continuation_request(previous_request, &requests);
    append_chronological_controller_evidence(
        &mut request,
        format!("capability_recovery=disallowed_action\nvalidation_error={validation_error}"),
    );
    Some(request)
}

/// Extracts capability requests from a non-executing capability negotiation.
///
/// A provider schema may allow the model to include a visible `say` alongside
/// one or more `request_capability` actions. Executable or blocking work is
/// rejected so the controller can update the action surface before effects run.
pub fn capability_requests_from_batch(
    batch: &MaapBatch,
) -> ActionRecoveryResult<Option<Vec<CapabilityRequest>>> {
    let (requests, incompatible_actions) = capability_requests_and_incompatible_actions(batch);
    if requests.is_empty() {
        return Ok(None);
    }
    if !incompatible_actions.is_empty() {
        let action_list = incompatible_actions.join(",");
        return Err(ActionRecoveryError::invalid_args(format!(
            "request_capability may only be combined with say actions; incompatible actions: {action_list}"
        )));
    }
    Ok(Some(requests))
}

/// Builds a recovery continuation for mixed capability and execution batches.
pub fn mixed_capability_continuation_request(
    previous_request: &ModelRequest,
    batch: &MaapBatch,
) -> Option<ModelRequest> {
    let (requests, incompatible_actions) = capability_requests_and_incompatible_actions(batch);
    if requests.is_empty() || incompatible_actions.is_empty() {
        return None;
    }
    let mut request = capability_continuation_request(previous_request, &requests);
    append_chronological_controller_evidence(
        &mut request,
        format!(
            "capability_recovery=mixed_batch\nrejected_non_capability_actions={}\nactions_executed=none",
            incompatible_actions.join(",")
        ),
    );
    Some(request)
}

/// Builds the next provider request after a non-executing capability request.
pub fn capability_continuation_request(
    previous_request: &ModelRequest,
    requests: &[CapabilityRequest],
) -> ModelRequest {
    let decisions = decide_capabilities(
        requests,
        CapabilityAvailability {
            mcp_available: !previous_request.available_mcp_tools.is_empty(),
            memory_enabled: previous_request.memory_actions_enabled,
            issues_enabled: previous_request.issue_actions_enabled,
        },
    );
    let mut request = previous_request.clone();

    let content = if decisions.len() == 1 {
        capability_decision_message(&requests[0], &decisions[0], &request.allowed_actions)
    } else {
        let mut lines = vec!["[capability decisions]".to_string()];
        for (capability_request, decision) in requests.iter().zip(&decisions) {
            lines.push(format!(
                "- capability={} decision={} reason={} controller_reason={}",
                capability_request.capability.as_str(),
                if decision.granted {
                    "granted"
                } else {
                    "denied"
                },
                capability_request.reason,
                decision.reason
            ));
        }
        lines.push(format!(
            "allowed_actions={}",
            request.allowed_actions.action_type_names().join(",")
        ));
        lines.join("\n")
    };
    select_model_interaction_kind(&mut request, ModelInteractionKind::CapabilityContinuation);
    let instruction = ModelInteractionKind::CapabilityContinuation
        .chronological_instruction()
        .unwrap_or_default();
    append_chronological_controller_evidence(
        &mut request,
        format!("[capability continuation]\n{instruction}\n{content}"),
    );
    request
}

/// Appends settled controller evidence after all prior chronology.
fn append_chronological_controller_evidence(request: &mut ModelRequest, content: String) {
    let insert_at = request.messages.len();
    request.messages.insert(
        insert_at,
        ModelMessage {
            role: ModelMessageRole::Context,
            source: ContextSourceKind::RuntimeHint,
            placement: crate::ContextPlacement::ConversationAppend,
            content: format!("[controller capability decision]\n{content}"),
        },
    );
}

/// Builds an append-only provider retry request that asks the model to repair
/// its previous MAAP response.
pub fn maap_repair_request(
    original_request: &ModelRequest,
    error_message: &str,
    raw_text: &str,
    attempt: usize,
) -> ModelRequest {
    let mut request = original_request.clone();
    complete_orphaned_deepseek_tool_calls(&mut request);
    select_model_interaction_kind(&mut request, ModelInteractionKind::MaapRepair);
    append_maap_repair_evidence(&mut request, error_message, attempt);
    request.messages.push(ModelMessage {
        role: ModelMessageRole::Context,
        source: ContextSourceKind::RuntimeHint,
        placement: crate::ContextPlacement::ConversationAppend,
        content: format!(
            "{MAAP_REPAIR_STATE_PREFIX}\
             attempt={attempt}\nvalidation_error={}\n\
             allowed_actions={}\nrequest_capability_available={}\n\
             previous_response_excerpt:\n{}",
            maap_repair_raw_text_excerpt(error_message),
            original_request
                .allowed_actions
                .action_type_names()
                .join(","),
            original_request
                .allowed_actions
                .contains(AllowedAction::RequestCapability),
            maap_repair_raw_text_excerpt(raw_text)
        ),
    });
    append_missing_action_type_correction(&mut request);
    request
}

/// Projects guidance from the current repair header and its immediate predecessor.
/// Actor redispatches carry the same header in a controller-owned reference block.
pub(crate) fn append_missing_action_type_correction(request: &mut ModelRequest) {
    if request.interaction_kind != ModelInteractionKind::MaapRepair {
        return;
    }
    let mut states = request.messages.iter().rev().filter_map(|message| {
        if message.role != ModelMessageRole::Context
            || message.source != ContextSourceKind::RuntimeHint
            || message.placement != crate::ContextPlacement::ConversationAppend
        {
            return None;
        }
        let content = message
            .content
            .strip_prefix("[MAAP repair scheduled]\n")
            .unwrap_or(&message.content);
        content.strip_prefix(MAAP_REPAIR_STATE_PREFIX)
    });
    let parse_header = |state: &str| {
        let mut header = state.lines();
        let attempt = header
            .next()?
            .strip_prefix("attempt=")?
            .parse::<usize>()
            .ok()?;
        let index = missing_action_type_index(header.next()?.strip_prefix("validation_error=")?);
        Some((attempt, index))
    };
    let Some((attempt, Some(index))) = states.next().and_then(parse_header) else {
        return;
    };
    let repeated =
        attempt > 1 && states.next().and_then(parse_header) == Some((attempt - 1, Some(index)));
    drop(states);
    let correction = missing_action_type_correction(request, index, repeated);
    request.messages.push(ModelMessage {
        role: ModelMessageRole::Context,
        source: ContextSourceKind::RuntimeHint,
        placement: crate::ContextPlacement::ConversationAppend,
        content: format!("{MAAP_REPAIR_GUIDANCE_PREFIX}{correction}"),
    });
}

/// Recognizes the parser's stable indexed omission, not null or invalid types.
fn missing_action_type_index(message: &str) -> Option<usize> {
    let message = message
        .strip_prefix("provider MAAP output is malformed: ")
        .unwrap_or(message);
    // The provider may append its existing hint after the parser diagnosis.
    let diagnostic = message.split_once("; ").map_or(message, |(first, _)| first);
    let index = diagnostic
        .strip_prefix("actions[")?
        .strip_suffix("].type is required")?;
    if index.is_empty() || !index.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    index.parse().ok()
}

/// Derives action fields from the active schema, not from rejected output.
fn missing_action_type_correction(request: &ModelRequest, index: usize, repeated: bool) -> String {
    let mut correction = format!(
        "Set `actions[{index}].type` to the exact allowed action name for the intended action. \
         Include a string `type` inside every object in `actions`, plus its required \
         action-specific fields. Return one complete replacement batch (not a fragment) \
         using the current response format.\n"
    );
    let schema = crate::schema::maap_action_batch_schema(
        &request.allowed_actions,
        &request.available_mcp_tools,
    );
    let allowed = request.allowed_actions.action_type_names();
    if let Some(branches) = schema
        .pointer("/properties/actions/items/anyOf")
        .and_then(serde_json::Value::as_array)
    {
        for branch in branches {
            let Some(name) = branch
                .pointer("/properties/type/enum/0")
                .and_then(serde_json::Value::as_str)
            else {
                continue;
            };
            if !allowed.contains(&name) {
                continue;
            }
            let Some(required) = branch["required"].as_array() else {
                continue;
            };
            let fields = required
                .iter()
                .filter_map(serde_json::Value::as_str)
                .filter(|field| *field != "type")
                .collect::<Vec<_>>();
            if !fields.is_empty() {
                use std::fmt::Write;
                let _ = writeln!(correction, "{name}: {}", fields.join(", "));
            }
        }
    }
    if repeated && request.allowed_actions.contains(AllowedAction::Say) {
        correction.push_str(concat!(
            "Example of a complete batch body for a text-only final reply; do not copy its content or change the task. Use the current response format to carry it.\n",
            "example_batch={\"rationale\":\"Report the completed check\",\"objective\":null,\"actions\":[{\"type\":\"say\",\"status\":\"final\",\"content_type\":\"text/plain; charset=utf-8\",\"text\":\"The check passed.\"}]}\n"
        ));
    }
    correction
}

/// Appends one bounded repair fact without retaining model-produced raw text.
///
/// The companion repair prompt may carry a bounded excerpt of malformed model
/// output so the immediate retry can correct it. Durable chronology retains
/// only this stable controller fact, which is sufficient to explain why the
/// recovery request occurred without persisting the malformed response body.
pub fn append_maap_repair_evidence(
    request: &mut ModelRequest,
    error_message: &str,
    attempt: usize,
) {
    let content = format!(
        "{MAAP_REPAIR_EVIDENCE_PREFIX}attempt={attempt}\nvalidation_error={}",
        maap_repair_raw_text_excerpt(error_message)
    );
    if request.messages.iter().any(|message| {
        message.source == ContextSourceKind::RuntimeHint
            && message.placement == crate::ContextPlacement::ConversationAppend
            && message.content == content
    }) {
        return;
    }
    request.messages.push(ModelMessage {
        role: ModelMessageRole::Context,
        source: ContextSourceKind::RuntimeHint,
        placement: crate::ContextPlacement::ConversationAppend,
        content,
    });
}

/// Appends chronological DeepSeek tool results for native calls left unanswered
/// in a failed request.
///
/// A provider may reject a request before Mezzanine receives a response when
/// restored native continuity contains an assistant tool-call message without
/// its required tool result. Completing those calls before a MAAP repair retry
/// makes the retry protocol-valid without changing durable transcript history.
fn complete_orphaned_deepseek_tool_calls(request: &mut ModelRequest) {
    let completed_tool_call_ids = request
        .messages
        .iter()
        .filter_map(|message| ProviderTranscriptEvent::from_transcript_content(&message.content))
        .filter_map(|event| match event {
            ProviderTranscriptEvent::DeepSeekToolResult { tool_call_id, .. } => Some(tool_call_id),
            _ => None,
        })
        .collect::<BTreeSet<_>>();
    let mut messages = Vec::with_capacity(request.messages.len());
    for message in &request.messages {
        messages.push(message.clone());
        let Some(ProviderTranscriptEvent::DeepSeekAssistantToolCall { tool_calls, .. }) =
            ProviderTranscriptEvent::from_transcript_content(&message.content)
        else {
            continue;
        };
        for tool_call_id in tool_calls
            .iter()
            .filter_map(|tool_call| tool_call.get("id")?.as_str())
            .filter(|tool_call_id| {
                !tool_call_id.is_empty() && !completed_tool_call_ids.contains(*tool_call_id)
            })
        {
            messages.push(ModelMessage {
                role: ModelMessageRole::System,
                source: ContextSourceKind::RuntimeHint,
                placement: crate::ContextPlacement::ConversationAppend,
                content: ProviderTranscriptEvent::DeepSeekToolResult {
                    tool_call_id: tool_call_id.to_string(),
                    content: "The prior tool call was rejected before Mezzanine could run its actions. Emit a new MAAP action batch if further work is needed.".to_string(),
                }
                .to_transcript_content(),
            });
        }
    }
    request.messages = messages.into();
}

/// Validates one parsed MAAP batch and derives its next controller decision.
///
/// Mixed capability batches are recovered before product validation. The
/// injected validator is called only after allowed-action checks and before
/// pure capability extraction, preserving one ordered policy for synchronous
/// and asynchronous product runners without importing product errors.
pub fn plan_batch_continuation<ProductError>(
    input: BatchContinuationInput<'_>,
    negotiation: &mut AgentTurnNegotiation<ModelRequest>,
    validate_product_batch: impl FnOnce() -> Result<(), BatchValidationFailure<ProductError>>,
) -> Result<BatchContinuationPlan, BatchContinuationRejection<ProductError>> {
    if let Some(next_request) =
        mixed_capability_continuation_request(input.response_request, input.batch)
    {
        negotiation.reset_recovery();
        return Ok(BatchContinuationPlan::Continue(Box::new(next_request)));
    }

    if let Err(error) = validate_batch_allowed_actions(input.batch, input.active_request) {
        let capability_recovery_base =
            if input.response_request.interaction_kind == ModelInteractionKind::MaapRepair {
                negotiation.durable_request()
            } else {
                input.response_request
            };
        if let Some(next_request) = disallowed_action_capability_continuation_request(
            capability_recovery_base,
            input.batch,
            error.message(),
        ) {
            negotiation.reset_recovery();
            return Ok(BatchContinuationPlan::Continue(Box::new(next_request)));
        }
        if negotiation.record_recovery_attempt() {
            let attempt = negotiation.recovery_attempts();
            negotiation.update_durable_request(|durable_request| {
                append_maap_repair_evidence(durable_request, error.message(), attempt);
            });
            negotiation
                .mark_recovery_stage(crate::recovery_attribution::RecoveryStage::AllowedActions);
            return Ok(BatchContinuationPlan::Continue(Box::new(
                maap_repair_request(
                    input.response_request,
                    error.message(),
                    input.response_raw_text,
                    negotiation.recovery_attempts(),
                ),
            )));
        }
        return Err(BatchContinuationRejection {
            error: BatchContinuationError::Recovery(error),
            stage: "allowed_actions",
        });
    }

    if let Err(failure) = validate_product_batch() {
        if negotiation.record_recovery_attempt() {
            let attempt = negotiation.recovery_attempts();
            negotiation
                .mark_recovery_stage(crate::recovery_attribution::RecoveryStage::BatchValidation);
            negotiation.update_durable_request(|durable_request| {
                append_maap_repair_evidence(durable_request, &failure.message, attempt);
            });
            return Ok(BatchContinuationPlan::Continue(Box::new(
                maap_repair_request(
                    input.response_request,
                    &failure.message,
                    input.response_raw_text,
                    negotiation.recovery_attempts(),
                ),
            )));
        }
        return Err(BatchContinuationRejection {
            error: BatchContinuationError::Product(failure.error),
            stage: "maap_validation",
        });
    }

    match capability_requests_from_batch(input.batch) {
        Ok(Some(capability_requests)) => {
            negotiation.reset_recovery();
            Ok(BatchContinuationPlan::Continue(Box::new(
                capability_continuation_request(input.response_request, &capability_requests),
            )))
        }
        Ok(None) => Ok(BatchContinuationPlan::Execute),
        Err(error) if negotiation.record_recovery_attempt() => {
            let attempt = negotiation.recovery_attempts();
            negotiation.mark_recovery_stage(
                crate::recovery_attribution::RecoveryStage::ControllerInvariant,
            );
            negotiation.update_durable_request(|durable_request| {
                append_maap_repair_evidence(durable_request, error.message(), attempt);
            });
            Ok(BatchContinuationPlan::Continue(Box::new(
                maap_repair_request(
                    input.response_request,
                    error.message(),
                    input.response_raw_text,
                    attempt,
                ),
            )))
        }
        Err(error) => Err(BatchContinuationRejection {
            error: BatchContinuationError::Recovery(error),
            stage: "capability_negotiation",
        }),
    }
}

/// Returns the coarse capability that exposes one concrete action type.
fn capability_for_allowed_action(action: AllowedAction) -> Option<AgentCapability> {
    match action {
        AllowedAction::ShellCommand | AllowedAction::ApplyPatch => Some(AgentCapability::Shell),
        AllowedAction::WebSearch => Some(AgentCapability::NetworkSearch),
        AllowedAction::FetchUrl => Some(AgentCapability::NetworkFetch),
        AllowedAction::McpServerSearch | AllowedAction::McpServerGet | AllowedAction::McpCall => {
            Some(AgentCapability::Mcp)
        }
        AllowedAction::SendMessage | AllowedAction::SpawnAgent | AllowedAction::CloseAgent => {
            Some(AgentCapability::Subagent)
        }
        AllowedAction::ConfigChange => Some(AgentCapability::ConfigChange),
        AllowedAction::MemorySearch | AllowedAction::MemoryStore => Some(AgentCapability::Memory),
        AllowedAction::IssueAdd
        | AllowedAction::IssueUpdate
        | AllowedAction::IssueQuery
        | AllowedAction::IssueDelete => Some(AgentCapability::Issues),
        AllowedAction::Say => Some(AgentCapability::RespondOnly),
        AllowedAction::ListAgents
        | AllowedAction::Wait
        | AllowedAction::RequestCapability
        | AllowedAction::RequestSkills
        | AllowedAction::CallSkill => None,
    }
}

/// Splits one MAAP batch into capability requests and non-say actions.
fn capability_requests_and_incompatible_actions(
    batch: &MaapBatch,
) -> (Vec<CapabilityRequest>, Vec<String>) {
    let mut requests = Vec::new();
    let mut incompatible_actions = Vec::new();
    for action in &batch.actions {
        match &action.payload {
            AgentActionPayload::RequestCapability { capability, reason } => {
                requests.push(CapabilityRequest {
                    capability: *capability,
                    reason: reason.clone(),
                });
            }
            AgentActionPayload::Say { .. } => {}
            _ => incompatible_actions.push(action.action_type().to_string()),
        }
    }
    (requests, incompatible_actions)
}

/// Renders one capability decision into stable developer context.
fn capability_decision_message(
    capability_request: &CapabilityRequest,
    decision: &crate::CapabilityDecision,
    allowed_actions: &AllowedActionSet,
) -> String {
    format!(
        "[capability {}]\ncapability={}\nreason={}\ncontroller_reason={}\nallowed_actions={}",
        if decision.granted {
            "granted"
        } else {
            "denied"
        },
        capability_request.capability.as_str(),
        capability_request.reason,
        decision.reason,
        allowed_actions.action_type_names().join(",")
    )
}

/// Returns a bounded UTF-8-safe excerpt of invalid provider MAAP output.
fn maap_repair_raw_text_excerpt(raw_text: &str) -> String {
    if raw_text.len() <= MAAP_REPAIR_RAW_TEXT_LIMIT_BYTES {
        return raw_text.to_string();
    }
    let mut end = MAAP_REPAIR_RAW_TEXT_LIMIT_BYTES;
    while !raw_text.is_char_boundary(end) {
        end = end.saturating_sub(1);
    }
    format!(
        "{}\n[truncated: original_bytes={}]",
        &raw_text[..end],
        raw_text.len()
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{AgentAction, SayStatus};

    /// Builds a minimal capability-decision request for recovery policy tests.
    fn request() -> ModelRequest {
        ModelRequest {
            provider: "openai".to_string(),
            model: "gpt-test".to_string(),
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
            memory_actions_enabled: true,
            issue_actions_enabled: true,
            interaction_kind: ModelInteractionKind::CapabilityDecision,
            allowed_actions: AllowedActionSet::capability_decision(),
            stop: None,
            messages: Vec::new().into(),
        }
    }

    /// Builds one MAAP batch with stable identity for recovery policy tests.
    fn batch(actions: Vec<AgentAction>) -> MaapBatch {
        MaapBatch {
            rationale: "exercise recovery policy".to_string(),

            actions,
        }
    }

    /// Builds one shell action that requires a capability beyond the initial
    /// capability-decision surface.
    fn shell_action() -> AgentAction {
        AgentAction {
            id: "action-shell".to_string(),

            payload: AgentActionPayload::ShellCommand {
                summary: "Inspect repository".to_string(),
                command: "git status --short".to_string(),
                interactive: false,
                stateful: false,
                timeout_ms: None,
            },
        }
    }

    /// Builds one model-authored shell capability request.
    fn shell_capability_action() -> AgentAction {
        AgentAction {
            id: "action-capability".to_string(),

            payload: AgentActionPayload::RequestCapability {
                capability: AgentCapability::Shell,
                reason: "inspect repository state".to_string(),
            },
        }
    }

    /// Allowed-action validation rejects actions outside the active request
    /// surface and accepts the same batch once that action is exposed.
    #[test]
    fn allowed_action_validation_tracks_the_active_request_surface() {
        let batch = batch(vec![shell_action()]);
        let mut request = request();

        let error = validate_batch_allowed_actions(&batch, &request).unwrap_err();
        assert!(
            error
                .message()
                .contains("not allowed during capability_decision")
        );

        request
            .allowed_actions
            .extend([AllowedAction::ShellCommand]);
        validate_batch_allowed_actions(&batch, &request).unwrap();
    }

    /// Capability extraction rejects a batch that could execute effects before
    /// the requested surface has been resolved by the controller.
    #[test]
    fn capability_extraction_rejects_mixed_executable_actions() {
        let batch = batch(vec![shell_capability_action(), shell_action()]);

        let error = capability_requests_from_batch(&batch).unwrap_err();

        assert_eq!(
            error.message(),
            "request_capability may only be combined with say actions; incompatible actions: shell_command"
        );
    }

    /// A capability continuation preserves the complete preceding action
    /// catalog while recording its controller decision in chronology.
    #[test]
    fn capability_continuation_exposes_granted_actions_and_context() {
        let mut original = request();
        original.model_capabilities = crate::ModelCapabilities::conservative_unknown_deepseek();
        let continuation = capability_continuation_request(
            &original,
            &[CapabilityRequest {
                capability: AgentCapability::Shell,
                reason: "inspect repository state".to_string(),
            }],
        );

        assert_eq!(continuation.turn_id, original.turn_id);
        assert_eq!(
            continuation.interaction_kind,
            ModelInteractionKind::CapabilityContinuation
        );
        assert_eq!(continuation.allowed_actions, original.allowed_actions);
        assert!(
            continuation
                .messages
                .last()
                .unwrap()
                .content
                .contains("[capability continuation]")
        );
        assert!(
            continuation
                .messages
                .last()
                .unwrap()
                .content
                .contains("[controller capability decision]")
        );
        assert!(!continuation.messages.iter().any(|message| {
            message
                .content
                .contains("[Mezzanine interaction mode: capability_continuation]")
        }));
        assert_eq!(
            ModelInteractionKind::CapabilityContinuation.expected_cache_break_reason(),
            None
        );
        assert_eq!(
            continuation.model_capabilities, original.model_capabilities,
            "capability continuations must retain the selected model contract"
        );
    }

    /// A disallowed executable action is converted into capability routing
    /// without widening the session-owned action catalog.
    #[test]
    fn disallowed_action_recovery_routes_through_capability_policy() {
        let original = request();
        let continuation = disallowed_action_capability_continuation_request(
            &original,
            &batch(vec![shell_action()]),
            "shell_command is not allowed",
        )
        .unwrap();

        assert_eq!(continuation.allowed_actions, original.allowed_actions);
        assert!(continuation.messages.iter().any(|message| {
            message
                .content
                .contains("capability_recovery=disallowed_action")
        }));
    }

    /// Repair requests retain the original request as immutable durable input
    /// while bounding invalid provider text at a valid UTF-8 character boundary.
    #[test]
    fn maap_repair_requests_are_ephemeral_and_utf8_bounded() {
        let mut original = request();
        original.model_capabilities = crate::ModelCapabilities::conservative_unknown_deepseek();
        let raw_text = "é".repeat(7_000);

        let repair = maap_repair_request(&original, "invalid action batch", &raw_text, 2);

        assert_eq!(
            original.interaction_kind,
            ModelInteractionKind::CapabilityDecision
        );
        assert!(original.messages.is_empty());
        assert_eq!(repair.interaction_kind, ModelInteractionKind::MaapRepair);
        let content = &repair.messages.last().unwrap().content;
        assert!(content.contains("attempt=2\nvalidation_error=invalid action batch"));
        assert!(content.contains("[truncated: original_bytes=14000]"));
        assert!(content.contains("request_capability_available=true"));
        assert_eq!(
            repair.messages.last().unwrap().role,
            ModelMessageRole::Context
        );
        assert_eq!(
            repair.messages.last().unwrap().placement,
            crate::ContextPlacement::ConversationAppend
        );
        assert_eq!(
            repair.model_capabilities, original.model_capabilities,
            "MAAP repairs must retain the selected model contract"
        );
    }

    #[test]
    fn missing_action_type_repair_guides_replacement_without_an_excerpt() {
        let mut original = request();
        original.allowed_actions = AllowedActionSet::supported();
        let diagnostic = "provider MAAP output is malformed: actions[1].type is required";
        let first = maap_repair_request(&original, diagnostic, "", 1);
        let guidance = &first.messages.last().unwrap().content;
        assert!(guidance.contains("Set `actions[1].type`"));
        assert!(guidance.contains("every object in `actions`"));
        assert!(guidance.contains("say: status, content_type, text"));
        assert!(!guidance.contains("example_batch="));

        let repeated = maap_repair_request(&first, diagnostic, "", 2);
        let guidance = &repeated.messages.last().unwrap().content;
        let example = guidance
            .lines()
            .find_map(|line| line.strip_prefix("example_batch="))
            .expect("a repeated omission should include a complete example");
        let batch =
            crate::maap::parse_maap_action_batch_json_for_turn(example, "turn-1", "agent-1")
                .unwrap();
        assert_eq!(batch.actions.len(), 1);
        assert!(matches!(
            batch.actions[0].payload,
            AgentActionPayload::Say { .. }
        ));

        let unrelated = maap_repair_request(&first, "actions[1].type must be a string", "", 2);
        assert!(
            !unrelated
                .messages
                .last()
                .unwrap()
                .content
                .contains("Set `actions[1].type`")
        );
        for prior_diagnostic in [
            "actions[0].type is required",
            "actions[1].type must be a string",
        ] {
            let prior = maap_repair_request(&original, prior_diagnostic, "", 1);
            let next = maap_repair_request(&prior, diagnostic, "", 2);
            let guidance = &next.messages.last().unwrap().content;
            assert!(guidance.contains("Set `actions[1].type`"));
            assert!(!guidance.contains("example_batch="));
        }
        let continuation = capability_continuation_request(&first, &[]);
        let restarted = maap_repair_request(&continuation, diagnostic, "", 1);
        assert!(
            !restarted
                .messages
                .last()
                .unwrap()
                .content
                .contains("example_batch=")
        );
        let after_unrelated = maap_repair_request(&unrelated, diagnostic, "", 3);
        assert!(
            !after_unrelated
                .messages
                .last()
                .unwrap()
                .content
                .contains("example_batch=")
        );
        let mut narrow = request();
        narrow.allowed_actions = AllowedActionSet::from_actions([AllowedAction::ListAgents]);
        assert!(!narrow.allowed_actions.contains(AllowedAction::Say));
        let narrow = maap_repair_request(&narrow, diagnostic, "", 1);
        let narrow = maap_repair_request(&narrow, diagnostic, "", 2);
        assert!(
            !narrow
                .messages
                .last()
                .unwrap()
                .content
                .contains("example_batch=")
        );
        assert!(!narrow.messages.last().unwrap().content.contains("say:"));
    }

    /// Verifies MAAP repair completes only orphaned DeepSeek native tool calls.
    ///
    /// DeepSeek rejects an assistant tool-call message without a matching tool
    /// result, while duplicating a result for a completed call would also
    /// corrupt transcript continuity. The repair request must add one
    /// ephemeral result for the orphan and preserve the already paired call.
    #[test]
    fn maap_repair_completes_only_orphaned_deepseek_tool_calls() {
        let paired_assistant = ProviderTranscriptEvent::DeepSeekAssistantToolCall {
            content: String::new(),
            reasoning_content: None,
            tool_calls: vec![serde_json::json!({"id": "call_paired"})],
        };
        let orphaned_assistant = ProviderTranscriptEvent::DeepSeekAssistantToolCall {
            content: String::new(),
            reasoning_content: None,
            tool_calls: vec![serde_json::json!({"id": "call_orphaned"})],
        };
        let paired_result = ProviderTranscriptEvent::DeepSeekToolResult {
            tool_call_id: "call_paired".to_string(),
            content: "completed".to_string(),
        };
        let mut original = request();
        original.messages = vec![
            ModelMessage {
                role: ModelMessageRole::System,
                source: ContextSourceKind::Transcript,
                placement: crate::ContextPlacement::ConversationAppend,
                content: paired_assistant.to_transcript_content(),
            },
            ModelMessage {
                role: ModelMessageRole::System,
                source: ContextSourceKind::Transcript,
                placement: crate::ContextPlacement::ConversationAppend,
                content: paired_result.to_transcript_content(),
            },
            ModelMessage {
                role: ModelMessageRole::System,
                source: ContextSourceKind::Transcript,
                placement: crate::ContextPlacement::ConversationAppend,
                content: orphaned_assistant.to_transcript_content(),
            },
        ]
        .into();

        let repair = maap_repair_request(&original, "continuity rejected", "", 1);
        let completed_ids = repair
            .messages
            .iter()
            .filter_map(|message| {
                ProviderTranscriptEvent::from_transcript_content(&message.content)
            })
            .filter_map(|event| match event {
                ProviderTranscriptEvent::DeepSeekToolResult { tool_call_id, .. } => {
                    Some(tool_call_id)
                }
                _ => None,
            })
            .collect::<Vec<_>>();

        assert_eq!(completed_ids, vec!["call_paired", "call_orphaned"]);
        assert_eq!(original.messages.len(), 3);
    }

    /// Capability extraction permits visible say output alongside one or more
    /// non-effecting capability requests.
    #[test]
    fn capability_extraction_allows_say_actions() {
        let say = AgentAction {
            id: "action-say".to_string(),

            payload: AgentActionPayload::Say {
                status: SayStatus::Progress,
                text: "Requesting shell access.".to_string(),
                content_type: "text/plain; charset=utf-8".to_string(),
            },
        };

        let requests = capability_requests_from_batch(&batch(vec![say, shell_capability_action()]))
            .unwrap()
            .unwrap();

        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].capability, AgentCapability::Shell);
    }

    /// Ordered continuation planning handles mixed capability batches before
    /// invoking product validation so no executable action is inspected or run.
    #[test]
    fn batch_continuation_recovers_mixed_capabilities_before_product_validation() {
        let request = request();
        let batch = batch(vec![shell_capability_action(), shell_action()]);
        let mut negotiation = AgentTurnNegotiation::new(request.clone(), 2);

        let plan = plan_batch_continuation(
            BatchContinuationInput {
                response_request: &request,
                response_raw_text: "mixed response",
                batch: &batch,
                active_request: &request,
            },
            &mut negotiation,
            || -> Result<(), BatchValidationFailure<String>> {
                panic!("mixed capability recovery must precede product validation")
            },
        )
        .unwrap();

        let BatchContinuationPlan::Continue(continuation) = plan else {
            panic!("mixed capability batch must produce a continuation")
        };
        assert!(
            continuation
                .messages
                .last()
                .unwrap()
                .content
                .contains("capability_recovery=mixed_batch")
        );
    }

    /// Product validation failures retain their original error after the shared
    /// repair budget is consumed while exposing a stable summary stage.
    #[test]
    fn batch_continuation_preserves_product_failure_after_repair_exhaustion() {
        let mut request = request();
        request.interaction_kind = ModelInteractionKind::ActionExecution;
        request
            .allowed_actions
            .extend([AllowedAction::ShellCommand]);
        let batch = batch(vec![shell_action()]);
        let mut negotiation = AgentTurnNegotiation::new(request.clone(), 1);
        let input = BatchContinuationInput {
            response_request: &request,
            response_raw_text: "invalid response",
            batch: &batch,
            active_request: &request,
        };

        let first = plan_batch_continuation(input, &mut negotiation, || {
            Err(BatchValidationFailure::new(
                "product-error",
                "shell validation failed",
            ))
        })
        .unwrap();
        assert!(matches!(first, BatchContinuationPlan::Continue(_)));

        let rejection = plan_batch_continuation(input, &mut negotiation, || {
            Err(BatchValidationFailure::new(
                "product-error",
                "shell validation failed",
            ))
        })
        .unwrap_err();
        assert_eq!(rejection.stage, "maap_validation");
        assert_eq!(
            rejection.error,
            BatchContinuationError::Product("product-error")
        );
    }
}
