//! Provider-independent MAAP action batches, parsing, and validation.
//!
//! This module owns the canonical model-authored action representation and its
//! deterministic JSON boundary. Validation accepts active-turn identity, MCP
//! manifest data, and a narrow shell-policy callback; concrete turn records,
//! shell execution, registry lookup, and runtime effects remain product-owned.

use std::collections::BTreeSet;
use std::fmt;

use crate::issues::{
    IssueQueryValidation, IssueUpdateValidation, validate_issue_body,
    validate_issue_dependency_ids, validate_issue_kind, validate_issue_notes, validate_issue_query,
    validate_issue_title, validate_issue_update,
};
use crate::semantic_patch::{
    try_convert_unified_diff_to_mez_patch,
    validate_apply_patch_payload as validate_agent_apply_patch_payload,
};
use crate::{AgentActionResultIdentity, AgentCapability, McpPromptTool, SubagentSessionMode};
use serde_json::Value;

/// Result returned by MAAP parsing and validation contracts.
pub type MaapContractResult<T> = Result<T, MaapContractError>;

/// A deterministic model-authored MAAP contract failure.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MaapContractError {
    message: String,
    action_type_failure: Option<(usize, ActionTypeShape)>,
}

/// Allowlisted structural observation, never a discriminator value.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ActionTypeShape {
    Unavailable,
    NotObject,
    Absent,
    String,
    WrongKind,
}

impl ActionTypeShape {
    pub(crate) fn observe(value: Option<&Value>) -> Self {
        let Some(value) = value else {
            return Self::Unavailable;
        };
        let Some(object) = value.as_object() else {
            return Self::NotObject;
        };
        match object.get("type") {
            None => Self::Absent,
            Some(Value::String(_)) => Self::String,
            Some(_) => Self::WrongKind,
        }
    }
}

impl MaapContractError {
    /// Creates an invalid MAAP contract failure with a stable diagnostic.
    pub fn invalid_args(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            action_type_failure: None,
        }
    }

    pub(crate) fn action_type_failure(&self) -> Option<(usize, ActionTypeShape)> {
        self.action_type_failure
    }

    /// Returns the stable model-facing diagnostic.
    pub fn message(&self) -> &str {
        &self.message
    }
}

impl fmt::Display for MaapContractError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for MaapContractError {}

fn validate_agent_contract<E: fmt::Display>(result: Result<(), E>) -> MaapContractResult<()> {
    result.map_err(|error| MaapContractError::invalid_args(error.to_string()))
}

/// Validates one required string field without changing provider-authored text.
fn validate_non_empty(field: &str, value: &str) -> MaapContractResult<()> {
    if value.is_empty() {
        Err(MaapContractError::invalid_args(format!(
            "{field} must not be empty"
        )))
    } else {
        Ok(())
    }
}

// MAAP action and result data structures.

/// Canonical content type for plain model-authored user-facing text.
pub const AGENT_OUTPUT_TEXT_PLAIN_CONTENT_TYPE: &str = "text/plain; charset=utf-8";
/// Canonical content type for markdown model-authored user-facing text.
pub const AGENT_OUTPUT_TEXT_MARKDOWN_CONTENT_TYPE: &str = "text/markdown; charset=utf-8";
/// Canonical content type for diff model-authored user-facing text.
pub const AGENT_OUTPUT_TEXT_DIFF_CONTENT_TYPE: &str = "text/x-diff; charset=utf-8";

/// Returns whether a string satisfies the agent skill-name grammar.
///
/// Skill names are non-empty lowercase ASCII identifiers containing letters,
/// digits, or hyphens, with at least one alphanumeric character.
pub fn is_valid_skill_name(name: &str) -> bool {
    !name.is_empty()
        && name
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
        && name
            .bytes()
            .any(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit())
}

/// Normalizes the optional media type on a model-authored user-facing action.
pub fn normalize_agent_output_content_type(content_type: Option<&str>) -> String {
    match content_type
        .map(str::trim)
        .unwrap_or_default()
        .to_ascii_lowercase()
        .as_str()
    {
        "" | "text/plain" | "text/plain;charset=utf-8" | "text/plain; charset=utf-8" => {
            AGENT_OUTPUT_TEXT_PLAIN_CONTENT_TYPE.to_string()
        }
        "text/markdown" | "text/markdown;charset=utf-8" | "text/markdown; charset=utf-8" => {
            AGENT_OUTPUT_TEXT_MARKDOWN_CONTENT_TYPE.to_string()
        }
        "text/diff"
        | "text/diff;charset=utf-8"
        | "text/diff; charset=utf-8"
        | "text/x-diff"
        | "text/x-diff;charset=utf-8"
        | "text/x-diff; charset=utf-8" => AGENT_OUTPUT_TEXT_DIFF_CONTENT_TYPE.to_string(),
        _ => content_type.unwrap_or_default().trim().to_string(),
    }
}

/// Normalizes common model-authored `send_message` media aliases before MMP delivery.
///
/// The MMP transport remains strict about canonical metadata. Keeping this
/// normalization in the provider-independent contract lets streaming previews
/// and authoritative execution classify the same message source without
/// treating the preview as delivery acceptance.
pub fn normalize_maap_message_content_type(content_type: &str) -> String {
    match content_type.trim().to_ascii_lowercase().as_str() {
        "text/plain" | "text/plain;charset=utf-8" | "text/plain; charset=utf-8" => {
            "text/plain; charset=utf-8".to_string()
        }
        "application/json" => "application/json".to_string(),
        _ => content_type.to_string(),
    }
}

/// Returns whether a normalized or raw media type should use markdown display.
pub fn agent_output_content_type_is_markdown(content_type: &str) -> bool {
    normalize_agent_output_content_type(Some(content_type))
        == AGENT_OUTPUT_TEXT_MARKDOWN_CONTENT_TYPE
}

/// Returns whether a normalized or raw media type should use diff display.
pub fn agent_output_content_type_is_diff(content_type: &str) -> bool {
    normalize_agent_output_content_type(Some(content_type)) == AGENT_OUTPUT_TEXT_DIFF_CONTENT_TYPE
}

/// Declares whether a `say` action is conversational progress, a final answer,
/// or a terminal blocker that requires user/external input before progress can
/// continue.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SayStatus {
    /// Informational text while the task remains active.
    Progress,
    /// Final user-facing response for a completed goal.
    Final,
    /// Terminal user-facing blocker that is not an approval wait.
    Blocked,
}

impl SayStatus {
    /// Parses the provider-authored status string for a `say` action.
    ///
    /// # Parameters
    /// - `value`: Raw JSON string value from the provider response.
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "progress" => Some(Self::Progress),
            "final" => Some(Self::Final),
            "blocked" => Some(Self::Blocked),
            _ => None,
        }
    }

    /// Returns the compact JSON spelling for this status.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Progress => "progress",
            Self::Final => "final",
            Self::Blocked => "blocked",
        }
    }

    /// Returns whether this status is terminal for action-batch inference.
    pub fn is_terminal(self) -> bool {
        matches!(self, Self::Final | Self::Blocked)
    }
}

/// Carries Agent Action Payload state for this subsystem.
///
/// The type keeps related data explicit so callers can inspect and move
/// structured runtime state without parsing display text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AgentActionPayload {
    /// Represents the Say case for this enumeration.
    ///
    /// Callers use this variant to describe one explicit state or command path
    /// without relying on stringly typed status values.
    Say {
        /// Indicates whether this visible text is progress, final, or blocked.
        status: SayStatus,
        /// Stores the text value for this data structure.
        ///
        /// The field is part of structured state exchanged across this module
        /// boundary and should remain aligned with the owning type invariant.
        text: String,
        /// HTTP-style media type for `text`.
        ///
        /// The runtime uses this only for presentation decisions; transcript
        /// and copy paths preserve the raw `text` value.
        content_type: String,
    },
    /// Requests a coarse capability without executing an external effect.
    RequestCapability {
        /// Capability name requested by the model.
        capability: AgentCapability,
        /// Model-authored explanation for why the capability is needed.
        reason: String,
    },
    /// Requests the effective skill catalog for the current pane context.
    RequestSkills,
    /// Requests that one named skill be loaded into model context.
    CallSkill {
        /// Skill name to resolve from the effective catalog.
        name: String,
        /// Optional semantic argument appended under an Additional context
        /// heading when the skill is loaded.
        additional_context: Option<String>,
    },
    /// Represents the Shell Command case for this enumeration.
    ///
    /// Callers use this variant to describe one explicit state or command path
    /// without relying on stringly typed status values.
    ShellCommand {
        /// Stores the summary value for this data structure.
        ///
        /// The field is part of structured state exchanged across this module
        /// boundary and should remain aligned with the owning type invariant.
        summary: String,
        /// Stores the command value for this data structure.
        ///
        /// The field is part of structured state exchanged across this module
        /// boundary and should remain aligned with the owning type invariant.
        command: String,
        /// Stores the interactive value for this data structure.
        ///
        /// The field is part of structured state exchanged across this module
        /// boundary and should remain aligned with the owning type invariant.
        interactive: bool,
        /// Stores the stateful value for this data structure.
        ///
        /// The field is part of structured state exchanged across this module
        /// boundary and should remain aligned with the owning type invariant.
        stateful: bool,
        /// Stores the timeout ms value for this data structure.
        ///
        /// The field is part of structured state exchanged across this module
        /// boundary and should remain aligned with the owning type invariant.
        timeout_ms: Option<u64>,
    },
    /// Applies a patch through the pane shell.
    ApplyPatch {
        /// Mezzanine patch block beginning with `*** Begin Patch`.
        patch: String,
        /// Optional strip count. Unsupported for Mezzanine `apply_patch`.
        strip: Option<u64>,
    },
    /// Performs a provider-independent web search through runtime HTTP.
    WebSearch {
        /// Search query.
        query: String,
        /// Optional domains to constrain the search query.
        domains: Vec<String>,
        /// Optional recency filter in days when supported by the backend.
        recency_days: Option<u64>,
        /// Optional maximum result count.
        max_results: Option<u64>,
    },
    /// Fetches one HTTP(S) URL through runtime HTTP.
    FetchUrl {
        /// URL to fetch.
        url: String,
        /// Optional response format hint.
        format: Option<String>,
        /// Optional maximum number of bytes to print.
        max_bytes: Option<u64>,
    },
    /// Searches persistent memory through the runtime-owned memory store.
    MemorySearch {
        /// Search query used for memory FTS and deterministic retrieval.
        query: String,
        /// Maximum number of records to return.
        limit: Option<u64>,
    },
    /// Stores one agent-authored persistent memory through the runtime.
    MemoryStore {
        /// Durable memory taxonomy label.
        kind: String,
        /// Retrieval priority from 0 to 100.
        priority: Option<u64>,
        /// Optional target scope hint: global or project.
        scope: Option<String>,
        /// Search/index terms stored with the memory content.
        keywords: Vec<String>,
        /// Durable memory body.
        content: String,
        /// Optional retention period in days.
        expires_in_days: Option<u64>,
    },
    /// Lists requester-visible agents through runtime-owned discovery.
    ListAgents {
        /// Optional agent-type filter: primary, subagent, internal, or all.
        ///
        /// Absent means the primary-agent-only default.
        agent_type: Option<String>,
        /// Optional discovery audience; omission or null defaults to the requester project.
        scope: Option<String>,
    },
    /// Adds one local project issue through the runtime-owned issue store.
    IssueAdd {
        /// Issue kind: defect or task.
        kind: String,
        /// Optional initial issue workflow state; omitted issues start open.
        state: Option<String>,
        /// Optional scheduling priority from 0 to 100.
        priority: Option<u64>,
        /// Single-line issue title.
        title: String,
        /// Optional issue detail text.
        body: Option<String>,
        /// Optional mutable progress or handoff notes.
        notes: Option<String>,
        /// Issue ids that this new issue depends on.
        depends_on: Vec<String>,
    },
    /// Updates one local project issue through the runtime-owned issue store.
    IssueUpdate {
        /// Issue id to update.
        id: String,
        /// Optional replacement issue kind: defect or task.
        kind: Option<String>,
        /// Optional replacement issue workflow state: open, in-progress, or resolved.
        state: Option<String>,
        /// Optional replacement scheduling priority from 0 to 100.
        priority: Option<u64>,
        /// Optional replacement single-line issue title.
        title: Option<String>,
        /// Optional replacement issue detail text.
        body: Option<String>,
        /// Clear existing issue detail text.
        clear_body: bool,
        /// Optional replacement mutable progress or handoff notes.
        notes: Option<String>,
        /// Clear existing mutable progress or handoff notes.
        clear_notes: bool,
        /// Optional replacement dependency issue ids.
        depends_on: Option<Vec<String>>,
        /// Clear existing dependency issue ids.
        clear_depends_on: bool,
    },
    /// Queries local project issues through the runtime-owned issue store.
    IssueQuery {
        /// Optional issue kind filter: defect or task.
        kind: Option<String>,
        /// Optional issue state filter: open, in-progress, or resolved.
        state: Option<String>,
        /// Optional ID/title/body substring filter.
        text: Option<String>,
        /// Optional maximum records to return.
        limit: Option<u64>,
        /// Forces a store refresh despite an unchanged successful query in the
        /// current logical turn.
        refresh: bool,
    },
    /// Deletes one local project issue through the runtime-owned issue store.
    IssueDelete {
        /// Issue id to delete.
        id: String,
    },
    /// Represents the Send Message case for this enumeration.
    ///
    /// Callers use this variant to describe one explicit state or command path
    /// without relying on stringly typed status values.
    SendMessage {
        /// Reserves request lifecycle evidence at acceptance; omission is false.
        expect_reply: bool,
        /// Stores the recipient value for this data structure.
        ///
        /// The field is part of structured state exchanged across this module
        /// boundary and should remain aligned with the owning type invariant.
        recipient: String,
        /// Optional delivery audience; omission defaults to the sender project.
        scope: Option<String>,
        /// Stores the content type value for this data structure.
        ///
        /// The field is part of structured state exchanged across this module
        /// boundary and should remain aligned with the owning type invariant.
        content_type: String,
        /// Stores the payload value for this data structure.
        ///
        /// The field is part of structured state exchanged across this module
        /// boundary and should remain aligned with the owning type invariant.
        payload: String,
        /// Optional correlation id set by the sender.
        ///
        /// Replies are expected to set this to the id of the message they
        /// answer; the runtime defaults it to the sending turn when omitted.
        correlation_id: Option<String>,
    },
    /// Parks the current turn until model-originated MMP peer mail arrives.
    ///
    /// This action is exclusively for waiting on another agent after MMP
    /// coordination. It is not a general sleep, delay, polling, user-input,
    /// process, network, or external-event primitive.
    Wait {
        /// Actual accepted ID of an earlier tracked send in this conversation.
        for_message: Option<String>,
        /// One frozen recipient; required when the accepted send was fanout.
        from_agent: Option<String>,
    },
    /// Represents the Spawn Agent case for this enumeration.
    ///
    /// Callers use this variant to describe one explicit state or command path
    /// without relying on stringly typed status values.
    SpawnAgent {
        /// Stores the role value for this data structure.
        ///
        /// The field is part of structured state exchanged across this module
        /// boundary and should remain aligned with the owning type invariant.
        role: String,
        /// Stores the placement value for this data structure.
        ///
        /// The field is part of structured state exchanged across this module
        /// boundary and should remain aligned with the owning type invariant.
        placement: String,
        /// Stores the cooperation mode value for this data structure.
        ///
        /// The field is part of structured state exchanged across this module
        /// boundary and should remain aligned with the owning type invariant.
        cooperation_mode: String,
        /// Stores the read scopes value for this data structure.
        ///
        /// `None` preserves an omitted declaration so the runtime can inherit
        /// the parent authority; `Some(Vec::new())` explicitly denies it.
        read_scopes: Option<Vec<String>>,
        /// Stores the write scopes value for this data structure.
        ///
        /// `None` preserves an omitted declaration so the runtime can inherit
        /// the parent authority; `Some(Vec::new())` explicitly denies it.
        write_scopes: Option<Vec<String>>,
        /// Optional child conversation initialization mode.
        ///
        /// Omission preserves the existing isolated child-session behavior.
        session_mode: Option<SubagentSessionMode>,
        /// Optional explicit child model-size selection.
        ///
        /// The value is valid only when paired with `reasoning_effort`. The
        /// pair selects the child’s initial turn when one is started and always
        /// becomes the child’s durable agent-scoped model profile, including
        /// the first peer-message turn of an idle persistent child.
        size: Option<String>,
        /// Optional explicit child reasoning selection.
        ///
        /// The value is valid only when paired with `size` and is carried by
        /// the same durable child profile.
        reasoning_effort: Option<String>,
        /// Whether the child is one-shot or reusable through MMP.
        lifetime: crate::SubagentLifetime,
        /// Parent-assigned durable objective for a persistent child.
        objective: Option<String>,
        /// Stores the task prompt value for this data structure.
        ///
        /// The field is part of structured state exchanged across this module
        /// boundary and should remain aligned with the owning type invariant.
        task_prompt: String,
    },
    /// Closes one persistent child owned by the calling parent conversation.
    CloseAgent {
        /// Runtime agent id of the persistent child to close.
        agent_id: String,
    },
    /// Represents the Config Change case for this enumeration.
    ///
    /// Callers use this variant to describe one explicit state or command path
    /// without relying on stringly typed status values.
    ConfigChange {
        /// Stores the setting path value for this data structure.
        ///
        /// The field is part of structured state exchanged across this module
        /// boundary and should remain aligned with the owning type invariant.
        setting_path: String,
        /// Stores the operation value for this data structure.
        ///
        /// The field is part of structured state exchanged across this module
        /// boundary and should remain aligned with the owning type invariant.
        operation: String,
        /// Stores the value value for this data structure.
        ///
        /// The field is part of structured state exchanged across this module
        /// boundary and should remain aligned with the owning type invariant.
        value: Option<String>,
    },
    /// Represents a read-only MCP server directory search.
    McpServerSearch {
        /// Query matched against safe configured server metadata.
        query: String,
        /// Optional maximum number of deterministic search results.
        limit: Option<u64>,
    },
    /// Represents a read-only MCP server metadata lookup.
    McpServerGet {
        /// Configured MCP server identifier to retrieve.
        server: String,
    },
    /// Represents the Mcp Call case for this enumeration.
    ///
    /// Callers use this variant to describe one explicit state or command path
    /// without relying on stringly typed status values.
    McpCall {
        /// Stores the server value for this data structure.
        ///
        /// The field is part of structured state exchanged across this module
        /// boundary and should remain aligned with the owning type invariant.
        server: String,
        /// Stores the tool value for this data structure.
        ///
        /// The field is part of structured state exchanged across this module
        /// boundary and should remain aligned with the owning type invariant.
        tool: String,
        /// Stores the arguments json value for this data structure.
        ///
        /// The field is part of structured state exchanged across this module
        /// boundary and should remain aligned with the owning type invariant.
        arguments_json: String,
    },
    /// Represents the Complete case for this enumeration.
    ///
    /// Callers use this variant to describe one explicit state or command path
    /// without relying on stringly typed status values.
    Complete,
    /// Represents the Abort case for this enumeration.
    ///
    /// Callers use this variant to describe one explicit state or command path
    /// without relying on stringly typed status values.
    Abort {
        /// Stores the reason value for this data structure.
        ///
        /// The field is part of structured state exchanged across this module
        /// boundary and should remain aligned with the owning type invariant.
        reason: String,
    },
}

/// Carries Agent Action state for this subsystem.
///
/// The type keeps related data explicit so callers can inspect and move
/// structured runtime state without parsing display text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentAction {
    /// Stores the id value for this data structure.
    ///
    /// The field is part of the structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub id: String,
    /// Stores the payload value for this data structure.
    ///
    /// The field is part of the structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub payload: AgentActionPayload,
}

impl AgentActionResultIdentity for AgentAction {
    fn action_id(&self) -> &str {
        &self.id
    }

    fn action_type(&self) -> &'static str {
        self.action_type()
    }
}

/// Carries Maap Batch state for this subsystem.
///
/// The type keeps related data explicit so callers can inspect and move
/// structured runtime state without parsing display text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MaapBatch {
    /// Model-authored rationale for the action batch.
    ///
    /// The field summarizes why the listed actions are being pursued and is
    /// rendered once as user-visible thinking text before action execution.
    pub rationale: String,
    /// Stores the actions value for this data structure.
    ///
    /// The field is part of structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub actions: Vec<AgentAction>,
}

/// Borrowed product context required to validate one MAAP action batch.
///
/// The lower crate owns contract validation while the product supplies the
/// active identity, currently exposed MCP manifest, and its shell-input policy.
pub struct MaapValidationContext<'a> {
    /// MCP servers currently available to the turn.
    pub available_mcp_servers: &'a [String],
    /// MCP tools currently exposed to the turn.
    pub available_mcp_tools: &'a [McpPromptTool],
    /// Product policy for model-authored shell command text.
    pub validate_shell_command: &'a dyn Fn(&str) -> MaapContractResult<()>,
}

impl MaapBatch {
    /// Validates this batch with the canonical harness shell-source policy.
    ///
    /// Callers supply the MCP manifest visible to the request. Shell-command
    /// validation remains intrinsic to `mez-agent`.
    pub fn validate_harness_contract(
        &self,
        available_mcp_servers: &[String],
        available_mcp_tools: &[McpPromptTool],
    ) -> MaapContractResult<()> {
        let validate_shell_command = |command: &str| {
            crate::validate_agent_authored_shell_command(command)
                .map_err(|error| MaapContractError::invalid_args(error.message()))
        };
        self.validate_contract(&MaapValidationContext {
            available_mcp_servers,
            available_mcp_tools,
            validate_shell_command: &validate_shell_command,
        })
    }

    /// Validates this batch against the active provider-independent context.
    ///
    /// Contract failures are deterministic and contain a model-facing repair
    /// diagnostic. The callback is invoked only for `shell_command` actions.
    pub fn validate_contract(&self, context: &MaapValidationContext<'_>) -> MaapContractResult<()> {
        if self.rationale.trim().is_empty() {
            return Err(MaapContractError::invalid_args(
                "agent action batch rationale must not be empty",
            ));
        }
        if self.actions.is_empty() {
            return Err(MaapContractError::invalid_args(
                "agent action batch must include actions",
            ));
        }
        let non_say_count = self
            .actions
            .iter()
            .filter(|a| !matches!(a.payload, AgentActionPayload::Say { .. }))
            .count();
        let say_count = self
            .actions
            .iter()
            .filter(|a| matches!(&a.payload, AgentActionPayload::Say { text, .. } if !text.trim().is_empty()))
            .count();
        if non_say_count == 0 && say_count == 0 {
            return Err(MaapContractError::invalid_args(
                "agent action batch must include at least one non-empty action",
            ));
        }

        let mut ids = BTreeSet::new();
        for action in &self.actions {
            validate_non_empty("action id", &action.id)?;
            if !ids.insert(action.id.as_str()) {
                return Err(MaapContractError::invalid_args(
                    "agent action batch contains duplicate action ids",
                ));
            }
        }
        for (index, action) in self.actions.iter().enumerate() {
            action.validate(context).map_err(|error| {
                if matches!(action.payload, AgentActionPayload::ApplyPatch { .. }) {
                    MaapContractError::invalid_args(format!(
                        "actions[{index}].patch: {}",
                        error.message()
                    ))
                } else {
                    error
                }
            })?;
        }
        let wait_count = self
            .actions
            .iter()
            .filter(|action| matches!(action.payload, AgentActionPayload::Wait { .. }))
            .count();
        if wait_count > 0 {
            if wait_count != 1 {
                return Err(MaapContractError::invalid_args(
                    "agent action batch must contain exactly one wait action",
                ));
            }
            let progress_say_count = self
                .actions
                .iter()
                .filter(|action| {
                    matches!(
                        action.payload,
                        AgentActionPayload::Say {
                            status: SayStatus::Progress,
                            ..
                        }
                    )
                })
                .count();
            if progress_say_count > 1 {
                return Err(MaapContractError::invalid_args(
                    "wait may be paired with at most one progress say action",
                ));
            }
            for action in &self.actions {
                match action.payload {
                    AgentActionPayload::Wait { .. }
                    | AgentActionPayload::Say {
                        status: SayStatus::Progress,
                        ..
                    } => {}
                    AgentActionPayload::Say { .. } => {
                        return Err(MaapContractError::invalid_args(
                            "wait may be paired only with a progress say action",
                        ));
                    }
                    _ => {
                        return Err(MaapContractError::invalid_args(
                            "wait must be the only executable action in its batch",
                        ));
                    }
                }
            }
        }
        Ok(())
    }
}

impl AgentAction {
    /// Runs the action type operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    pub fn action_type(&self) -> &'static str {
        match self.payload {
            AgentActionPayload::Say { .. } => "say",
            AgentActionPayload::RequestCapability { .. } => "request_capability",
            AgentActionPayload::RequestSkills => "request_skills",
            AgentActionPayload::CallSkill { .. } => "call_skill",
            AgentActionPayload::ShellCommand { .. } => "shell_command",
            AgentActionPayload::ApplyPatch { .. } => "apply_patch",
            AgentActionPayload::WebSearch { .. } => "web_search",
            AgentActionPayload::FetchUrl { .. } => "fetch_url",
            AgentActionPayload::MemorySearch { .. } => "memory_search",
            AgentActionPayload::MemoryStore { .. } => "memory_store",
            AgentActionPayload::ListAgents { .. } => "list_agents",
            AgentActionPayload::IssueAdd { .. } => "issue_add",
            AgentActionPayload::IssueUpdate { .. } => "issue_update",
            AgentActionPayload::IssueQuery { .. } => "issue_query",
            AgentActionPayload::IssueDelete { .. } => "issue_delete",
            AgentActionPayload::SendMessage { .. } => "send_message",
            AgentActionPayload::Wait { .. } => "wait",
            AgentActionPayload::SpawnAgent { .. } => "spawn_agent",
            AgentActionPayload::CloseAgent { .. } => "close_agent",
            AgentActionPayload::ConfigChange { .. } => "config_change",
            AgentActionPayload::McpServerSearch { .. } => "mcp_server_search",
            AgentActionPayload::McpServerGet { .. } => "mcp_server_get",
            AgentActionPayload::McpCall { .. } => "mcp_call",
            AgentActionPayload::Complete => "complete",
            AgentActionPayload::Abort { .. } => "abort",
        }
    }

    /// Runs the validate operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    fn validate(&self, context: &MaapValidationContext<'_>) -> MaapContractResult<()> {
        match &self.payload {
            AgentActionPayload::Say {
                text, content_type, ..
            } => {
                validate_non_empty("say text", text)?;
                validate_non_empty("say content type", content_type)
            }
            AgentActionPayload::RequestCapability { reason, .. } => {
                validate_non_empty("capability request reason", reason)
            }
            AgentActionPayload::RequestSkills => Ok(()),
            AgentActionPayload::CallSkill { name, .. } => {
                validate_non_empty("skill name", name)?;
                if !is_valid_skill_name(name) {
                    return Err(MaapContractError::invalid_args(
                        "call_skill name must contain only lowercase letters, digits, and hyphens",
                    ));
                }
                Ok(())
            }
            AgentActionPayload::ShellCommand {
                summary,
                command,
                timeout_ms,
                ..
            } => {
                validate_non_empty("shell command summary", summary)?;
                validate_non_empty("shell command", command)?;
                if matches!(timeout_ms, Some(0)) {
                    return Err(MaapContractError::invalid_args(
                        "shell command timeout_ms must be greater than zero",
                    ));
                }
                (context.validate_shell_command)(command)
            }
            AgentActionPayload::ApplyPatch { patch, .. } => {
                validate_agent_apply_patch_payload(patch)
                    .map_err(|error| MaapContractError::invalid_args(error.message()))
            }
            AgentActionPayload::WebSearch { query, .. } => {
                validate_non_empty("web search query", query)
            }
            AgentActionPayload::FetchUrl { url, .. } => {
                validate_non_empty("fetch url", url)?;
                validate_runtime_http_url("fetch url", url)
            }
            AgentActionPayload::MemorySearch { query, limit } => {
                validate_non_empty("memory search query", query)?;
                if matches!(limit, Some(0)) {
                    return Err(MaapContractError::invalid_args(
                        "memory search limit must be greater than zero",
                    ));
                }
                Ok(())
            }
            AgentActionPayload::MemoryStore {
                kind,
                priority,
                scope,
                content,
                expires_in_days,
                ..
            } => {
                validate_non_empty("memory kind", kind)?;
                validate_non_empty("memory content", content)?;
                if let Some(priority) = priority
                    && *priority > 100
                {
                    return Err(MaapContractError::invalid_args(
                        "memory priority must be between 0 and 100",
                    ));
                }
                if let Some(scope) = scope
                    && !matches!(scope.as_str(), "global" | "project")
                {
                    return Err(MaapContractError::invalid_args(
                        "memory scope must be global or project",
                    ));
                }
                if matches!(expires_in_days, Some(0)) {
                    return Err(MaapContractError::invalid_args(
                        "memory expires_in_days must be greater than zero",
                    ));
                }
                Ok(())
            }
            AgentActionPayload::ListAgents { agent_type, scope } => {
                if let Some(agent_type) = agent_type.as_deref()
                    && !matches!(agent_type, "primary" | "subagent" | "internal" | "all")
                {
                    return Err(MaapContractError::invalid_args(
                        "list_agents agent_type must be primary, subagent, internal, or all",
                    ));
                }
                if let Some(scope) = scope
                    && !matches!(scope.as_str(), "project" | "session")
                {
                    return Err(MaapContractError::invalid_args(
                        "list_agents scope must be project or session",
                    ));
                }
                Ok(())
            }
            AgentActionPayload::CloseAgent { agent_id } => {
                validate_non_empty("close agent id", agent_id)?;
                let runtime_pane_id = agent_id.strip_prefix("agent-");
                if runtime_pane_id
                    .and_then(|pane_id| mez_core::ids::StableId::parse('%', pane_id.to_string()))
                    .is_none()
                {
                    return Err(MaapContractError::invalid_args(
                        "close agent id must be a valid runtime agent identifier",
                    ));
                }
                Ok(())
            }
            AgentActionPayload::IssueAdd {
                kind,
                state,
                priority,
                title,
                body,
                notes,
                depends_on,
            } => {
                validate_non_empty("issue kind", kind)?;
                validate_agent_contract(validate_issue_kind(kind))?;
                if let Some(state) = state.as_deref() {
                    validate_agent_contract(crate::issues::validate_issue_state(state))?;
                }
                if let Some(priority) = priority {
                    validate_agent_contract(crate::issues::validate_issue_priority(*priority))?;
                }
                validate_agent_contract(validate_issue_title(title))?;
                validate_agent_contract(validate_issue_body(body.as_deref()))?;
                validate_agent_contract(validate_issue_notes(notes.as_deref()))?;
                validate_agent_contract(validate_issue_dependency_ids(None, depends_on))
            }
            AgentActionPayload::IssueUpdate {
                id,
                kind,
                state,
                priority,
                title,
                body,
                clear_body,
                notes,
                clear_notes,
                depends_on,
                clear_depends_on,
            } => {
                validate_non_empty("issue id", id)?;
                validate_agent_contract(validate_issue_update(IssueUpdateValidation {
                    kind: kind.as_deref(),
                    state: state.as_deref(),
                    priority: *priority,
                    title: title.as_deref(),
                    body: body.as_deref(),
                    clear_body: *clear_body,
                    notes: notes.as_deref(),
                    clear_notes: *clear_notes,
                    depends_on: depends_on.as_deref(),
                    clear_depends_on: *clear_depends_on,
                }))
            }
            AgentActionPayload::IssueQuery {
                kind,
                state,
                text,
                limit,
                ..
            } => validate_agent_contract(validate_issue_query(IssueQueryValidation {
                kind: kind.as_deref(),
                state: state.as_deref(),
                text: text.as_deref(),
                limit: *limit,
            })),
            AgentActionPayload::IssueDelete { id } => validate_non_empty("issue id", id),
            AgentActionPayload::SendMessage {
                recipient,
                scope,
                content_type,
                payload,
                correlation_id,
                ..
            } => {
                validate_non_empty("message recipient", recipient)?;
                if let Some(scope) = scope
                    && !matches!(scope.as_str(), "project" | "session")
                {
                    return Err(MaapContractError::invalid_args(
                        "message scope must be project or session",
                    ));
                }
                validate_non_empty("message content type", content_type)?;
                validate_non_empty("message payload", payload)?;
                if let Some(correlation_id) = correlation_id.as_deref() {
                    validate_non_empty("message correlation id", correlation_id)?;
                    if correlation_id.chars().count() > 256 {
                        return Err(MaapContractError::invalid_args(
                            "message correlation id must be at most 256 characters",
                        ));
                    }
                }
                Ok(())
            }
            AgentActionPayload::Wait {
                for_message,
                from_agent,
            } => {
                for value in [for_message, from_agent].into_iter().flatten() {
                    validate_non_empty("wait dependency selector", value)?;
                    if value.len() > 1024 {
                        return Err(MaapContractError::invalid_args(
                            "wait selector exceeds 1024 bytes",
                        ));
                    }
                }
                if from_agent.is_some() && for_message.is_none() {
                    return Err(MaapContractError::invalid_args(
                        "wait.from_agent requires for_message",
                    ));
                }
                Ok(())
            }
            AgentActionPayload::SpawnAgent {
                role,
                placement,
                cooperation_mode,
                size,
                reasoning_effort,
                lifetime,
                objective,
                task_prompt,
                ..
            } => {
                validate_non_empty("subagent role", role)?;
                validate_non_empty("subagent placement", placement)?;
                validate_non_empty("subagent cooperation mode", cooperation_mode)?;
                if *lifetime == crate::SubagentLifetime::Task {
                    validate_non_empty("subagent task prompt", task_prompt)?;
                    if objective.is_some() {
                        return Err(MaapContractError::invalid_args(
                            "task subagent spawn must not define a persistent objective",
                        ));
                    }
                } else {
                    let objective = objective.as_deref().ok_or_else(|| {
                        MaapContractError::invalid_args(
                            "persistent subagent spawn requires an objective",
                        )
                    })?;
                    crate::messaging::normalize_objective(objective)
                        .map_err(|error| MaapContractError::invalid_args(error.message()))?;
                }
                match (size.as_deref(), reasoning_effort.as_deref()) {
                    (None, None) => Ok(()),
                    (Some(size), Some(reasoning_effort)) => {
                        if !matches!(size, "small" | "medium" | "large") {
                            return Err(MaapContractError::invalid_args(
                                "subagent size must be small, medium, or large",
                            ));
                        }
                        if !matches!(reasoning_effort, "low" | "medium" | "high" | "xhigh") {
                            return Err(MaapContractError::invalid_args(
                                "subagent reasoning_effort must be low, medium, high, or xhigh",
                            ));
                        }
                        Ok(())
                    }
                    _ => Err(MaapContractError::invalid_args(
                        "subagent size and reasoning_effort must be provided together",
                    )),
                }
            }
            AgentActionPayload::ConfigChange {
                setting_path,
                operation,
                ..
            } => {
                validate_non_empty("config setting path", setting_path)?;
                validate_non_empty("config operation", operation)
            }
            AgentActionPayload::McpServerSearch { query, limit } => {
                validate_non_empty("mcp server search query", query)?;
                if query.chars().count() > 512 {
                    return Err(MaapContractError::invalid_args(
                        "mcp server search query must not exceed 512 characters",
                    ));
                }
                if let Some(limit) = limit
                    && !(1..=20).contains(limit)
                {
                    return Err(MaapContractError::invalid_args(
                        "mcp server search limit must be between 1 and 20",
                    ));
                }
                Ok(())
            }
            AgentActionPayload::McpServerGet { server } => validate_non_empty("mcp server", server),
            AgentActionPayload::McpCall {
                server,
                tool,
                arguments_json,
            } => {
                validate_non_empty("mcp server", server)?;
                validate_non_empty("mcp tool", tool)?;
                if !context
                    .available_mcp_servers
                    .iter()
                    .any(|available| available == server)
                {
                    return Err(MaapContractError::invalid_args(
                        "mcp action references an unavailable server",
                    ));
                }
                let Some(available_tool) = context.available_mcp_tools.iter().find(|available| {
                    available.server_id == *server && available.tool_name == *tool
                }) else {
                    return Err(MaapContractError::invalid_args(
                        "mcp action references an unavailable or disabled tool",
                    ));
                };
                validate_mcp_call_arguments(arguments_json, &available_tool.input_schema_json)?;
                Ok(())
            }
            AgentActionPayload::Complete => Ok(()),
            AgentActionPayload::Abort { reason } => validate_non_empty("abort reason", reason),
        }
    }
}

/// Validates that a runtime-network URL can be serviced by Mezzanine without
/// relying on pane shell or local filesystem context.
fn validate_runtime_http_url(field: &str, value: &str) -> MaapContractResult<()> {
    let trimmed = value.trim();
    let lowercase = trimmed.to_ascii_lowercase();
    if lowercase.starts_with("http://") || lowercase.starts_with("https://") {
        return Ok(());
    }
    Err(MaapContractError::invalid_args(format!(
        "{field} must be an http:// or https:// URL; use shell_command for local paths or file:// URLs"
    )))
}

/// Validates MCP tool arguments against the advertised object input schema.
///
/// MCP servers advertise JSON-schema-like input contracts. Runtime MAAP
/// validation rechecks the common object-shape contract before execution so a
/// provider response that bypasses native schema enforcement cannot reach the
/// external integration with missing or clearly mistyped required fields.
fn validate_mcp_call_arguments(
    arguments_json: &str,
    input_schema_json: &str,
) -> MaapContractResult<()> {
    let arguments: Value = serde_json::from_str(arguments_json).map_err(|error| {
        MaapContractError::invalid_args(format!("mcp action arguments must be valid JSON: {error}"))
    })?;
    let Value::Object(argument_object) = &arguments else {
        return Err(MaapContractError::invalid_args(
            "mcp action arguments must be a JSON object",
        ));
    };
    let schema: Value = serde_json::from_str(input_schema_json).map_err(|error| {
        MaapContractError::invalid_args(format!(
            "mcp tool input schema is not valid JSON for runtime validation: {error}"
        ))
    })?;
    let Value::Object(schema_object) = &schema else {
        return Err(MaapContractError::invalid_args(
            "mcp tool input schema must be a JSON object",
        ));
    };
    if let Some(schema_type) = schema_object.get("type") {
        validate_json_schema_type("mcp tool input schema", schema_type, &arguments)?;
    }
    if let Some(Value::Array(required)) = schema_object.get("required") {
        for required_field in required {
            let Some(field_name) = required_field.as_str() else {
                return Err(MaapContractError::invalid_args(
                    "mcp tool input schema required entries must be strings",
                ));
            };
            if !argument_object.contains_key(field_name) {
                return Err(MaapContractError::invalid_args(format!(
                    "mcp action arguments missing required field `{field_name}`"
                )));
            }
        }
    }
    if let Some(Value::Object(properties)) = schema_object.get("properties") {
        for (field_name, property_schema) in properties {
            if let Some(argument_value) = argument_object.get(field_name)
                && let Some(property_type) = property_schema.get("type")
            {
                validate_json_schema_type(
                    &format!("mcp action argument `{field_name}`"),
                    property_type,
                    argument_value,
                )?;
            }
        }
    }
    Ok(())
}

/// Validates one JSON value against a simple JSON Schema `type` clause.
fn validate_json_schema_type(
    field: &str,
    schema_type: &Value,
    value: &Value,
) -> MaapContractResult<()> {
    let expected_types = match schema_type {
        Value::String(expected) => vec![expected.as_str()],
        Value::Array(expected) => expected
            .iter()
            .map(|entry| {
                entry.as_str().ok_or_else(|| {
                    MaapContractError::invalid_args(
                        "mcp tool input schema type entries must be strings",
                    )
                })
            })
            .collect::<MaapContractResult<Vec<_>>>()?,
        _ => {
            return Err(MaapContractError::invalid_args(
                "mcp tool input schema type must be a string or string array",
            ));
        }
    };
    if expected_types
        .iter()
        .any(|expected| json_value_matches_schema_type(value, expected))
    {
        return Ok(());
    }
    Err(MaapContractError::invalid_args(format!(
        "{field} does not match MCP tool input schema type {}",
        expected_types.join("|")
    )))
}

/// Reports whether a JSON value matches one JSON Schema primitive type name.
fn json_value_matches_schema_type(value: &Value, expected: &str) -> bool {
    match expected {
        "array" => value.is_array(),
        "boolean" => value.is_boolean(),
        "integer" => value.as_i64().is_some() || value.as_u64().is_some(),
        "null" => value.is_null(),
        "number" => value.is_number(),
        "object" => value.is_object(),
        "string" => value.is_string(),
        _ => false,
    }
}

/// Parses the single fenced `mezzanine-action-json` action batch from model text.
pub fn parse_fenced_maap_action_batch(raw_text: &str) -> MaapContractResult<Option<MaapBatch>> {
    parse_fenced_maap_action_batch_inner(raw_text, None)
}

/// Parses the single fenced `mezzanine-action-json` action batch while filling
/// runtime-owned identity fields that compact provider output may omit.
pub fn parse_fenced_maap_action_batch_for_turn(
    raw_text: &str,
    turn_id: &str,
    agent_id: &str,
) -> MaapContractResult<Option<MaapBatch>> {
    parse_fenced_maap_action_batch_inner(raw_text, Some((turn_id, agent_id)))
}

/// Runs the parse fenced maap action batch inner operation for this subsystem.
///
/// The function keeps parsing, state changes, and error propagation in
/// the owning module so callers receive typed results instead of relying
/// on duplicated control-flow logic.
fn parse_fenced_maap_action_batch_inner(
    raw_text: &str,
    identity: Option<(&str, &str)>,
) -> MaapContractResult<Option<MaapBatch>> {
    single_fenced_maap_action_block(raw_text)?
        .map(|block| parse_maap_action_batch_json_inner(&block, identity))
        .transpose()
}

pub(crate) fn single_fenced_maap_action_block(
    raw_text: &str,
) -> MaapContractResult<Option<String>> {
    match fenced_maap_action_blocks(raw_text)?.as_slice() {
        [] => Ok(None),
        [block] => Ok(Some(block.clone())),
        _ => Err(MaapContractError::invalid_args(
            "model response must contain exactly one mezzanine-action-json block",
        )),
    }
}

/// Collects the exact fenced `mezzanine-action-json` blocks from model text.
fn fenced_maap_action_blocks(raw_text: &str) -> MaapContractResult<Vec<String>> {
    let mut blocks = Vec::new();
    let mut active_block: Option<Vec<String>> = None;
    for line in raw_text.lines() {
        if let Some(lines) = active_block.as_mut() {
            if line.trim() == "```" {
                blocks.push(lines.join("\n"));
                active_block = None;
            } else {
                lines.push(line.to_string());
            }
            continue;
        }

        let trimmed = line.trim_start();
        let Some(info) = trimmed.strip_prefix("```") else {
            continue;
        };
        if info.trim() == "mezzanine-action-json" {
            active_block = Some(Vec::new());
        }
    }

    if active_block.is_some() {
        return Err(MaapContractError::invalid_args(
            "mezzanine-action-json block is unterminated",
        ));
    }
    Ok(blocks)
}

/// Extracts the optional bounded objective carried by one MAAP response envelope.
///
/// The objective is the smallest additive extension of the turn response
/// envelope: the model may state its current factual objective during the turn
/// instead of a separate provider round trip. The value reuses the shared agent
/// objective bounds, so an absent, malformed, or out-of-bounds objective yields
/// `None`; a failed objective refresh therefore never fails a turn, never
/// publishes unbounded text, and keeps the previous published objective.
pub fn parse_maap_batch_objective(raw_text: &str) -> Option<String> {
    let value = serde_json::from_str::<serde_json::Value>(raw_text.trim())
        .ok()
        .or_else(|| {
            let blocks = fenced_maap_action_blocks(raw_text).ok()?;
            let [block] = blocks.as_slice() else {
                return None;
            };
            serde_json::from_str::<serde_json::Value>(block).ok()
        })?;
    let objective = value.as_object()?.get("objective")?.as_str()?;
    crate::messaging::normalize_objective(objective).ok()
}

/// Parses one `maap/1` action batch JSON object.
pub fn parse_maap_action_batch_json(batch_json: &str) -> MaapContractResult<MaapBatch> {
    parse_maap_action_batch_json_inner(batch_json, None)
}

/// Parses one complete MAAP action object without assigning a runtime action
/// identifier or authorizing execution.
///
/// This is used by presentation-only consumers that need the same field
/// defaults and canonical argument decoding as a settled MAAP action.
pub fn parse_maap_action_json(action_json: &str) -> MaapContractResult<AgentAction> {
    let value = serde_json::from_str::<serde_json::Value>(action_json).map_err(|error| {
        MaapContractError::invalid_args(format!("maap action is invalid JSON: {error}"))
    })?;
    parse_maap_action_value(0, &value)
}

/// Parses one compact provider-native MAAP batch JSON object and fills
/// runtime-owned identity fields from the active turn.
pub fn parse_maap_action_batch_json_for_turn(
    batch_json: &str,
    turn_id: &str,
    agent_id: &str,
) -> MaapContractResult<MaapBatch> {
    parse_maap_action_batch_json_inner(batch_json, Some((turn_id, agent_id)))
}

/// Runs the parse maap action batch json inner operation for this subsystem.
///
/// The function keeps parsing, state changes, and error propagation in
/// the owning module so callers receive typed results instead of relying
/// on duplicated control-flow logic.
fn parse_maap_action_batch_json_inner(
    batch_json: &str,
    identity: Option<(&str, &str)>,
) -> MaapContractResult<MaapBatch> {
    let value = decode_maap_batch_json(batch_json)?;
    parse_maap_action_batch_value(&value, identity)
}

pub(crate) fn decode_maap_batch_json(batch_json: &str) -> MaapContractResult<Value> {
    serde_json::from_str::<Value>(batch_json).map_err(|error| {
        MaapContractError::invalid_args(format!(
            "mezzanine-action-json block is invalid JSON: {error}"
        ))
    })
}

/// Runs the parse maap action batch value operation for this subsystem.
///
/// The function keeps parsing, state changes, and error propagation in
/// the owning module so callers receive typed results instead of relying
/// on duplicated control-flow logic.
pub(crate) fn parse_maap_action_batch_value(
    value: &serde_json::Value,
    _identity: Option<(&str, &str)>,
) -> MaapContractResult<MaapBatch> {
    let object = value.as_object().ok_or_else(|| {
        MaapContractError::invalid_args("maap action batch must be a JSON object")
    })?;
    for field in ["thought", "protocol", "turn_id", "agent_id", "final"] {
        if object.contains_key(field) {
            return Err(MaapContractError::invalid_args(format!(
                "maap action batch contains unsupported field {field}"
            )));
        }
    }
    let mut actions = required_array(object, "actions")?
        .iter()
        .enumerate()
        .map(|(index, value)| {
            parse_maap_action_value(index, value).map_err(|error| {
                let mut error = qualify_action_error(index, error);
                let shape = ActionTypeShape::observe(Some(value));
                if shape != ActionTypeShape::String {
                    error.action_type_failure = Some((index, shape));
                }
                error
            })
        })
        .collect::<MaapContractResult<Vec<_>>>()?;
    for (index, action) in actions.iter().enumerate() {
        if let AgentActionPayload::Say { text, .. } = &action.payload
            && text.trim().is_empty()
        {
            return Err(MaapContractError::invalid_args(format!(
                "maap action {} say text must not be empty",
                synthesized_action_id(index)
            )));
        }
    }
    for (index, action) in actions.iter_mut().enumerate() {
        action.id = synthesized_action_id(index);
    }
    if actions.is_empty() {
        return Err(MaapContractError::invalid_args(
            "maap action batch must include at least one action",
        ));
    }
    let rationale = required_string(object, "rationale")?.trim().to_string();
    if rationale.is_empty() {
        return Err(MaapContractError::invalid_args(
            "maap field rationale must not be empty",
        ));
    }
    Ok(MaapBatch { rationale, actions })
}

/// Rewrites one action parse diagnostic as a JSON path inside its batch.
///
/// Action parse errors name the offending field but never which action carried
/// it. Malformed provider output is repaired by asking the same model to
/// re-emit the batch, and the repair prompt replays this diagnostic, so the
/// batch position is prepended to keep the corrective text actionable: a
/// location-free `maap field type is required` cannot tell the model which
/// action to correct.
fn qualify_action_error(index: usize, error: MaapContractError) -> MaapContractError {
    let message = error.message();
    let qualified = match message.strip_prefix("maap field ") {
        Some(field_detail) => format!("actions[{index}].{field_detail}"),
        None => format!("actions[{index}]: {message}"),
    };
    MaapContractError::invalid_args(qualified)
}

/// Runs the parse maap action value operation for this subsystem.
///
/// The function keeps parsing, state changes, and error propagation in
/// the owning module so callers receive typed results instead of relying
/// on duplicated control-flow logic.
fn parse_maap_action_value(
    _index: usize,
    value: &serde_json::Value,
) -> MaapContractResult<AgentAction> {
    let object = value
        .as_object()
        .ok_or_else(|| MaapContractError::invalid_args("maap action must be a JSON object"))?;
    let action_type = required_string(object, "type")?;
    // A non-null filter is a second executable operation, not an ignorable
    // option. Until compound authorization and result custody are wired, do
    // not admit the original action on its own.
    if optional_string(object, "filter_shell_command")?.is_some() {
        return Err(MaapContractError::invalid_args(
            "maap field filter_shell_command is not supported",
        ));
    }
    if object.contains_key("rationale") {
        return Err(MaapContractError::invalid_args(
            "maap action contains unsupported field rationale",
        ));
    }
    if object.contains_key("id") && !matches!(action_type, "issue_update" | "issue_delete") {
        return Err(MaapContractError::invalid_args(
            "maap action contains unsupported field id",
        ));
    }
    let id = String::new();
    let payload = match action_type {
        "say" => AgentActionPayload::Say {
            status: parse_say_status(required_string(object, "status")?)?,
            text: required_string(object, "text")?.to_string(),
            content_type: normalize_agent_output_content_type(optional_string(
                object,
                "content_type",
            )?),
        },
        "request_capability" => {
            let capability_name = required_string(object, "capability")?;
            let capability = AgentCapability::parse(capability_name).ok_or_else(|| {
                MaapContractError::invalid_args(format!(
                    "unknown agent capability {capability_name}"
                ))
            })?;
            AgentActionPayload::RequestCapability {
                capability,
                reason: required_string(object, "reason")?.to_string(),
            }
        }
        "request_skills" => AgentActionPayload::RequestSkills,
        "call_skill" => AgentActionPayload::CallSkill {
            name: required_string(object, "name")?.to_string(),
            additional_context: optional_string(object, "additional_context")?.map(str::to_string),
        },
        "shell_command" => AgentActionPayload::ShellCommand {
            summary: required_string(object, "summary")?.to_string(),
            command: required_string(object, "command")?.to_string(),
            interactive: optional_bool(object, "interactive")?.unwrap_or(false),
            stateful: optional_bool(object, "stateful")?.unwrap_or(false),
            timeout_ms: optional_nullable_u64(object, "timeout_ms")?,
        },
        "apply_patch" => {
            let patch = required_string(object, "patch")?.to_string();
            AgentActionPayload::ApplyPatch {
                patch: try_convert_unified_diff_to_mez_patch(&patch).unwrap_or(patch),
                strip: optional_nullable_u64(object, "strip")?,
            }
        }
        "web_search" => AgentActionPayload::WebSearch {
            query: required_string(object, "query")?.to_string(),
            domains: optional_string_array(object, "domains")?,
            recency_days: optional_nullable_u64(object, "recency_days")?,
            max_results: optional_nullable_u64(object, "max_results")?,
        },
        "fetch_url" => {
            let url = required_string(object, "url")?;
            if fetch_url_file_path(url)?.is_some() {
                return Err(MaapContractError::invalid_args(
                    "fetch_url does not support local file URLs; use shell_command for local filesystem inspection",
                ));
            }
            AgentActionPayload::FetchUrl {
                url: url.to_string(),
                format: optional_string(object, "format")?.map(str::to_string),
                max_bytes: optional_nullable_u64(object, "max_bytes")?,
            }
        }
        "memory_search" => AgentActionPayload::MemorySearch {
            query: required_string(object, "query")?.to_string(),
            limit: optional_nullable_u64(object, "limit")?,
        },
        "memory_store" => AgentActionPayload::MemoryStore {
            kind: required_string(object, "kind")?.to_string(),
            priority: optional_nullable_u64(object, "priority")?,
            scope: optional_string(object, "scope")?.map(str::to_string),
            keywords: optional_string_array(object, "keywords")?,
            content: required_string(object, "content")?.to_string(),
            expires_in_days: optional_nullable_u64(object, "expires_in_days")?,
        },
        "list_agents" => AgentActionPayload::ListAgents {
            agent_type: optional_string(object, "agent_type")?.map(str::to_string),
            scope: optional_string(object, "scope")?.map(str::to_string),
        },
        "close_agent" => AgentActionPayload::CloseAgent {
            agent_id: required_string(object, "agent_id")?.to_string(),
        },
        "issue_add" => AgentActionPayload::IssueAdd {
            kind: required_string(object, "kind")?.to_string(),
            state: optional_string(object, "state")?.map(str::to_string),
            priority: optional_nullable_u64(object, "priority")?,
            title: required_string(object, "title")?.to_string(),
            body: optional_string(object, "body")?.map(str::to_string),
            notes: optional_string(object, "notes")?.map(str::to_string),
            depends_on: optional_string_array(object, "depends_on")?,
        },
        "issue_update" => AgentActionPayload::IssueUpdate {
            id: required_string(object, "id")?.to_string(),
            kind: optional_string(object, "kind")?.map(str::to_string),
            state: optional_string(object, "state")?.map(str::to_string),
            priority: optional_nullable_u64(object, "priority")?,
            title: optional_string(object, "title")?.map(str::to_string),
            body: optional_string(object, "body")?.map(str::to_string),
            clear_body: optional_bool(object, "clear_body")?.unwrap_or(false),
            notes: optional_string(object, "notes")?.map(str::to_string),
            clear_notes: optional_bool(object, "clear_notes")?.unwrap_or(false),
            depends_on: optional_nullable_string_array(object, "depends_on")?,
            clear_depends_on: optional_bool(object, "clear_depends_on")?.unwrap_or(false),
        },
        "issue_query" => AgentActionPayload::IssueQuery {
            kind: optional_string(object, "kind")?.map(str::to_string),
            state: optional_string(object, "state")?.map(str::to_string),
            text: optional_string(object, "text")?.map(str::to_string),
            limit: optional_nullable_u64(object, "limit")?,
            refresh: optional_bool(object, "refresh")?.unwrap_or(false),
        },
        "issue_delete" => AgentActionPayload::IssueDelete {
            id: required_string(object, "id")?.to_string(),
        },
        "send_message" => AgentActionPayload::SendMessage {
            expect_reply: optional_bool(object, "expect_reply")?.unwrap_or(false),
            recipient: required_string(object, "recipient")?.to_string(),
            scope: optional_string(object, "scope")?.map(str::to_string),
            content_type: required_string(object, "content_type")?.to_string(),
            payload: required_json_or_string(object, "payload")?,
            correlation_id: optional_string(object, "correlation_id")?.map(str::to_string),
        },
        "wait" => {
            if object
                .keys()
                .any(|key| !matches!(key.as_str(), "type" | "for_message" | "from_agent"))
            {
                return Err(MaapContractError::invalid_args(
                    "wait accepts only type, for_message and from_agent",
                ));
            }
            AgentActionPayload::Wait {
                for_message: optional_string(object, "for_message")?.map(str::to_owned),
                from_agent: optional_string(object, "from_agent")?.map(str::to_owned),
            }
        }
        "spawn_agent" => {
            for unsupported in [
                "explicit_user_approval",
                "approval_provenance",
                "approved_unrestricted",
            ] {
                if object.contains_key(unsupported) {
                    return Err(MaapContractError::invalid_args(format!(
                        "spawn_agent contains unsupported authority field {unsupported}"
                    )));
                }
            }
            let size = optional_string(object, "size")?.map(str::to_string);
            let reasoning_effort = optional_string(object, "reasoning_effort")?.map(str::to_string);
            let lifetime = optional_string(object, "lifetime")?
                .map(|value| {
                    crate::SubagentLifetime::parse(value).ok_or_else(|| {
                        MaapContractError::invalid_args(
                            "subagent lifetime must be task or persistent",
                        )
                    })
                })
                .transpose()?
                .unwrap_or_default();
            if size.is_some() != reasoning_effort.is_some() {
                return Err(MaapContractError::invalid_args(
                    "subagent size and reasoning_effort must be provided together",
                ));
            }
            if let Some(size) = size.as_deref()
                && !matches!(size, "small" | "medium" | "large")
            {
                return Err(MaapContractError::invalid_args(
                    "subagent size must be small, medium, or large",
                ));
            }
            if let Some(reasoning_effort) = reasoning_effort.as_deref()
                && !matches!(reasoning_effort, "low" | "medium" | "high" | "xhigh")
            {
                return Err(MaapContractError::invalid_args(
                    "subagent reasoning_effort must be low, medium, high, or xhigh",
                ));
            }
            AgentActionPayload::SpawnAgent {
                role: required_string(object, "role")?.to_string(),
                placement: optional_string(object, "placement")?
                    .unwrap_or("new-window")
                    .to_string(),
                cooperation_mode: optional_string(object, "cooperation_mode")?
                    .map(str::to_string)
                    .unwrap_or_else(|| maap_default_cooperation_mode(object)),
                read_scopes: optional_present_string_array(object, "read_scopes")?,
                write_scopes: optional_present_string_array(object, "write_scopes")?,
                session_mode: optional_string(object, "session")?
                    .map(|value| {
                        SubagentSessionMode::parse(value).ok_or_else(|| {
                            MaapContractError::invalid_args(
                                "subagent session must be either fork or new",
                            )
                        })
                    })
                    .transpose()?,
                size,
                reasoning_effort,
                lifetime,
                objective: optional_string(object, "objective")?.map(str::to_string),
                task_prompt: required_string(object, "task_prompt")?.to_string(),
            }
        }
        "config_change" => AgentActionPayload::ConfigChange {
            setting_path: required_string(object, "setting_path")?.to_string(),
            operation: required_string(object, "operation")?.to_string(),
            value: optional_json_or_string(object, "value")?,
        },
        "mcp_server_search" => AgentActionPayload::McpServerSearch {
            query: required_string(object, "query")?.to_string(),
            limit: optional_nullable_u64(object, "limit")?,
        },
        "mcp_server_get" => AgentActionPayload::McpServerGet {
            server: required_string(object, "server")?.to_string(),
        },
        "mcp_call" => AgentActionPayload::McpCall {
            server: required_string(object, "server")?.to_string(),
            tool: required_string(object, "tool")?.to_string(),
            arguments_json: required_json_object_or_string_compact(object, "arguments")?,
        },
        "complete" => AgentActionPayload::Complete,
        "abort" => AgentActionPayload::Abort {
            reason: required_string(object, "reason")?.to_string(),
        },
        _ => {
            return Err(MaapContractError::invalid_args(format!(
                "unknown maap action type {action_type}"
            )));
        }
    };
    Ok(AgentAction { id, payload })
}

/// Infers whether a compact action batch should complete after its visible
/// actions without requiring the model to emit a redundant final flag.
pub fn batch_requests_terminal_completion(actions: &[AgentAction]) -> bool {
    if actions
        .iter()
        .any(|action| matches!(action.payload, AgentActionPayload::Wait { .. }))
    {
        return true;
    }
    actions.iter().all(|action| {
        matches!(
            action.payload,
            AgentActionPayload::Say {
                status: SayStatus::Final | SayStatus::Blocked,
                ..
            } | AgentActionPayload::Complete
                | AgentActionPayload::Abort { .. }
        )
    })
}

/// Parses a required `say.status` value and returns a targeted diagnostic when
/// the model omits or misspells the terminal intent.
fn parse_say_status(value: &str) -> MaapContractResult<SayStatus> {
    SayStatus::parse(value).ok_or_else(|| {
        MaapContractError::invalid_args(
            "maap say.status must be one of progress, final, or blocked; use progress only for nonterminal updates, final for completed work, and blocked when user/external input is required",
        )
    })
}

/// Defaults compact MAAP spawn-agent cooperation mode from the fields that
/// remain model-authored.
fn maap_default_cooperation_mode(object: &serde_json::Map<String, serde_json::Value>) -> String {
    let role = object
        .get("role")
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default();
    let has_write_scopes = object
        .get("write_scopes")
        .and_then(serde_json::Value::as_array)
        .is_some_and(|scopes| !scopes.is_empty());
    if role == "worker" || has_write_scopes {
        "owned-write".to_string()
    } else {
        "explore-only".to_string()
    }
}

/// Runs the synthesized action id operation for this subsystem.
///
/// The function keeps parsing, state changes, and error propagation in
/// the owning module so callers receive typed results instead of relying
/// on duplicated control-flow logic.
fn synthesized_action_id(index: usize) -> String {
    format!("action-{}", index.saturating_add(1))
}

/// Runs the required value operation for this subsystem.
///
/// The function keeps parsing, state changes, and error propagation in
/// the owning module so callers receive typed results instead of relying
/// on duplicated control-flow logic.
fn required_value<'a>(
    object: &'a serde_json::Map<String, serde_json::Value>,
    field: &str,
) -> MaapContractResult<&'a serde_json::Value> {
    object
        .get(field)
        .ok_or_else(|| MaapContractError::invalid_args(format!("maap field {field} is required")))
}

/// Runs the required string operation for this subsystem.
///
/// The function keeps parsing, state changes, and error propagation in
/// the owning module so callers receive typed results instead of relying
/// on duplicated control-flow logic.
fn required_string<'a>(
    object: &'a serde_json::Map<String, serde_json::Value>,
    field: &str,
) -> MaapContractResult<&'a str> {
    match required_value(object, field)? {
        serde_json::Value::Null => Err(MaapContractError::invalid_args(format!(
            "maap field {field} must be a string, not null"
        ))),
        value => value.as_str().ok_or_else(|| {
            MaapContractError::invalid_args(format!("maap field {field} must be a string"))
        }),
    }
}

/// Runs the optional string operation for this subsystem.
///
/// The function keeps parsing, state changes, and error propagation in
/// the owning module so callers receive typed results instead of relying
/// on duplicated control-flow logic.
fn optional_string<'a>(
    object: &'a serde_json::Map<String, serde_json::Value>,
    field: &str,
) -> MaapContractResult<Option<&'a str>> {
    match object.get(field) {
        None => Ok(None),
        Some(serde_json::Value::Null) => Ok(None),
        Some(serde_json::Value::String(value)) => Ok(Some(value.as_str())),
        Some(_) => Err(MaapContractError::invalid_args(format!(
            "maap field {field} must be a string"
        ))),
    }
}

/// Runs the optional bool operation for this subsystem.
///
/// The function keeps parsing, state changes, and error propagation in
/// the owning module so callers receive typed results instead of relying
/// on duplicated control-flow logic.
fn optional_bool(
    object: &serde_json::Map<String, serde_json::Value>,
    field: &str,
) -> MaapContractResult<Option<bool>> {
    match object.get(field) {
        None => Ok(None),
        Some(serde_json::Value::Bool(value)) => Ok(Some(*value)),
        Some(_) => Err(MaapContractError::invalid_args(format!(
            "maap field {field} must be a boolean"
        ))),
    }
}

/// Requires the field to be present (absent → error) and returns `None`
/// when the value is JSON null, or `Some(u64)` for a valid u64 number.
///
/// For optional fields that may be absent altogether, use
/// [`optional_nullable_u64`] instead — it treats an absent key as `None`
/// without erroring.
fn nullable_u64(
    object: &serde_json::Map<String, serde_json::Value>,
    field: &str,
) -> MaapContractResult<Option<u64>> {
    match required_value(object, field)? {
        serde_json::Value::Null => Ok(None),
        serde_json::Value::Number(number) => number.as_u64().map(Some).ok_or_else(|| {
            MaapContractError::invalid_args(format!("maap field {field} must be a u64"))
        }),
        _ => Err(MaapContractError::invalid_args(format!(
            "maap field {field} must be a u64 or null"
        ))),
    }
}

/// Runs the optional nullable u64 operation for this subsystem.
///
/// The function keeps parsing, state changes, and error propagation in
/// the owning module so callers receive typed results instead of relying
/// on duplicated control-flow logic.
fn optional_nullable_u64(
    object: &serde_json::Map<String, serde_json::Value>,
    field: &str,
) -> MaapContractResult<Option<u64>> {
    if object.contains_key(field) {
        nullable_u64(object, field)
    } else {
        Ok(None)
    }
}

/// Runs the required array operation for this subsystem.
///
/// The function keeps parsing, state changes, and error propagation in
/// the owning module so callers receive typed results instead of relying
/// on duplicated control-flow logic.
fn required_array<'a>(
    object: &'a serde_json::Map<String, serde_json::Value>,
    field: &str,
) -> MaapContractResult<&'a Vec<serde_json::Value>> {
    match required_value(object, field)? {
        serde_json::Value::Null => Err(MaapContractError::invalid_args(format!(
            "maap field {field} must be an array, not null"
        ))),
        value => value.as_array().ok_or_else(|| {
            MaapContractError::invalid_args(format!("maap field {field} must be an array"))
        }),
    }
}

/// Runs the required string array operation for this subsystem.
///
/// The function keeps parsing, state changes, and error propagation in
/// the owning module so callers receive typed results instead of relying
/// on duplicated control-flow logic.
fn required_string_array(
    object: &serde_json::Map<String, serde_json::Value>,
    field: &str,
) -> MaapContractResult<Vec<String>> {
    required_array(object, field)?
        .iter()
        .map(|value| {
            value.as_str().map(ToOwned::to_owned).ok_or_else(|| {
                MaapContractError::invalid_args(format!("maap field {field} must contain strings"))
            })
        })
        .collect()
}

/// Runs the optional string array operation for this subsystem.
///
/// The function keeps parsing, state changes, and error propagation in
/// the owning module so callers receive typed results instead of relying
/// on duplicated control-flow logic.
fn optional_string_array(
    object: &serde_json::Map<String, serde_json::Value>,
    field: &str,
) -> MaapContractResult<Vec<String>> {
    if object.contains_key(field) {
        required_string_array(object, field)
    } else {
        Ok(Vec::new())
    }
}

/// Returns an optional string array while preserving whether its field was present.
fn optional_present_string_array(
    object: &serde_json::Map<String, serde_json::Value>,
    field: &str,
) -> MaapContractResult<Option<Vec<String>>> {
    if object.contains_key(field) {
        required_string_array(object, field).map(Some)
    } else {
        Ok(None)
    }
}

/// Returns an optional string array where missing or null means unchanged.
fn optional_nullable_string_array(
    object: &serde_json::Map<String, serde_json::Value>,
    field: &str,
) -> MaapContractResult<Option<Vec<String>>> {
    match object.get(field) {
        Some(serde_json::Value::Null) | None => Ok(None),
        Some(_) => required_string_array(object, field).map(Some),
    }
}

/// Runs the required json compact operation for this subsystem.
///
/// The function keeps parsing, state changes, and error propagation in
/// the owning module so callers receive typed results instead of relying
/// on duplicated control-flow logic.
fn required_json_compact(
    object: &serde_json::Map<String, serde_json::Value>,
    field: &str,
) -> MaapContractResult<String> {
    serde_json::to_string(required_value(object, field)?).map_err(|error| {
        MaapContractError::invalid_args(format!("maap field {field} is invalid: {error}"))
    })
}

/// Returns a required JSON object in compact canonical form.
///
/// OpenAI's cache-stable generic MCP schema carries arbitrary tool arguments
/// as JSON text, while provider-specific schemas may still return an object.
/// Both forms normalize to the same canonical action payload here.
fn required_json_object_or_string_compact(
    object: &serde_json::Map<String, serde_json::Value>,
    field: &str,
) -> MaapContractResult<String> {
    match required_value(object, field)? {
        serde_json::Value::Object(value) => serde_json::to_string(value).map_err(|error| {
            MaapContractError::invalid_args(format!("maap field {field} is invalid: {error}"))
        }),
        serde_json::Value::String(value) => {
            let decoded: serde_json::Value = serde_json::from_str(value).map_err(|error| {
                MaapContractError::invalid_args(format!(
                    "maap field {field} must contain valid JSON object text: {error}"
                ))
            })?;
            let serde_json::Value::Object(decoded) = decoded else {
                return Err(MaapContractError::invalid_args(format!(
                    "maap field {field} must contain JSON object text"
                )));
            };
            serde_json::to_string(&decoded).map_err(|error| {
                MaapContractError::invalid_args(format!("maap field {field} is invalid: {error}"))
            })
        }
        _ => Err(MaapContractError::invalid_args(format!(
            "maap field {field} must be a JSON object or JSON object text"
        ))),
    }
}

/// Detects model-authored `fetch_url` file URLs so local filesystem access
/// stays on the pane shell action surface instead of runtime HTTP fetching.
fn fetch_url_file_path(url: &str) -> MaapContractResult<Option<String>> {
    let trimmed = url.trim();
    if !trimmed.to_ascii_lowercase().starts_with("file://") {
        return Ok(None);
    }
    let mut path = &trimmed["file://".len()..];
    if path.to_ascii_lowercase().starts_with("localhost/") {
        path = &path["localhost".len()..];
    } else if path.eq_ignore_ascii_case("localhost") {
        return Err(MaapContractError::invalid_args(
            "file URL fetch must include a local path; use shell_command for local filesystem inspection",
        ));
    }
    if path.is_empty() {
        return Err(MaapContractError::invalid_args(
            "file URL fetch must include a local path; use shell_command for local filesystem inspection",
        ));
    }
    Ok(Some(percent_decode_file_url_path(path)?))
}

/// Decodes percent escapes in a local file URL path without accepting malformed
/// escape sequences. The decoded bytes are converted lossily so a malformed
/// UTF-8 filename still reaches the shell-backed local action as visible text.
fn percent_decode_file_url_path(path: &str) -> MaapContractResult<String> {
    let bytes = path.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0usize;
    while index < bytes.len() {
        if bytes[index] == b'%' {
            let Some(high) = bytes.get(index + 1).and_then(|byte| hex_value(*byte)) else {
                return Err(MaapContractError::invalid_args(
                    "file URL path contains invalid percent encoding",
                ));
            };
            let Some(low) = bytes.get(index + 2).and_then(|byte| hex_value(*byte)) else {
                return Err(MaapContractError::invalid_args(
                    "file URL path contains invalid percent encoding",
                ));
            };
            decoded.push((high << 4) | low);
            index += 3;
        } else {
            decoded.push(bytes[index]);
            index += 1;
        }
    }
    Ok(String::from_utf8_lossy(&decoded).into_owned())
}

/// Converts one ASCII hex digit to its numeric value for file URL decoding.
fn hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

/// Runs the required json or string operation for this subsystem.
///
/// The function keeps parsing, state changes, and error propagation in
/// the owning module so callers receive typed results instead of relying
/// on duplicated control-flow logic.
fn required_json_or_string(
    object: &serde_json::Map<String, serde_json::Value>,
    field: &str,
) -> MaapContractResult<String> {
    match required_value(object, field)? {
        serde_json::Value::String(value) => Ok(value.clone()),
        _ => required_json_compact(object, field),
    }
}

/// Runs the optional json or string operation for this subsystem.
///
/// The function keeps parsing, state changes, and error propagation in
/// the owning module so callers receive typed results instead of relying
/// on duplicated control-flow logic.
fn optional_json_or_string(
    object: &serde_json::Map<String, serde_json::Value>,
    field: &str,
) -> MaapContractResult<Option<String>> {
    match object.get(field) {
        None | Some(serde_json::Value::Null) => Ok(None),
        Some(serde_json::Value::String(value)) => Ok(Some(value.clone())),
        Some(_) => required_json_compact(object, field).map(Some),
    }
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;

    use super::*;

    fn accepting_shell_policy(_command: &str) -> MaapContractResult<()> {
        Ok(())
    }

    #[test]
    /// Verifies action-level parse diagnostics name the offending batch position
    /// and field.
    ///
    /// Malformed provider output is repaired by re-emitting the batch, and the
    /// repair prompt replays this diagnostic. A location-free
    /// `maap field type is required` cannot tell the model which action to
    /// correct, so an otherwise recoverable turn fails out of its repair budget.
    fn action_parse_diagnostics_name_batch_position_and_field() {
        let error = parse_maap_action_batch_json_for_turn(
            r#"{"rationale":"Report the directory","actions":[{"content_type":"text/plain; charset=utf-8","status":"final","text":"done"}]}"#,
            "turn-1",
            "agent-1",
        )
        .unwrap_err();

        assert_eq!(error.message(), "actions[0].type is required");
    }

    #[test]
    /// Verifies non-field action diagnostics also keep the offending batch
    /// position so a malformed batch can be corrected in one repair attempt.
    fn action_parse_diagnostics_name_batch_position_for_invalid_type() {
        let error = parse_maap_action_batch_json_for_turn(
            r#"{"rationale":"Report","actions":[{"type":"say","status":"final","text":"ok"},{"type":"bogus_action"}]}"#,
            "turn-1",
            "agent-1",
        )
        .unwrap_err();

        assert_eq!(
            error.message(),
            "actions[1]: unknown maap action type bogus_action"
        );
    }

    #[test]
    /// Verifies compact provider-native batches synthesize runtime-owned
    /// identity and action identifiers while preserving typed action payloads.
    fn compact_batch_parser_synthesizes_runtime_identity() {
        let batch = parse_maap_action_batch_json_for_turn(
            r#"{
                "rationale":"Inspect the pane",
                "actions":[{
                    "type":"shell_command",
                    "summary":"Print the directory",
                    "command":"pwd",
                    "timeout_ms":null
                }]
            }"#,
            "turn-1",
            "agent-1",
        )
        .unwrap();

        assert_eq!(batch.actions[0].id, "action-1");
        assert!(matches!(
            &batch.actions[0].payload,
            AgentActionPayload::ShellCommand { command, .. } if command == "pwd"
        ));
    }

    #[test]
    /// Verifies subagent scope omission remains distinct from an explicit empty
    /// declaration so the runtime can inherit only omitted parent authority.
    fn spawn_agent_parser_preserves_scope_field_presence() {
        let omitted = parse_maap_action_batch_json_for_turn(
            r#"{"rationale":"delegate inspection","actions":[{"type":"spawn_agent","role":"explorer","task_prompt":"inspect the repository"}]}"#,
            "turn-1",
            "agent-1",
        )
        .unwrap();
        let explicit_empty = parse_maap_action_batch_json_for_turn(
            r#"{"rationale":"delegate inspection","actions":[{"type":"spawn_agent","role":"explorer","read_scopes":[],"write_scopes":[],"task_prompt":"inspect the repository"}]}"#,
            "turn-1",
            "agent-1",
        )
        .unwrap();

        assert!(matches!(
            &omitted.actions[0].payload,
            AgentActionPayload::SpawnAgent {
                read_scopes: None,
                write_scopes: None,
                ..
            }
        ));
        assert!(matches!(
            &explicit_empty.actions[0].payload,
            AgentActionPayload::SpawnAgent {
                read_scopes: Some(read_scopes),
                write_scopes: Some(write_scopes),
                ..
            } if read_scopes.is_empty() && write_scopes.is_empty()
        ));
    }

    /// Verifies model-facing spawn actions cannot supply approval provenance.
    ///
    /// Authorization provenance is an authenticated-control fact. Naming an
    /// unsupported authority field is therefore a repairable contract error
    /// before dispatch, never a hidden grant of unrestricted authority.
    #[test]
    fn spawn_agent_parser_rejects_unsupported_authority_fields() {
        let rejected = parse_maap_action_batch_json_for_turn(
            r#"{"rationale":"delegate","actions":[{"type":"spawn_agent","role":"worker","cooperation_mode":"unrestricted","explicit_user_approval":true,"task_prompt":"implement the change"}]}"#,
            "turn-1",
            "agent-1",
        )
        .unwrap_err();

        assert_eq!(
            rejected.message(),
            "actions[0]: spawn_agent contains unsupported authority field explicit_user_approval"
        );
    }

    /// Verifies subagent session selection accepts the two bounded modes while
    /// rejecting arbitrary strings before runtime child creation begins.
    #[test]
    fn spawn_agent_parser_validates_explicit_session_modes() {
        let forked = parse_maap_action_batch_json_for_turn(
            r#"{"rationale":"delegate with context","actions":[{"type":"spawn_agent","role":"worker","session":"fork","task_prompt":"continue the inspected task"}]}"#,
            "turn-1",
            "agent-1",
        )
        .unwrap();
        let fresh = parse_maap_action_batch_json_for_turn(
            r#"{"rationale":"delegate independently","actions":[{"type":"spawn_agent","role":"explorer","session":"new","task_prompt":"inspect a self-contained task"}]}"#,
            "turn-1",
            "agent-1",
        )
        .unwrap();
        let invalid = parse_maap_action_batch_json_for_turn(
            r#"{"rationale":"delegate","actions":[{"type":"spawn_agent","role":"worker","session":"shared","task_prompt":"inspect"}]}"#,
            "turn-1",
            "agent-1",
        )
        .unwrap_err();

        assert!(matches!(
            forked.actions[0].payload,
            AgentActionPayload::SpawnAgent {
                session_mode: Some(SubagentSessionMode::Fork),
                ..
            }
        ));
        assert!(matches!(
            fresh.actions[0].payload,
            AgentActionPayload::SpawnAgent {
                session_mode: Some(SubagentSessionMode::New),
                ..
            }
        ));
        assert_eq!(
            invalid.message(),
            "actions[0]: subagent session must be either fork or new"
        );
    }

    /// Verifies an explicit child model selection is atomic and remains within
    /// the canonical size and reasoning vocabulary before runtime dispatch.
    #[test]
    fn spawn_agent_parser_requires_a_valid_complete_model_selection() {
        let selected = parse_maap_action_batch_json_for_turn(
            r#"{"rationale":"delegate complex work","actions":[{"type":"spawn_agent","role":"worker","size":"large","reasoning_effort":"high","task_prompt":"implement and validate the change"}]}"#,
            "turn-1",
            "agent-1",
        )
        .unwrap();
        let partial = parse_maap_action_batch_json_for_turn(
            r#"{"rationale":"delegate","actions":[{"type":"spawn_agent","role":"worker","size":"medium","task_prompt":"inspect"}]}"#,
            "turn-1",
            "agent-1",
        )
        .unwrap_err();
        let unknown = parse_maap_action_batch_json_for_turn(
            r#"{"rationale":"delegate","actions":[{"type":"spawn_agent","role":"worker","size":"huge","reasoning_effort":"high","task_prompt":"inspect"}]}"#,
            "turn-1",
            "agent-1",
        )
        .unwrap_err();

        assert!(matches!(
            selected.actions[0].payload,
            AgentActionPayload::SpawnAgent {
                size: Some(ref size),
                reasoning_effort: Some(ref reasoning_effort),
                ..
            } if size == "large" && reasoning_effort == "high"
        ));
        assert_eq!(
            partial.message(),
            "actions[0]: subagent size and reasoning_effort must be provided together"
        );
        assert_eq!(
            unknown.message(),
            "actions[0]: subagent size must be small, medium, or large"
        );
    }

    /// Verifies persistent spawning is an explicit MMP lifecycle contract while
    /// omitted lifetime preserves ordinary one-task delegation.
    #[test]
    fn spawn_agent_parser_validates_persistent_lifecycle_contract() {
        let task = parse_maap_action_batch_json_for_turn(
            r#"{"rationale":"delegate once","actions":[{"type":"spawn_agent","role":"worker","task_prompt":"implement one change"}]}"#,
            "turn-1",
            "agent-1",
        )
        .unwrap();
        assert!(matches!(
            task.actions[0].payload,
            AgentActionPayload::SpawnAgent {
                lifetime: crate::SubagentLifetime::Task,
                objective: None,
                ..
            }
        ));

        let persistent = parse_maap_action_batch_json_for_turn(
            r#"{"rationale":"provision an MMP actor","actions":[{"type":"spawn_agent","role":"worker","lifetime":"persistent","objective":"  Triage\tpeer requests  ","task_prompt":""}]}"#,
            "turn-1",
            "agent-1",
        )
        .unwrap();
        assert!(matches!(
            &persistent.actions[0].payload,
            AgentActionPayload::SpawnAgent {
                lifetime: crate::SubagentLifetime::Persistent,
                objective: Some(objective),
                task_prompt,
                ..
            } if objective == "  Triage\tpeer requests  " && task_prompt.is_empty()
        ));

        let missing_objective = parse_maap_action_batch_json_for_turn(
            r#"{"rationale":"provision","actions":[{"type":"spawn_agent","role":"worker","lifetime":"persistent","task_prompt":""}]}"#,
            "turn-1",
            "agent-1",
        )
        .unwrap()
        .validate_harness_contract(&[], &[])
        .unwrap_err();
        assert_eq!(
            missing_objective.message(),
            "persistent subagent spawn requires an objective"
        );

        let task_objective = parse_maap_action_batch_json_for_turn(
            r#"{"rationale":"delegate once","actions":[{"type":"spawn_agent","role":"worker","objective":"conflicting durable responsibility","task_prompt":"implement one change"}]}"#,
            "turn-1",
            "agent-1",
        )
        .unwrap()
        .validate_harness_contract(&[], &[])
        .unwrap_err();
        assert_eq!(
            task_objective.message(),
            "task subagent spawn must not define a persistent objective"
        );

        // A promptless persistent spawn provisions an idle actor that starts
        // with its first peer-message turn, so an atomic size/reasoning pair
        // must validate here and become that child's durable model identity.
        parse_maap_action_batch_json_for_turn(
            r#"{"rationale":"provision","actions":[{"type":"spawn_agent","role":"worker","lifetime":"persistent","objective":"Handle peer requests","size":"small","reasoning_effort":"low","task_prompt":""}]}"#,
            "turn-1",
            "agent-1",
        )
        .unwrap()
        .validate_harness_contract(&[], &[])
        .expect("a promptless persistent spawn may select an explicit model size");
    }

    #[test]
    /// Verifies lower-crate batch validation delegates shell policy through the
    /// supplied product callback after checking provider-neutral invariants.
    fn batch_validation_delegates_product_shell_policy() {
        let callback_invoked = Cell::new(false);
        let validate_shell_command = |command: &str| {
            callback_invoked.set(true);
            if command == "pwd" {
                Ok(())
            } else {
                Err(MaapContractError::invalid_args("unexpected command"))
            }
        };
        let batch = parse_maap_action_batch_json_for_turn(
            r#"{
                "rationale":"Inspect the pane",
                "actions":[{
                    "type":"shell_command",
                    "summary":"Print the directory",
                    "command":"pwd",
                    "timeout_ms":null
                }]
            }"#,
            "turn-1",
            "agent-1",
        )
        .unwrap();

        batch
            .validate_contract(&MaapValidationContext {
                available_mcp_servers: &[],
                available_mcp_tools: &[],
                validate_shell_command: &validate_shell_command,
            })
            .unwrap();

        assert!(callback_invoked.get());
    }

    #[test]
    /// Verifies the canonical harness validation path rejects model-authored
    /// heredocs before any product shell adapter can dispatch them.
    fn harness_batch_validation_rejects_shell_heredocs() {
        let batch = parse_maap_action_batch_json_for_turn(
            r#"{
                "rationale":"Write a file",
                "actions":[{
                    "type":"shell_command",
                    "summary":"Write a file",
                    "command":"cat > src/main.rs <<'EOF'\nfn main() {}\nEOF",
                    "timeout_ms":null
                }]
            }"#,
            "turn-1",
            "agent-1",
        )
        .unwrap();

        let error = batch.validate_harness_contract(&[], &[]).unwrap_err();

        assert!(error.message().contains("heredoc"));
        assert!(!error.message().contains("apply_patch"));
    }

    #[test]
    /// Verifies validation rejects an MCP call whose model-authored arguments
    /// omit a field required by the tool manifest exposed for the active turn.
    fn batch_validation_enforces_mcp_tool_schema() {
        let batch = parse_maap_action_batch_json_for_turn(
            r#"{
                "rationale":"Inspect repository state",
                "actions":[{
                    "type":"mcp_call",
                    "server":"git",
                    "tool":"status",
                    "arguments":{}
                }]
            }"#,
            "turn-1",
            "agent-1",
        )
        .unwrap();
        let servers = vec!["git".to_string()];
        let tools = vec![McpPromptTool {
            server_id: "git".to_string(),
            tool_name: "status".to_string(),
            description: "Read repository state".to_string(),
            approval_required: false,
            input_schema_json:
                r#"{"type":"object","required":["path"],"properties":{"path":{"type":"string"}}}"#
                    .to_string(),
        }];

        let error = batch
            .validate_contract(&MaapValidationContext {
                available_mcp_servers: &servers,
                available_mcp_tools: &tools,
                validate_shell_command: &accepting_shell_policy,
            })
            .unwrap_err();

        assert_eq!(
            error.message(),
            "mcp action arguments missing required field `path`"
        );
    }
}
