//! Config Schema implementation.
//!
//! This module owns the config schema boundary for Mezzanine. It keeps related
//! state transitions and helper routines localized so neighboring modules
//! interact through typed APIs instead of duplicating subsystem details.

// Known config schema keys and schema validation helpers.

/// Defines the PRIMARY CONFIG FILENAMES const used by this subsystem.
///
/// Keeping this value documented makes the contract explicit at the module
/// boundary and avoids relying on call-site inference.
pub const PRIMARY_CONFIG_FILENAMES: &[&str] =
    &["config.toml", "config.yaml", "config.yml", "config.json"];

/// Defines the BASELINE TOP LEVEL KEYS const used by this subsystem.
///
/// Keeping this value documented makes the contract explicit at the module
/// boundary and avoids relying on call-site inference.
pub const BASELINE_TOP_LEVEL_KEYS: &[&str] = &[
    "version",
    "host",
    "runtime",
    "transport",
    "terminal",
    "external_editor",
    "keys",
    "key_preset",
    "key_presets",
    "frames",
    "theme",
    "themes",
    "history",
    "memory",
    "issues",
    "skills",
    "agents",
    "model_profiles",
    "model_presets",
    "permissions",
    "providers",
    "subagents",
    "personalities",
    "mcp_servers",
    "auth",
    "instructions",
    "hooks",
    "audit",
    "extensions",
];

use mez_agent::CONFIG_CHANGE_OPERATION_NAMES;

/// One provider-visible annotation for a supported live `config_change` path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ConfigChangePathAnnotation {
    /// Dotted path pattern accepted by the live mutation planner.
    pub pattern: &'static str,
    /// Why an agent would mutate this path.
    pub purpose: &'static str,
    /// Supported value type for `set` operations.
    pub value_type: &'static str,
    /// Required value format or dynamic-segment convention.
    pub format: &'static str,
    /// Provider-visible operations supported for this path pattern.
    pub operations: &'static [&'static str],
}

/// Returns provider-facing annotations for model-authored live config paths.
///
/// The annotation set is intentionally compact: it groups paths by behavioral
/// contract instead of enumerating every concrete key. Validation still uses
/// the implementation schema after a `config_change` action is accepted.
pub fn config_change_setting_path_annotations() -> Vec<ConfigChangePathAnnotation> {
    vec![
        ConfigChangePathAnnotation {
            pattern: "version",
            purpose: "Set the primary Mezzanine config schema version.",
            value_type: "integer",
            format: "Positive TOML/JSON integer; normally leave unchanged unless migrating config.",
            operations: CONFIG_CHANGE_OPERATION_NAMES,
        },
        ConfigChangePathAnnotation {
            pattern: "external_editor.command",
            purpose: "Set the preferred blocking terminal editor command.",
            value_type: "string array",
            format: "Structured argv only; include {file} at most once or Mez appends the draft path.",
            operations: CONFIG_CHANGE_OPERATION_NAMES,
        },
        ConfigChangePathAnnotation {
            pattern: "frames.pane.status_preset",
            purpose: "Select the pane-status composition expanded before explicit pane overrides.",
            value_type: "string",
            format: "One of standard, minimal, agent-focused, or full-controls.",
            operations: CONFIG_CHANGE_OPERATION_NAMES,
        },
        ConfigChangePathAnnotation {
            pattern: "frames.window.pills.<name>.<key>",
            purpose: "Adjust one supported command-backed window status-pill setting.",
            value_type: "string or integer",
            format: "`<name>` is an ASCII identifier; `<key>` is one of label, command, interval_seconds, initial, timeout_ms, empty_behavior, error_behavior, max_output_chars, foreground, or background. Color values are names in the effective theme palette, not raw hex colors.",
            operations: CONFIG_CHANGE_OPERATION_NAMES,
        },
        ConfigChangePathAnnotation {
            pattern: "frames.pane.pills.<name>.<key>",
            purpose: "Adjust one supported built-in or command-backed pane status-pill setting.",
            value_type: "string, integer, or string array",
            format: "`<name>` is an ASCII identifier; `<key>` is one of field, command, cwd, interval_seconds, initial, timeout_ms, empty_behavior, error_behavior, max_output_chars, label, format, compact_format, when, min_width, max_width, priority, style, foreground, background, or on_click. Color values are names in the effective theme palette, not raw hex colors. Exactly one of field or command is required; command providers require cwd=pane.",
            operations: CONFIG_CHANGE_OPERATION_NAMES,
        },
        ConfigChangePathAnnotation {
            pattern: "theme.active",
            purpose: "Switch the active built-in or configured UI theme.",
            value_type: "string",
            format: "Theme name exactly as shown by :list-themes; set uses set-theme behavior.",
            operations: CONFIG_CHANGE_OPERATION_NAMES,
        },
        ConfigChangePathAnnotation {
            pattern: "theme.aliases.<alias>",
            purpose: "Override one named theme alias used by the active UI theme.",
            value_type: "string",
            format: "`<alias>` is an alias name; value must be #rgb or #rrggbb.",
            operations: CONFIG_CHANGE_OPERATION_NAMES,
        },
        ConfigChangePathAnnotation {
            pattern: "theme.colors.<slot>",
            purpose: "Override one concrete UI color slot.",
            value_type: "string",
            format: "`<slot>` is a color slot name; value must be #rgb, #rrggbb, or a valid alias name.",
            operations: CONFIG_CHANGE_OPERATION_NAMES,
        },
        ConfigChangePathAnnotation {
            pattern: "agents.<key>",
            purpose: "Change global agent behavior such as provider, model profile, compaction, or subagent limits.",
            value_type: "string, integer, or boolean",
            format: "Use supported agents keys; profile and enum fields are strings, counts/percents are integers, flags are booleans.",
            operations: CONFIG_CHANGE_OPERATION_NAMES,
        },
        ConfigChangePathAnnotation {
            pattern: "agents.auto_sizing.<key>",
            purpose: "Tune the auto-sizing router model, tier model profiles, reasoning efforts, or fallback behavior.",
            value_type: "string or string array",
            format: "Model profile fields are strings; allowed_reasoning_efforts is a string array.",
            operations: CONFIG_CHANGE_OPERATION_NAMES,
        },
        ConfigChangePathAnnotation {
            pattern: "model_profiles.<name>.<key>",
            purpose: "Create or adjust a named model profile used by agents or routing.",
            value_type: "string, integer, boolean, or string array",
            format: "`<name>` is the model profile identifier; supported keys exclude provider_options.",
            operations: CONFIG_CHANGE_OPERATION_NAMES,
        },
        ConfigChangePathAnnotation {
            pattern: "providers.<name>.<key>",
            purpose: "Create or adjust a named provider connection profile.",
            value_type: "string, boolean, or string array",
            format: "`<name>` is the provider identifier; supported keys exclude provider options, structured model records, and secrets.",
            operations: CONFIG_CHANGE_OPERATION_NAMES,
        },
        ConfigChangePathAnnotation {
            pattern: "providers.<name>.models.<entry>.<key>",
            purpose: "Create or adjust one provider model record field.",
            value_type: "string, integer, boolean, or string array",
            format: "`<name>` is the provider identifier and `<entry>` is the model record key; supported keys are id, display_name, aliases, context_window_tokens, max_input_tokens, max_output_tokens, reasoning_levels, and capabilities.",
            operations: CONFIG_CHANGE_OPERATION_NAMES,
        },
        ConfigChangePathAnnotation {
            pattern: "mcp_servers.<name>.<key>",
            purpose: "Enable, disable, or retarget a named MCP server without editing config files manually.",
            value_type: "string, integer, boolean, or string array",
            format: "`<name>` is the server identifier; supported keys exclude env, headers, tool approvals, and nested external capability fields except the dedicated paths below.",
            operations: CONFIG_CHANGE_OPERATION_NAMES,
        },
        ConfigChangePathAnnotation {
            pattern: "mcp_servers.<name>.external_capability.purpose",
            purpose: "Adjust concise model-visible MCP server purpose metadata without editing config files manually.",
            value_type: "string",
            format: "`<name>` is the server identifier; keep the value concise, non-secret, and focused on when agents should use the server.",
            operations: CONFIG_CHANGE_OPERATION_NAMES,
        },
        ConfigChangePathAnnotation {
            pattern: "mcp_servers.<name>.external_capability.usage_instructions",
            purpose: "Adjust model-visible MCP usage guidance for a named server without editing config files manually.",
            value_type: "string",
            format: "`<name>` is the server identifier; keep the value concise, non-secret, and focused on MCP usage rules.",
            operations: CONFIG_CHANGE_OPERATION_NAMES,
        },
        ConfigChangePathAnnotation {
            pattern: "mcp_servers.<name>.external_capability.<safety_flag>",
            purpose: "Classify MCP servers whose effects can bypass shell-mediated filesystem, process, or credential boundaries.",
            value_type: "boolean",
            format: "`<safety_flag>` is one of mutates_filesystem_outside_shell, executes_processes_outside_shell, or accesses_credentials_outside_shell.",
            operations: CONFIG_CHANGE_OPERATION_NAMES,
        },
        ConfigChangePathAnnotation {
            pattern: "history.<key>",
            purpose: "Adjust scrollback retention and history persistence.",
            value_type: "integer or boolean",
            format: "lines/rotate_lines/saved_sessions_limit/saved_sessions_retention_days are integers; persist is boolean.",
            operations: CONFIG_CHANGE_OPERATION_NAMES,
        },
        ConfigChangePathAnnotation {
            pattern: "memory.<key>",
            purpose: "Adjust persistent memory enablement, pruning limits, FTS behavior, and default retention.",
            value_type: "integer or boolean",
            format: "enabled/fts_enabled/archive_before_prune are booleans; max_records, max_bytes, and default_ttl_days are integers.",
            operations: CONFIG_CHANGE_OPERATION_NAMES,
        },
        ConfigChangePathAnnotation {
            pattern: "issues.<key>",
            purpose: "Adjust local SQLite issue tracking enablement and database path.",
            value_type: "string or boolean",
            format: "enabled is boolean; database_path is a string.",
            operations: CONFIG_CHANGE_OPERATION_NAMES,
        },
        ConfigChangePathAnnotation {
            pattern: "permissions.<key>",
            purpose: "Change high-level permission defaults and approval behavior.",
            value_type: "string or string array",
            format: "Supported scalar permission keys excluding user-only sandbox authority and command-rule arrays.",
            operations: CONFIG_CHANGE_OPERATION_NAMES,
        },
        ConfigChangePathAnnotation {
            pattern: "<static-section>.<key>",
            purpose: "Adjust supported scalar settings in terminal, keys, frames, auth, instructions, hooks, or audit sections.",
            value_type: "string, integer, boolean, or string array",
            format: "Use only documented keys from the supported-pattern list; inspect current config for dynamic names.",
            operations: CONFIG_CHANGE_OPERATION_NAMES,
        },
    ]
}

/// Formats config-change annotations as compact provider-facing prose.
pub fn config_change_setting_path_annotations_text() -> String {
    config_change_setting_path_annotations()
        .into_iter()
        .map(|annotation| {
            format!(
                "- {}: purpose={}; value_type={}; format={}; operations={}",
                annotation.pattern,
                annotation.purpose,
                annotation.value_type,
                annotation.format,
                annotation.operations.join(", ")
            )
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// Formats config-change annotations as a Markdown table for built-in skills.
pub fn config_change_setting_path_annotations_markdown() -> String {
    let mut rows = vec![
        "| Path pattern | Purpose | Value/type | Format requirements | Operations |".to_string(),
        "| --- | --- | --- | --- | --- |".to_string(),
    ];
    rows.extend(
        config_change_setting_path_annotations()
            .into_iter()
            .map(|annotation| {
                format!(
                    "| `{}` | {} | {} | {} | {} |",
                    annotation.pattern,
                    annotation.purpose,
                    annotation.value_type,
                    annotation.format,
                    annotation.operations.join(", ")
                )
            }),
    );
    rows.join("\n")
}

/// Formats live configuration options as a concise user-facing reference table.
pub fn config_change_option_reference_markdown() -> String {
    let mut rows = vec![
        "| option | purpose | type | available values/settings |".to_string(),
        "| --- | --- | --- | --- |".to_string(),
    ];
    rows.extend(
        config_change_setting_path_annotations()
            .into_iter()
            .map(|annotation| {
                format!(
                    "| `{}` | {} | {} | {} |",
                    annotation.pattern,
                    annotation.purpose,
                    annotation.value_type,
                    annotation.format
                )
            }),
    );
    rows.join("\n")
}

/// Builds provider-facing path guidance for model-authored live config changes.
///
/// The returned text intentionally mirrors the conservative live mutation
/// planner: dotted ASCII paths and scalar targets, with narrowly whitelisted
/// deeper status-pill and MCP capability leaves. Dynamic `<name>` segments are
/// caller-selected identifiers such as a model profile name, provider name,
/// status pill, MCP server, hook, or theme alias.
pub fn config_change_setting_path_description() -> String {
    format!(
        "Dotted live Mezzanine config path. Use only ASCII path segments [A-Za-z0-9_-]. The live mutation planner supports scalar paths up to three segments, whitelisted frames.window.pills.<name>.<key> and frames.pane.pills.<name>.<key> leaves, plus mcp_servers.<name>.external_capability.<key> where key is one of [purpose, usage_instructions, mutates_filesystem_outside_shell, executes_processes_outside_shell, accesses_credentials_outside_shell]; inspect current config with shell_command before changing dynamic names. Supported patterns: version (integer); terminal.<key> where key is one of [{}]; keys.<key> where key is one of [{}]; frames.window.<key> where key is one of [{}]; frames.pane.<key> where key is one of [{}]; theme.active, theme.aliases.<alias>, theme.colors.<slot>; history.<key> where key is one of [{}]; memory.<key> where key is one of [{}]; issues.<key> where key is one of [{}]; agents.<key> where key is one of [{}], plus agents.auto_sizing.<key> where key is one of [{}]; model_profiles.<name>.<key> where key is one of [{}] except provider_options; providers.<name>.<key> where key is one of [{}] except options; subagents.<name>.<key> where key is one of [{}] except shell_env; personalities.<name>.<key> where key is one of [{}]; permissions.<key> where key is one of [{}] except user-only sandbox authority and command rule arrays; mcp_servers.<name>.<key> where key is one of [{}] except env/http_headers/tool_approvals/external_capability; mcp_servers.<name>.external_capability.<key> where key is one of [purpose, usage_instructions, mutates_filesystem_outside_shell, executes_processes_outside_shell, accesses_credentials_outside_shell]; auth.<key> where key is one of [{}]; instructions.<key> where key is one of [{}]; hooks.<name>.<key> where key is one of [{}] except env/match/matches; audit.<key> where key is one of [{}]. Runtime validation still rejects secrets, unsafe shell override paths, unsupported enum values, invalid colors, container targets, user-only sandbox authority, and array-entry mutation paths. Schema annotations: {}",
        TERMINAL_KEYS.join(", "),
        KEY_BINDING_KEYS.join(", "),
        WINDOW_FRAME_KEYS.join(", "),
        PANE_FRAME_KEYS.join(", "),
        HISTORY_KEYS.join(", "),
        MEMORY_KEYS.join(", "),
        ISSUE_KEYS.join(", "),
        AGENT_KEYS.join(", "),
        AGENT_AUTO_SIZING_KEYS.join(", "),
        config_keys_except(MODEL_PROFILE_KEYS, &["provider_options"]),
        config_keys_except(PROVIDER_KEYS, &["options", "models"]),
        config_keys_except(SUBAGENT_PROFILE_KEYS, &["shell_env"]),
        PERSONALITY_PROFILE_KEYS.join(", "),
        config_keys_except(
            PERMISSION_KEYS,
            &[
                "sandbox",
                "env_whitelist",
                "read_scopes",
                "write_scopes",
                "bubblewrap",
                "seatbelt",
                "command_rules",
                "session_command_rules",
                "global_command_rules",
            ],
        ),
        config_keys_except(
            MCP_SERVER_KEYS,
            &[
                "env",
                "http_headers",
                "tool_approvals",
                "external_capability",
            ],
        ),
        AUTH_KEYS.join(", "),
        INSTRUCTION_KEYS.join(", "),
        config_keys_except(HOOK_KEYS, &["env", "match", "matches"]),
        AUDIT_KEYS.join(", "),
        config_change_setting_path_annotations_text(),
    )
}

/// Formats a key list while omitting unsupported nested/container entries.
fn config_keys_except(keys: &[&str], excluded: &[&str]) -> String {
    keys.iter()
        .copied()
        .filter(|key| !excluded.contains(key))
        .collect::<Vec<_>>()
        .join(", ")
}

/// Defines the MCP SERVER KEYS const used by this subsystem.
///
/// Keeping this value documented makes the contract explicit at the module
/// boundary and avoids relying on call-site inference.
pub(super) const MCP_SERVER_KEYS: &[&str] = &[
    "name",
    "command",
    "args",
    "url",
    "env",
    "env_vars",
    "cwd",
    "http_headers",
    "bearer_token_env",
    "enabled_tools",
    "disabled_tools",
    "startup_timeout_sec",
    "startup_timeout_ms",
    "tool_timeout_sec",
    "tool_timeout_ms",
    "enabled",
    "approval",
    "tool_approvals",
    "external_capability",
];

/// Defines the PERMISSION KEYS const used by this subsystem.
///
/// Keeping this value documented makes the contract explicit at the module
/// boundary and avoids relying on call-site inference.
pub(super) const PERMISSION_KEYS: &[&str] = &[
    "approval_policy",
    "preset",
    "sandbox",
    "env_whitelist",
    "read_scopes",
    "write_scopes",
    "bubblewrap",
    "seatbelt",
    "command_rules",
    "session_command_rules",
    "global_command_rules",
    "network_policy",
    "destructive_action_policy",
    "bypass_mode",
];

/// Defines the COMMAND RULE KEYS const used by this subsystem.
///
/// Keeping this value documented makes the contract explicit at the module
/// boundary and avoids relying on call-site inference.
pub(super) const COMMAND_RULE_KEYS: &[&str] = &[
    "id",
    "pattern",
    "decision",
    "scope",
    "match",
    "exact_sha256",
    "shell_classification",
    "argument_policy",
    "executable_policy",
    "justification",
    "examples",
    "match_examples",
    "not_match_examples",
    "effects",
];

/// Defines the typed Bubblewrap configuration keys accepted by the current schema.
pub(super) const BUBBLEWRAP_PERMISSION_KEYS: &[&str] = &[
    "executable",
    "unavailable",
    "network",
    "environment",
    "group_whitelist",
    "git_user_name",
    "git_user_email",
];

/// Defines the typed Seatbelt configuration keys accepted by schema v74.
pub(crate) const SEATBELT_PERMISSION_KEYS: &[&str] = &[
    "executable",
    "unavailable",
    "network",
    "environment",
    "git_user_name",
    "git_user_email",
];

/// Reports whether a permission path controls sandbox confinement or authority.
///
/// These settings remain available to direct user configuration commands, but
/// model-authored `config_change` actions must not mutate them even after an
/// approval because doing so would let the agent redefine its own boundary.
pub(crate) fn config_change_path_is_user_only_sandbox_policy(path: &str) -> bool {
    matches!(
        path,
        "permissions.sandbox"
            | "permissions.env_whitelist"
            | "permissions.read_scopes"
            | "permissions.write_scopes"
            | "permissions.bubblewrap"
            | "permissions.seatbelt"
    ) || path.starts_with("permissions.bubblewrap.")
        || path.starts_with("permissions.seatbelt.")
}

/// Reports whether a configuration path controls host power policy.
///
/// Power inhibition affects the primary user's machine outside the agent's
/// sandbox, so model-authored changes must not enable, weaken, or disable it.
/// Direct user configuration interfaces remain available for this setting.
pub(crate) fn config_change_path_is_user_only_host_power_policy(path: &str) -> bool {
    path == "agents.active_turn_sleep_inhibition"
}

/// Reports whether a configuration path controls a network listener.
///
/// Remote transport policy affects host networking and authenticated access,
/// so model-authored changes must not enable or retarget it.
pub(crate) fn config_change_path_is_user_only_transport_policy(path: &str) -> bool {
    path == "transport" || path.starts_with("transport.")
}

/// Reports whether a configuration path controls persistent-host authority.
///
/// Host lifecycle, recovery, quotas, and durable lease retention are primary
/// user policy. Model-authored changes must not enable the host or alter those
/// resource and authority boundaries.
pub(crate) fn config_change_path_is_user_only_host_policy(path: &str) -> bool {
    path == "host" || path.starts_with("host.")
}

/// Defines backend-neutral command-effect keys accepted by schema v21.
pub(super) const COMMAND_RULE_EFFECT_KEYS: &[&str] = &[
    "completeness",
    "read_scopes",
    "write_scopes",
    "network",
    "credentials",
    "process_control",
];

/// Defines the SESSION KEYS const used by this subsystem.
///
/// Keeping this value documented makes the contract explicit at the module
/// boundary and avoids relying on call-site inference.
pub(super) const SESSION_KEYS: &[&str] = &["default_command"];

/// Defines the RUNTIME KEYS const used by this subsystem.
///
/// Keeping this value documented makes the contract explicit at the module
/// boundary and avoids relying on call-site inference.
pub(super) const RUNTIME_KEYS: &[&str] = &["cpu_count"];

/// Defines persistent-host policy keys introduced by schema v73.
pub(super) const HOST_KEYS: &[&str] = &[
    "enabled",
    "auto_start_local",
    "max_sessions",
    "max_live_sessions",
    "shutdown_timeout_ms",
    "checkpoint_interval_seconds",
    "default_session_policy",
    "leases",
];

/// Defines durable-lease retention and quota keys under `host.leases`.
pub(super) const HOST_LEASE_KEYS: &[&str] = &[
    "default_ttl_seconds",
    "failed_retention_seconds",
    "released_retention_seconds",
    "max_per_remote_client",
];

/// Defines the Iroh transport keys, including the schema-v80 X11 policy table.
pub(super) const IROH_TRANSPORT_KEYS: &[&str] = &[
    "enabled",
    "outbound_enabled",
    "bind_port",
    "identity",
    "address_lookup",
    "address_lookup_domain",
    "relay_mode",
    "relay_urls",
    "direct_connections",
    "port_mapping",
    "proxy_from_env",
    "system_ca_store",
    "invitation_ttl_seconds",
    "max_connections",
    "max_streams_per_connection",
    "setup_timeout_ms",
    "idle_timeout_ms",
    "compression_codecs",
    "compression_min_bytes",
    "compression_zstd_level",
    "x11",
];

/// Defines the schema-v80 X11 forwarding policy keys.
pub(super) const IROH_X11_KEYS: &[&str] = &[
    "enabled",
    "allow_trusted",
    "max_connections_per_route",
    "setup_timeout_ms",
];

/// Defines the TERMINAL KEYS const used by this subsystem.
///
/// Keeping this value documented makes the contract explicit at the module
/// boundary and avoids relying on call-site inference.
pub(super) const TERMINAL_KEYS: &[&str] = &[
    "profile",
    "term",
    "pane_spawn_directory",
    "pane_spawn_view",
    "true_color",
    "mouse",
    "bracketed_paste",
    "clipboard",
    "clipboard_copy_command",
    "clipboard_paste_command",
    "clipboard_read_timeout_ms",
    "clipboard_read_max_bytes",
    "alternate_screen",
    "focus_events",
    "nested_multiplexer",
    "passthrough",
    "emoji_width",
    "zen_mode",
    "zen_focus_label_duration_ms",
    "reduced_motion",
    "streaming_output",
    "enhanced_keyboard_reporting",
    "completion_attention_flashing",
    "resize_debounce_ms",
    "render_rate_limit_fps",
    "shell_output_preview_lines",
    "agent_wrap_column_cap",
    "agent_log_timestamps",
    "agent_log_timestamp_format",
    "cursor_style",
    "cursor_blink",
    "cursor_blink_interval_ms",
];

/// Defines the SHELL KEYS const used by this subsystem.
///
/// Keeping this value documented makes the contract explicit at the module
/// boundary and avoids relying on call-site inference.
pub(super) const SHELL_KEYS: &[&str] = &["path", "executable", "command"];

/// Defines the structured external-editor configuration keys.
pub(super) const EXTERNAL_EDITOR_KEYS: &[&str] = &["command", "fallback"];

/// Defines the KEY BINDING KEYS const used by this subsystem.
///
/// Keeping this value documented makes the contract explicit at the module
/// boundary and avoids relying on call-site inference.
pub(super) const KEY_BINDING_KEYS: &[&str] = &[
    "escape",
    "edit_prompt",
    "split_vertical",
    "split_horizontal",
    "new_window",
    "new_group",
    "agent_shell",
    "focus_up",
    "focus_down",
    "focus_left",
    "focus_right",
    "focus_previous_window",
    "focus_next_window",
    "focus_previous_group",
    "focus_next_group",
    "command_bindings",
];

/// Defines the active key-preset selector keys.
pub(super) const KEY_PRESET_KEYS: &[&str] = &["active"];

/// Defines the LAYOUT KEYS const used by this subsystem.
///
/// Keeping this value documented makes the contract explicit at the module
/// boundary and avoids relying on call-site inference.
pub(super) const LAYOUT_KEYS: &[&str] = &[];

/// Defines the WINDOW FRAME KEYS const used by this subsystem.
///
/// Keeping this value documented makes the contract explicit at the module
/// boundary and avoids relying on call-site inference.
pub(super) const WINDOW_FRAME_KEYS: &[&str] = &[
    "enabled",
    "position",
    "template",
    "right_status",
    "pills",
    "style",
    "visible_fields",
];

/// Defines the PANE FRAME KEYS const used by this subsystem.
///
/// Keeping this value documented makes the contract explicit at the module
/// boundary and avoids relying on call-site inference.
pub(super) const PANE_FRAME_KEYS: &[&str] = &[
    "enabled",
    "position",
    "template",
    "status_preset",
    "left_status",
    "right_status",
    "overflow",
    "title_min_width",
    "pills",
    "style",
    "visible_fields",
];

/// Defines the THEME KEYS const used by this subsystem.
///
/// Keeping this value documented makes the contract explicit at the module
/// boundary and avoids relying on call-site inference.
pub(super) const THEME_KEYS: &[&str] = &["active", "aliases", "colors"];

/// Defines the HISTORY KEYS const used by this subsystem.
///
/// Keeping this value documented makes the contract explicit at the module
/// boundary and avoids relying on call-site inference.
pub(super) const HISTORY_KEYS: &[&str] = &[
    "lines",
    "rotate_lines",
    "saved_sessions_limit",
    "saved_sessions_retention_days",
    "persist",
];

/// Defines the MEMORY KEYS const used by this subsystem.
///
/// Keeping this value documented makes the contract explicit at the module
/// boundary and avoids relying on call-site inference.
pub(super) const MEMORY_KEYS: &[&str] = &[
    "enabled",
    "max_records",
    "max_bytes",
    "fts_enabled",
    "archive_before_prune",
    "default_ttl_days",
];

/// Defines the ISSUE KEYS const used by this subsystem.
///
/// Keeping this value documented makes the contract explicit at the module
/// boundary and avoids relying on call-site inference.
pub(super) const ISSUE_KEYS: &[&str] = &["enabled", "database_path"];

/// Defines the AGENT KEYS const used by this subsystem.
///
/// Keeping this value documented makes the contract explicit at the module
/// boundary and avoids relying on call-site inference.
pub(super) const AGENT_KEYS: &[&str] = &[
    "default_provider",
    "default_model_profile",
    "active_turn_sleep_inhibition",
    "shell_only",
    "enabled_actions",
    "shell_mode",
    "compaction_mode",
    "compaction_raw_retention_percent",
    "routing",
    "action_failure_retry_limit",
    "maap_repair_attempt_limit",
    "provider_error_retry_limit",
    "provider_error_retry_unlimited",
    "turn_timeout_ms",
    "native_shell_timeout_ms",
    "loop_limit",
    "peer_message_loop_limit",
    "peer_message_log_mode",
    "session_title_policy",
    "session_title_model_profile",
    "custom_system_prompt",
    "default_personality",
    "always_exposed_mcp_servers",
    "auto_sizing",
    "subagent_placement",
    "max_concurrent_agents",
    "max_queued_turns",
    "max_queued_bytes",
    "max_root_subagents",
    "max_subagents_per_subagent",
    "max_subagent_panes_per_window",
    "subagent_wait_policy",
    "name_mode",
    "max_depth",
];

/// Defines the AGENT AUTO SIZING KEYS const used by this subsystem.
///
/// Keeping this value documented makes the contract explicit at the module
/// boundary and avoids relying on call-site inference.
pub(super) const AGENT_AUTO_SIZING_KEYS: &[&str] = &[
    "root_routing_policy",
    "router_model_profile",
    "small_model_profile",
    "medium_model_profile",
    "large_model_profile",
    "allowed_reasoning_efforts",
    "fallback_policy",
];

/// Defines the PROVIDER KEYS const used by this subsystem.
///
/// Keeping this value documented makes the contract explicit at the module
/// boundary and avoids relying on call-site inference.
pub(super) const PROVIDER_KEYS: &[&str] = &[
    "kind",
    "api",
    "auth_profile",
    "base_url",
    "models",
    "default_model",
    "options",
    "unknown_model_policy",
];

/// Supported fields in one reusable provider-scoped model metadata record.
pub(super) const PROVIDER_MODEL_KEYS: &[&str] = &[
    "id",
    "display_name",
    "aliases",
    "context_window_tokens",
    "max_input_tokens",
    "max_output_tokens",
    "reasoning_levels",
    "capabilities",
    "provider_options",
];

/// Defines the MODEL PROFILE KEYS const used by this subsystem.
///
/// Keeping this value documented makes the contract explicit at the module
/// boundary and avoids relying on call-site inference.
pub(super) const MODEL_PROFILE_KEYS: &[&str] = &[
    "provider",
    "model",
    "reasoning_profile",
    "reasoning_effort",
    "latency_preference",
    "multimodal_required",
    "multimodal",
    "context_window_tokens",
    "context_limit_tokens",
    "max_input_tokens",
    "max_output_tokens",
    "reasoning_levels",
    "capabilities",
    "provider_options",
    "safety_tier",
    "privacy_tier",
    "residency",
    "approval_policy",
    "fallback_profiles",
];

/// Defines the MODEL PRESET KEYS const used by this subsystem.
///
/// Keeping this value documented makes the contract explicit at the module
/// boundary and avoids relying on call-site inference.
pub(super) const MODEL_PRESET_KEYS: &[&str] = &[
    "default_model_profile",
    "auto_sizing_router_model_profile",
    "auto_sizing_small_model_profile",
    "auto_sizing_medium_model_profile",
    "auto_sizing_large_model_profile",
    "allowed_reasoning_efforts",
];

/// Defines the SUBAGENT PROFILE KEYS const used by this subsystem.
///
/// Keeping this value documented makes the contract explicit at the module
/// boundary and avoids relying on call-site inference.
pub(super) const SUBAGENT_PROFILE_KEYS: &[&str] = &[
    "name",
    "description",
    "terminal",
    "allowed_actions",
    "developer_instructions",
    "developer_prompt",
    "model_profile",
    "model_profile_override",
    "permission_preset",
    "permission_override",
    "mcp_servers",
    "shell_env",
    "default_cooperation_mode",
    "default_mode",
    "default_read_scopes",
    "default_write_scopes",
];

/// Defines the PERSONALITY PROFILE KEYS const used by this subsystem.
///
/// Keeping this value documented makes the contract explicit at the module
/// boundary and avoids relying on call-site inference.
pub(super) const PERSONALITY_PROFILE_KEYS: &[&str] = &[
    "name",
    "system_prompt",
    "instructions",
    "response_style",
    "style",
    "model_profile",
    "planning_enabled",
    "planning",
    "routing_enabled",
    "routing",
];

/// Defines the MESSAGE PROTOCOL KEYS const used by this subsystem.
///
/// Keeping this value documented makes the contract explicit at the module
/// boundary and avoids relying on call-site inference.
pub(super) const MESSAGE_PROTOCOL_KEYS: &[&str] = &[];

/// Defines the CONTROL KEYS const used by this subsystem.
///
/// Keeping this value documented makes the contract explicit at the module
/// boundary and avoids relying on call-site inference.
pub(super) const CONTROL_KEYS: &[&str] = &[];

/// Defines the AUTH KEYS const used by this subsystem.
///
/// Keeping this value documented makes the contract explicit at the module
/// boundary and avoids relying on call-site inference.
pub(super) const AUTH_KEYS: &[&str] = &["provider_refresh_leeway_seconds"];

/// Defines the INSTRUCTION KEYS const used by this subsystem.
///
/// Keeping this value documented makes the contract explicit at the module
/// boundary and avoids relying on call-site inference.
pub(super) const INSTRUCTION_KEYS: &[&str] = &[
    "global_files",
    "project_filenames",
    "max_bytes",
    "include_hidden_directories",
    "on_truncation",
];

/// Defines the SNAPSHOT KEYS const used by this subsystem.
///
/// Keeping this value documented makes the contract explicit at the module
/// boundary and avoids relying on call-site inference.
pub(super) const SNAPSHOT_KEYS: &[&str] = &[];

/// Defines the AUDIT KEYS const used by this subsystem.
///
/// Keeping this value documented makes the contract explicit at the module
/// boundary and avoids relying on call-site inference.
pub(super) const AUDIT_KEYS: &[&str] = &[
    "enabled",
    "path",
    "format",
    "retention_days",
    "hash_chain",
    "required",
];

/// Defines the HOOK KEYS const used by this subsystem.
///
/// Keeping this value documented makes the contract explicit at the module
/// boundary and avoids relying on call-site inference.
pub(super) const HOOK_KEYS: &[&str] = &[
    "event",
    "events",
    "program",
    "command",
    "args",
    "shell",
    "kind",
    "enabled",
    "required",
    "agent_hook",
    "timeout_ms",
    "timeout_sec",
    "on_failure",
    "match",
    "matches",
    "env",
    "working_directory",
    "cwd",
    "inject_instructions",
    "mutates_policy",
    "alters_action",
];
