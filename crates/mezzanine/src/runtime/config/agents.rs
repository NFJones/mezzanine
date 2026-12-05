//! Runtime agent and subagent option readers.
//!
//! This module owns `[agents]`, `[agents.auto_sizing]`, `[subagents]`, and
//! `[personalities]` materialization from effective runtime config. Keeping
//! these readers together separates agent scheduling/profile policy from
//! terminal, frame, provider, MCP, permission, and hook config domains.

use super::{
    BTreeMap, DEFAULT_AGENT_ACTION_FAILURE_RETRY_LIMIT,
    DEFAULT_AGENT_COMPACTION_RAW_RETENTION_PERCENT, DEFAULT_AGENT_LOOP_LIMIT,
    DEFAULT_AGENT_PEER_MESSAGE_LOOP_LIMIT, DEFAULT_AGENT_ROUTING,
    DEFAULT_AUTO_SIZING_FALLBACK_POLICY, DEFAULT_MAX_CONCURRENT_AGENTS, DEFAULT_MAX_QUEUED_BYTES,
    DEFAULT_MAX_QUEUED_TURNS, DEFAULT_MAX_ROOT_SUBAGENTS, DEFAULT_MAX_SUBAGENT_DEPTH,
    DEFAULT_MAX_SUBAGENT_PANES_PER_WINDOW, DEFAULT_MAX_SUBAGENTS_PER_SUBAGENT,
    DEFAULT_SUBAGENT_WAIT_POLICY, MezError, Result, RuntimeAgentPersonalityProfile,
    RuntimeAutoSizingConfig, RuntimeAutoSizingFallbackPolicy, SubagentProfile, SubagentWaitPolicy,
    Value, builtin_subagent_profiles, runtime_config_permission_preset, runtime_cooperation_mode,
    runtime_json_bool, runtime_json_object, runtime_json_string, runtime_json_string_array,
    runtime_json_string_map,
};
use mez_agent::{
    AllowedActionSet, AutoSizingRoutingPolicy, DEFAULT_AGENT_TURN_TIMEOUT_MS,
    DEFAULT_PROVIDER_RETRY_POLICY, ProviderRetryPolicy,
};

use crate::session_title::SessionTitlePolicy;

/// Parses the static MAAP action set enabled for every ordinary provider request.
pub(crate) fn runtime_agent_enabled_actions_from_config(root: &Value) -> Result<AllowedActionSet> {
    let Some(agents) = runtime_json_object(root, "agents") else {
        return Ok(AllowedActionSet::all_enabled());
    };
    let Some(values) = runtime_json_string_array(agents.get("enabled_actions"))? else {
        return Ok(AllowedActionSet::all_enabled());
    };
    if values.is_empty() {
        return Err(MezError::config(
            "agents.enabled_actions must contain at least one action",
        ));
    }
    let (actions, issues) = crate::config::action_lists::classify_action_list(
        values.iter().map(|name| Some(name.as_str())),
        false,
    );
    if let Some(issue) = issues.first() {
        use crate::config::action_lists::ActionListIssue;
        let message = match issue {
            ActionListIssue::Unknown(name) => {
                format!("agents.enabled_actions contains unknown action `{name}`")
            }
            ActionListIssue::ControllerOnly(name) => {
                format!("agents.enabled_actions cannot enable controller-only action `{name}`")
            }
            ActionListIssue::NonString | ActionListIssue::Duplicate(_) => {
                unreachable!("runtime string-array reader excludes these issues")
            }
        };
        return Err(MezError::config(message));
    }
    Ok(AllowedActionSet::from_actions(actions))
}

/// User-selected policy for idle sleep inhibition during active agent turns.
///
/// The configuration contract is platform-neutral. Platform backends may
/// report unsupported or partial activation without changing agent execution.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum ActiveTurnSleepInhibition {
    /// Preserve current host power behavior.
    #[default]
    Disabled,
    /// Prevent automatic idle system sleep while a turn is running.
    System,
    /// Also request display wakefulness where the platform supports it.
    SystemAndDisplay,
}

/// Parses the user-controlled active-turn sleep-inhibition policy.
pub(crate) fn runtime_active_turn_sleep_inhibition_from_config(
    root: &Value,
) -> Result<ActiveTurnSleepInhibition> {
    let Some(agents) = runtime_json_object(root, "agents") else {
        return Ok(ActiveTurnSleepInhibition::Disabled);
    };
    let Some(value) = agents.get("active_turn_sleep_inhibition") else {
        return Ok(ActiveTurnSleepInhibition::Disabled);
    };
    match runtime_json_string(Some(value)) {
        Some("disabled") => Ok(ActiveTurnSleepInhibition::Disabled),
        Some("system") => Ok(ActiveTurnSleepInhibition::System),
        Some("system-and-display") => Ok(ActiveTurnSleepInhibition::SystemAndDisplay),
        _ => Err(MezError::config(
            "agents.active_turn_sleep_inhibition must be disabled, system, or system-and-display",
        )),
    }
}

/// Execution mode for agent shell commands in local-shell panes.
///
/// Native mode spawns a fresh shell process derived from pane root-process
/// metadata and never writes to or reads from the pane PTY. Pane mode delivers
/// actions through the pane's interactive shell.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum ShellMode {
    /// Execute actions in a spawned shell process inferred from the pane
    /// root process.
    #[default]
    Native,
    /// Execute actions through the active pane shell.
    Pane,
}

impl ShellMode {
    /// Returns the stable config value name for this mode.
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Pane => "pane",
            Self::Native => "native",
        }
    }
}

/// Parses the user-controlled agent shell execution mode.
pub(crate) fn runtime_shell_mode_from_config(root: &Value) -> Result<ShellMode> {
    let Some(agents) = runtime_json_object(root, "agents") else {
        return Ok(ShellMode::Native);
    };
    let Some(value) = agents.get("shell_mode") else {
        return Ok(ShellMode::Native);
    };
    match runtime_json_string(Some(value)) {
        Some("pane") => Ok(ShellMode::Pane),
        Some("native") => Ok(ShellMode::Native),
        _ => Err(MezError::config("agents.shell_mode must be pane or native")),
    }
}

/// Parses the maximum number of concurrently scheduled agent turns.
pub(crate) fn runtime_max_concurrent_agents_from_config(root: &Value) -> Result<usize> {
    runtime_positive_agents_usize_from_config(
        root,
        "max_concurrent_agents",
        DEFAULT_MAX_CONCURRENT_AGENTS,
    )
}

/// Parses the maximum number of turns retained in the agent scheduler queue.
pub(crate) fn runtime_max_queued_agent_turns_from_config(root: &Value) -> Result<usize> {
    runtime_positive_agents_usize_from_config(root, "max_queued_turns", DEFAULT_MAX_QUEUED_TURNS)
}

/// Parses the estimated-byte budget retained by the agent scheduler queue.
pub(crate) fn runtime_max_queued_agent_bytes_from_config(root: &Value) -> Result<usize> {
    runtime_positive_agents_usize_from_config(root, "max_queued_bytes", DEFAULT_MAX_QUEUED_BYTES)
}

/// Captured policy for the shared canonical compaction lifecycle.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum CompactionMode {
    /// Replace eligible source with a provider-produced summary.
    #[default]
    Summary,
    /// Omit eligible source without invoking a compactor model.
    RawTail,
}

impl CompactionMode {
    /// Stable configuration spelling, independent of persisted epoch policy.
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Summary => "summary",
            Self::RawTail => "raw_tail",
        }
    }
}

/// Parses the mode selected for newly admitted compaction operations.
pub(crate) fn runtime_agent_compaction_mode_from_config(root: &Value) -> Result<CompactionMode> {
    let Some(value) =
        runtime_json_object(root, "agents").and_then(|agents| agents.get("compaction_mode"))
    else {
        return Ok(CompactionMode::Summary);
    };
    match runtime_json_string(Some(value)) {
        Some("summary") => Ok(CompactionMode::Summary),
        Some("raw_tail") => Ok(CompactionMode::RawTail),
        _ => Err(MezError::config(
            "agents.compaction_mode must be summary or raw_tail",
        )),
    }
}

/// Parses the retained raw-tail percentage used during context compaction.
pub(crate) fn runtime_agent_compaction_raw_retention_percent_from_config(
    root: &Value,
) -> Result<usize> {
    let Some(agents) = runtime_json_object(root, "agents") else {
        return Ok(DEFAULT_AGENT_COMPACTION_RAW_RETENTION_PERCENT);
    };
    let Some(value) = agents.get("compaction_raw_retention_percent") else {
        return Ok(DEFAULT_AGENT_COMPACTION_RAW_RETENTION_PERCENT);
    };
    let percent = value.as_u64().ok_or_else(|| {
        MezError::config("agents.compaction_raw_retention_percent must be an integer from 1 to 100")
    })?;
    if !(1..=100).contains(&percent) {
        return Err(MezError::config(
            "agents.compaction_raw_retention_percent must be an integer from 1 to 100",
        ));
    }
    Ok(percent as usize)
}

/// Parses whether routing model and reasoning sizing is enabled.
pub(crate) fn runtime_agent_routing_from_config(root: &Value) -> Result<bool> {
    let Some(agents) = runtime_json_object(root, "agents") else {
        return Ok(DEFAULT_AGENT_ROUTING);
    };
    let Some(value) = agents.get("routing") else {
        return Ok(DEFAULT_AGENT_ROUTING);
    };
    runtime_json_bool(Some(value))
        .ok_or_else(|| MezError::config("agents.routing must be a boolean"))
}

/// Parses user-configured system prompt text appended to the base prompt.
pub(crate) fn runtime_agent_custom_system_prompt_from_config(
    root: &Value,
) -> Result<Option<String>> {
    let Some(agents) = runtime_json_object(root, "agents") else {
        return Ok(None);
    };
    let Some(value) = agents.get("custom_system_prompt") else {
        return Ok(None);
    };
    let prompt = value
        .as_str()
        .ok_or_else(|| MezError::config("agents.custom_system_prompt must be a string"))?;
    Ok((!prompt.trim().is_empty()).then(|| prompt.to_string()))
}

/// Parses MCP server ids that should be exposed on every applicable model turn.
pub(crate) fn runtime_always_exposed_mcp_servers_from_config(root: &Value) -> Result<Vec<String>> {
    let Some(agents) = runtime_json_object(root, "agents") else {
        return Ok(Vec::new());
    };
    runtime_json_string_array(agents.get("always_exposed_mcp_servers"))
        .map(Option::unwrap_or_default)
}

/// Parses the configured default personality profile id.
pub(crate) fn runtime_default_agent_personality_from_config(
    root: &Value,
) -> Result<Option<String>> {
    let Some(agents) = runtime_json_object(root, "agents") else {
        return Ok(None);
    };
    let Some(value) = agents.get("default_personality") else {
        return Ok(None);
    };
    let profile = value
        .as_str()
        .ok_or_else(|| MezError::config("agents.default_personality must be a string"))?;
    if profile.trim().is_empty() {
        return Ok(None);
    }
    validate_agent_personality_profile_id(profile)?;
    Ok(Some(profile.to_string()))
}

/// Parses the model-correctable action failure retry budget.
pub(crate) fn runtime_agent_action_failure_retry_limit_from_config(root: &Value) -> Result<usize> {
    runtime_positive_agents_usize_from_config(
        root,
        "action_failure_retry_limit",
        DEFAULT_AGENT_ACTION_FAILURE_RETRY_LIMIT,
    )
}

/// Parses provider-error retry count and explicit unlimited mode.
pub(crate) fn runtime_provider_error_retry_policy_from_config(
    root: &Value,
) -> Result<ProviderRetryPolicy> {
    let mut policy = DEFAULT_PROVIDER_RETRY_POLICY;
    let Some(agents) = runtime_json_object(root, "agents") else {
        return Ok(policy);
    };
    if let Some(value) = agents.get("provider_error_retry_limit") {
        let limit = value.as_u64().ok_or_else(|| {
            MezError::config("agents.provider_error_retry_limit must be a non-negative integer")
        })?;
        policy.max_attempts = u32::try_from(limit).map_err(|_| {
            MezError::config("agents.provider_error_retry_limit must not exceed 4294967295")
        })?;
    }
    if let Some(value) = agents.get("provider_error_retry_unlimited") {
        policy.unlimited = runtime_json_bool(Some(value)).ok_or_else(|| {
            MezError::config("agents.provider_error_retry_unlimited must be a boolean")
        })?;
    }
    Ok(policy)
}

/// Parses the total wall-clock deadline snapshotted for each new agent turn.
pub(crate) fn runtime_agent_turn_timeout_ms_from_config(root: &Value) -> Result<u64> {
    let Some(agents) = runtime_json_object(root, "agents") else {
        return Ok(DEFAULT_AGENT_TURN_TIMEOUT_MS);
    };
    let Some(value) = agents.get("turn_timeout_ms") else {
        return Ok(DEFAULT_AGENT_TURN_TIMEOUT_MS);
    };
    match value.as_u64() {
        Some(timeout_ms) if timeout_ms > 0 => Ok(timeout_ms),
        _ => Err(MezError::config(
            "agents.turn_timeout_ms must be a positive integer",
        )),
    }
}

/// Parses the configured bounded default for native shell command actions.
pub(crate) fn runtime_agent_native_shell_timeout_ms_from_config(root: &Value) -> Result<u64> {
    let Some(agents) = runtime_json_object(root, "agents") else {
        return Ok(mez_agent::DEFAULT_NATIVE_SHELL_TIMEOUT_MS);
    };
    let Some(value) = agents.get("native_shell_timeout_ms") else {
        return Ok(mez_agent::DEFAULT_NATIVE_SHELL_TIMEOUT_MS);
    };
    match value.as_u64() {
        Some(timeout_ms) if (1..=mez_agent::MAX_NATIVE_SHELL_TIMEOUT_MS).contains(&timeout_ms) => {
            Ok(timeout_ms)
        }
        _ => Err(MezError::config(
            "agents.native_shell_timeout_ms must be an integer from 1 to 86400000",
        )),
    }
}

/// Parses the `/loop` work-iteration budget from `[agents]`.
pub(crate) fn runtime_agent_loop_limit_from_config(root: &Value) -> Result<usize> {
    runtime_positive_agents_usize_from_config(root, "loop_limit", DEFAULT_AGENT_LOOP_LIMIT)
}

/// Parses the peer-message-triggered turn budget from `[agents]`.
///
/// The value is the runaway control for iterations started by peer messages. It
/// does not cap injected message counts, payload bytes, or peer turns per window.
pub(crate) fn runtime_agent_peer_message_loop_limit_from_config(root: &Value) -> Result<usize> {
    runtime_positive_agents_usize_from_config(
        root,
        "peer_message_loop_limit",
        DEFAULT_AGENT_PEER_MESSAGE_LOOP_LIMIT,
    )
}

/// Pane echo verbosity for peer and runtime bridge MMP traffic.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum PeerMessageLogMode {
    /// Canonical plaintext and supported Markdown payloads create pane rows.
    #[default]
    Normal,
    /// Every peer echo logs its full bounded raw payload, bridge traffic included.
    Verbose,
}

impl PeerMessageLogMode {
    /// Every accepted `agents.peer_message_log_mode` value.
    pub(crate) fn parse(value: &str) -> Option<Self> {
        match value {
            "normal" => Some(Self::Normal),
            "verbose" => Some(Self::Verbose),
            _ => None,
        }
    }
}

/// Returns whether a peer media type uses the safe Markdown pane renderer.
pub(crate) fn runtime_peer_message_presentation_is_markdown(content_type: Option<&str>) -> bool {
    matches!(
        content_type,
        Some("text/markdown") | Some("text/markdown; charset=utf-8")
    )
}

/// Returns whether a peer payload may create a pane presentation row.
///
/// Normal mode accepts the canonical plaintext type and the supported Markdown
/// types; verbose mode displays every accepted bounded payload as raw text or
/// through its safe specialized renderer. This is presentation-only and does
/// not affect peer delivery, context, approval, or turn-trigger behavior.
pub(crate) fn runtime_peer_message_presentation_is_visible(
    log_mode: PeerMessageLogMode,
    content_type: Option<&str>,
) -> bool {
    log_mode == PeerMessageLogMode::Verbose
        || content_type == Some("text/plain; charset=utf-8")
        || runtime_peer_message_presentation_is_markdown(content_type)
}

/// Parses the pane peer-message log mode from `[agents]`.
///
/// An absent, unreadable, or unknown key keeps the documented `normal` default.
pub(crate) fn runtime_agent_peer_message_log_mode_from_config(root: &Value) -> PeerMessageLogMode {
    let Some(agents) = runtime_json_object(root, "agents") else {
        return PeerMessageLogMode::Normal;
    };
    let Some(value) = agents.get("peer_message_log_mode") else {
        return PeerMessageLogMode::Normal;
    };
    value
        .as_str()
        .and_then(PeerMessageLogMode::parse)
        .unwrap_or(PeerMessageLogMode::Normal)
}

/// Parses the saved-session title source policy from `[agents]`.
///
/// An absent key keeps the documented `generated` default so existing configs
/// keep working without a migration step. Unknown values are rejected here as
/// well as by config validation so a programmatically built config cannot select
/// an undefined title source.
pub(crate) fn runtime_agent_session_title_policy_from_config(
    root: &Value,
) -> Result<SessionTitlePolicy> {
    let Some(agents) = runtime_json_object(root, "agents") else {
        return Ok(SessionTitlePolicy::default());
    };
    let Some(value) = agents.get("session_title_policy") else {
        return Ok(SessionTitlePolicy::default());
    };
    let value = value
        .as_str()
        .ok_or_else(|| MezError::config("agents.session_title_policy must be a string"))?;
    SessionTitlePolicy::parse(value).ok_or_else(|| {
        MezError::config(
            "agents.session_title_policy must be generated, objective, last_prompt, or first_prompt",
        )
    })
}

/// Parses automatic turn model-sizing configuration from `[agents.auto_sizing]`.
pub(crate) fn runtime_agent_auto_sizing_from_config(
    root: &Value,
) -> Result<RuntimeAutoSizingConfig> {
    let Some(agents) = runtime_json_object(root, "agents") else {
        return Ok(RuntimeAutoSizingConfig::default());
    };
    let Some(auto_sizing) = agents.get("auto_sizing").and_then(Value::as_object) else {
        return Ok(RuntimeAutoSizingConfig::default());
    };
    let mut config = RuntimeAutoSizingConfig::default();
    if let Some(profile) = runtime_json_string(auto_sizing.get("router_model_profile")) {
        config.router_model_profile = profile.to_string();
    }
    if let Some(profile) = runtime_json_string(auto_sizing.get("small_model_profile")) {
        config.small_model_profile = profile.to_string();
    }
    if let Some(profile) = runtime_json_string(auto_sizing.get("medium_model_profile")) {
        config.medium_model_profile = profile.to_string();
    }
    if let Some(profile) = runtime_json_string(auto_sizing.get("large_model_profile")) {
        config.large_model_profile = profile.to_string();
    }
    if let Some(value) = auto_sizing.get("allowed_reasoning_efforts") {
        config.allowed_reasoning_efforts =
            runtime_json_string_array(Some(value))?.ok_or_else(|| {
                MezError::config("agents.auto_sizing.allowed_reasoning_efforts must be an array")
            })?;
        if config.allowed_reasoning_efforts.is_empty() {
            return Err(MezError::config(
                "agents.auto_sizing.allowed_reasoning_efforts must not be empty",
            ));
        }
    }
    if let Some(policy) = runtime_json_string(auto_sizing.get("fallback_policy")) {
        config.fallback_policy = match policy {
            DEFAULT_AUTO_SIZING_FALLBACK_POLICY => {
                RuntimeAutoSizingFallbackPolicy::UseDefaultProfile
            }
            other => {
                return Err(MezError::config(format!(
                    "agents.auto_sizing.fallback_policy `{other}` is not supported"
                )));
            }
        };
    }
    for (path, value) in [
        (
            "agents.auto_sizing.router_model_profile",
            config.router_model_profile.as_str(),
        ),
        (
            "agents.auto_sizing.small_model_profile",
            config.small_model_profile.as_str(),
        ),
        (
            "agents.auto_sizing.medium_model_profile",
            config.medium_model_profile.as_str(),
        ),
        (
            "agents.auto_sizing.large_model_profile",
            config.large_model_profile.as_str(),
        ),
    ] {
        if value.trim().is_empty() {
            return Err(MezError::config(format!("{path} must not be empty")));
        }
    }
    for effort in &config.allowed_reasoning_efforts {
        if !matches!(effort.as_str(), "low" | "medium" | "high" | "xhigh") {
            return Err(MezError::config(format!(
                "agents.auto_sizing.allowed_reasoning_efforts contains unsupported effort `{effort}`"
            )));
        }
    }
    Ok(config)
}

/// Parses the root-turn application policy for completed auto-sizing decisions.
pub(crate) fn runtime_agent_root_routing_policy_from_config(
    root: &Value,
) -> Result<AutoSizingRoutingPolicy> {
    let Some(agents) = runtime_json_object(root, "agents") else {
        return Ok(AutoSizingRoutingPolicy::default());
    };
    let Some(auto_sizing) = agents.get("auto_sizing").and_then(Value::as_object) else {
        return Ok(AutoSizingRoutingPolicy::default());
    };
    let Some(policy) = runtime_json_string(auto_sizing.get("root_routing_policy")) else {
        return Ok(AutoSizingRoutingPolicy::default());
    };
    AutoSizingRoutingPolicy::parse(policy).ok_or_else(|| {
        MezError::config(format!(
            "agents.auto_sizing.root_routing_policy `{policy}` is not supported"
        ))
    })
}

/// Parses one positive integer setting from the `[agents]` table.
fn runtime_positive_agents_usize_from_config(
    root: &Value,
    key: &str,
    default: usize,
) -> Result<usize> {
    let Some(agents) = runtime_json_object(root, "agents") else {
        return Ok(default);
    };
    let Some(value) = agents.get(key) else {
        return Ok(default);
    };
    let Some(limit) = value.as_u64() else {
        return Err(MezError::config(format!(
            "agents.{key} must be a positive integer"
        )));
    };
    let limit = usize::try_from(limit)
        .map_err(|_| MezError::config(format!("agents.{key} is too large")))?;
    if limit == 0 {
        return Err(MezError::config(format!(
            "agents.{key} must be greater than zero"
        )));
    }
    Ok(limit)
}

/// Parses the maximum number of subagent panes that may share one window.
pub(crate) fn runtime_max_subagent_panes_per_window_from_config(root: &Value) -> Result<usize> {
    runtime_positive_agents_usize_from_config(
        root,
        "max_subagent_panes_per_window",
        DEFAULT_MAX_SUBAGENT_PANES_PER_WINDOW,
    )
}

/// Parses the maximum direct subagents available to a root pane agent.
pub(crate) fn runtime_max_root_subagents_from_config(root: &Value) -> Result<usize> {
    runtime_positive_agents_usize_from_config(
        root,
        "max_root_subagents",
        DEFAULT_MAX_ROOT_SUBAGENTS,
    )
}

/// Parses the maximum direct subagents available to a spawned subagent.
pub(crate) fn runtime_max_subagents_per_subagent_from_config(root: &Value) -> Result<usize> {
    runtime_positive_agents_usize_from_config(
        root,
        "max_subagents_per_subagent",
        DEFAULT_MAX_SUBAGENTS_PER_SUBAGENT,
    )
}

/// Parses the maximum nested subagent delegation depth.
pub(crate) fn runtime_max_subagent_depth_from_config(root: &Value) -> Result<usize> {
    runtime_positive_agents_usize_from_config(root, "max_depth", DEFAULT_MAX_SUBAGENT_DEPTH)
}

/// Parses how parent agent turns wait for MAAP-spawned child subagents.
pub(crate) fn runtime_subagent_wait_policy_from_config(root: &Value) -> Result<SubagentWaitPolicy> {
    let Some(agents) = runtime_json_object(root, "agents") else {
        return Ok(DEFAULT_SUBAGENT_WAIT_POLICY);
    };
    let Some(value) = agents.get("subagent_wait_policy") else {
        return Ok(DEFAULT_SUBAGENT_WAIT_POLICY);
    };
    let Some(policy) = runtime_json_string(Some(value)) else {
        return Err(MezError::config(
            "agents.subagent_wait_policy must be a string",
        ));
    };
    match policy {
        "join" | "join-and-wait" | "wait" => Ok(SubagentWaitPolicy::Join),
        "detach" | "fire-and-forget" => Ok(SubagentWaitPolicy::Detach),
        _ => Err(MezError::config(
            "agents.subagent_wait_policy must be join or detach",
        )),
    }
}

/// Selects how future subagent display names are allocated.
///
/// This config setting is deliberately prospective: it changes the mode read
/// by a future allocator without rewriting names already stored in runtime
/// lineage or persisted conversations.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum SubagentNameMode {
    /// Use the machine display-name corpus.
    #[default]
    Machine,
    /// Use the alien display-name corpus.
    Alien,
    /// Use the human display-name corpus.
    Human,
    /// Use the canonical runtime agent id verbatim.
    Literal,
}

impl SubagentNameMode {
    /// Parses one exact configuration value into a display-name mode.
    pub(crate) fn parse(value: &str) -> Option<Self> {
        match value {
            "machine" => Some(Self::Machine),
            "alien" => Some(Self::Alien),
            "human" => Some(Self::Human),
            "literal" => Some(Self::Literal),
            _ => None,
        }
    }

    /// Returns the canonical configuration spelling for this mode.
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Machine => "machine",
            Self::Alien => "alien",
            Self::Human => "human",
            Self::Literal => "literal",
        }
    }
}

/// Parses the prospective subagent display-name allocation mode from `[agents]`.
pub(crate) fn runtime_subagent_name_mode_from_config(root: &Value) -> Result<SubagentNameMode> {
    let Some(agents) = runtime_json_object(root, "agents") else {
        return Ok(SubagentNameMode::default());
    };
    let Some(value) = agents.get("name_mode") else {
        return Ok(SubagentNameMode::default());
    };
    let value = runtime_json_string(Some(value)).ok_or_else(|| {
        MezError::config(format!(
            "agents.name_mode must be {}, alien, human, or literal",
            SubagentNameMode::Machine.name()
        ))
    })?;
    SubagentNameMode::parse(value).ok_or_else(|| {
        MezError::config(format!(
            "agents.name_mode must be {}, alien, human, or literal",
            SubagentNameMode::Machine.name()
        ))
    })
}

/// Runs the runtime subagent profiles from config operation for this subsystem.
///
/// The function keeps parsing, state changes, and error propagation in
/// the owning module so callers receive typed results instead of relying
/// on duplicated control-flow logic.
pub(crate) fn runtime_subagent_profiles_from_config(
    root: &Value,
) -> Result<BTreeMap<String, SubagentProfile>> {
    let mut profiles = builtin_subagent_profiles();
    let Some(configured) = runtime_json_object(root, "subagents") else {
        return Ok(profiles);
    };
    for (profile_id, value) in configured {
        validate_subagent_profile_id(profile_id)?;
        let object = value
            .as_object()
            .ok_or_else(|| MezError::config("subagent profile must be an object"))?;
        let name = runtime_json_string(object.get("name"))
            .unwrap_or(profile_id)
            .to_string();
        let description = runtime_json_string(object.get("description"))
            .unwrap_or("")
            .to_string();
        let terminal = runtime_json_bool(object.get("terminal")).unwrap_or(false);
        let allowed_actions = object
            .get("allowed_actions")
            .map(|value| {
                let values = runtime_json_string_array(Some(value))?.ok_or_else(|| {
                    MezError::config("subagent allowed_actions must be a string array")
                })?;
                if values.is_empty() {
                    return Err(MezError::config(
                        "subagent allowed_actions must contain at least one action",
                    ));
                }
                let (actions, issues) = crate::config::action_lists::classify_action_list(
                    values.iter().map(|name| Some(name.as_str())),
                    false,
                );
                if let Some(issue) = issues.first() {
                    use crate::config::action_lists::ActionListIssue;
                    let message = match issue {
                        ActionListIssue::Unknown(name) => {
                            format!("subagent allowed_actions contains unknown action `{name}`")
                        }
                        ActionListIssue::ControllerOnly(name) => format!(
                            "subagent allowed_actions cannot enable controller-only action `{name}`"
                        ),
                        ActionListIssue::NonString | ActionListIssue::Duplicate(_) => {
                            unreachable!("runtime string-array reader excludes these issues")
                        }
                    };
                    return Err(MezError::config(message));
                }
                Ok(actions)
            })
            .transpose()?;
        let developer_instructions = runtime_json_string(object.get("developer_instructions"))
            .or_else(|| runtime_json_string(object.get("developer_prompt")))
            .map(ToOwned::to_owned);
        let model_profile = runtime_json_string(object.get("model_profile"))
            .or_else(|| runtime_json_string(object.get("model_profile_override")))
            .map(ToOwned::to_owned);
        let permission_preset = runtime_json_string(object.get("permission_preset"))
            .or_else(|| runtime_json_string(object.get("permission_override")))
            .map(runtime_config_permission_preset)
            .transpose()?;
        let mcp_servers = runtime_json_string_array(object.get("mcp_servers"))?.unwrap_or_default();
        let shell_env = runtime_json_string_map(object.get("shell_env"))?.unwrap_or_default();
        let default_cooperation_mode = runtime_json_string(object.get("default_cooperation_mode"))
            .or_else(|| runtime_json_string(object.get("default_mode")))
            .map(runtime_cooperation_mode)
            .transpose()?;
        let default_read_scopes =
            runtime_json_string_array(object.get("default_read_scopes"))?.unwrap_or_default();
        let default_write_scopes =
            runtime_json_string_array(object.get("default_write_scopes"))?.unwrap_or_default();
        profiles.insert(
            profile_id.clone(),
            SubagentProfile {
                id: profile_id.clone(),
                name,
                description,
                terminal,
                intrinsic_action_ceiling: None,
                allowed_actions,
                developer_instructions,
                model_profile,
                permission_preset,
                mcp_servers,
                shell_env,
                default_cooperation_mode,
                default_read_scopes,
                default_write_scopes,
            },
        );
    }
    Ok(profiles)
}

/// Parses user-defined agent personality profiles.
pub(crate) fn runtime_agent_personality_profiles_from_config(
    root: &Value,
) -> std::result::Result<BTreeMap<String, RuntimeAgentPersonalityProfile>, (&str, Box<MezError>)> {
    let mut profiles = BTreeMap::new();
    let Some(configured) = runtime_json_object(root, "personalities") else {
        return Ok(profiles);
    };
    for (profile_id, value) in configured {
        validate_agent_personality_profile_id(profile_id)
            .map_err(|error| (profile_id.as_str(), Box::new(error)))?;
        let object = value.as_object().ok_or_else(|| {
            (
                profile_id.as_str(),
                Box::new(MezError::config("personality profile must be an object")),
            )
        })?;
        let profile = RuntimeAgentPersonalityProfile {
            id: profile_id.clone(),
            name: runtime_json_string(object.get("name")).map(ToOwned::to_owned),
            system_prompt: runtime_json_string(object.get("system_prompt"))
                .or_else(|| runtime_json_string(object.get("instructions")))
                .map(ToOwned::to_owned),
            response_style: runtime_json_string(object.get("response_style"))
                .or_else(|| runtime_json_string(object.get("style")))
                .map(ToOwned::to_owned),
            model_profile: runtime_json_string(object.get("model_profile")).map(ToOwned::to_owned),
            planning_enabled: runtime_json_bool(object.get("planning_enabled"))
                .or_else(|| runtime_json_bool(object.get("planning"))),
            routing_enabled: runtime_json_bool(object.get("routing_enabled"))
                .or_else(|| runtime_json_bool(object.get("routing"))),
        };
        profiles.insert(profile_id.clone(), profile);
    }
    Ok(profiles)
}

/// Validates one configured personality profile id.
///
/// # Parameters
/// - `profile_id`: The candidate profile id from config or a slash command.
fn validate_agent_personality_profile_id(profile_id: &str) -> Result<()> {
    if profile_id.is_empty()
        || !profile_id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
    {
        return Err(MezError::config(
            "personality profile id must contain only ASCII letters, digits, hyphen, or underscore",
        ));
    }
    Ok(())
}

/// Runs the validate subagent profile id operation for this subsystem.
///
/// The function keeps parsing, state changes, and error propagation in
/// the owning module so callers receive typed results instead of relying
/// on duplicated control-flow logic.
fn validate_subagent_profile_id(profile_id: &str) -> Result<()> {
    if profile_id.trim().is_empty()
        || profile_id.chars().any(char::is_control)
        || profile_id.contains('/')
    {
        return Err(MezError::config("subagent profile name is invalid"));
    }
    Ok(())
}

#[cfg(test)]
mod action_list_reader_tests {
    use super::*;

    /// Root omission keeps the default catalog, repeated valid names remain
    /// accepted, and the first invalid name determines the runtime error.
    #[test]
    fn root_action_reader_preserves_defaults_duplicates_and_error_order() {
        assert_eq!(
            runtime_agent_enabled_actions_from_config(&serde_json::json!({})).unwrap(),
            AllowedActionSet::all_enabled()
        );
        let repeated = serde_json::json!({"agents": {"enabled_actions": ["say", "say"]}});
        assert_eq!(
            runtime_agent_enabled_actions_from_config(&repeated).unwrap(),
            AllowedActionSet::say_only()
        );
        let invalid = serde_json::json!({"agents": {
            "enabled_actions": ["say", "unknown", "request_capability"]
        }});
        assert_eq!(
            runtime_agent_enabled_actions_from_config(&invalid)
                .unwrap_err()
                .message(),
            "agents.enabled_actions contains unknown action `unknown`"
        );
    }

    /// Child omission inherits its restriction, while duplicate names remain
    /// accepted and the first invalid action retains its original diagnostic.
    #[test]
    fn child_action_reader_preserves_optional_and_error_order() {
        let absent = serde_json::json!({"subagents": {"reviewer": {}}});
        assert!(
            runtime_subagent_profiles_from_config(&absent).unwrap()["reviewer"]
                .allowed_actions
                .is_none()
        );
        let repeated = serde_json::json!({"subagents": {"reviewer": {
            "allowed_actions": ["say", "say"]
        }}});
        assert_eq!(
            runtime_subagent_profiles_from_config(&repeated).unwrap()["reviewer"]
                .allowed_actions
                .as_deref(),
            Some(&[mez_agent::AllowedAction::Say, mez_agent::AllowedAction::Say][..])
        );
        let invalid = serde_json::json!({"subagents": {"reviewer": {
            "allowed_actions": ["request_capability", "unknown"]
        }}});
        assert_eq!(
            runtime_subagent_profiles_from_config(&invalid)
                .unwrap_err()
                .message(),
            "subagent allowed_actions cannot enable controller-only action `request_capability`"
        );
    }
}
