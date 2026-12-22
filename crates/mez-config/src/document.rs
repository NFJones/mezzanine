//! Pure document pipeline: text validation and validated mutation planning.
//!
//! These functions read and rewrite configuration documents only. Trusted
//! discovery, private writing, materialization and reload/rollback stay with
//! the product, which supplies the one policy fact a document cannot know:
//! whether a session-title policy name is supported.

use crate::extract::{
    contains_secret_material, extract_config_values, extract_json_paths, extract_toml_paths,
    extract_yaml_paths, validate_command_rule_effects, validate_command_rule_examples,
    validate_known_schema_path, validate_mcp_server_path, validate_permission_value,
    validate_permissions_path,
};
use crate::mutation::{
    mutate_json_text, mutate_toml_text, mutate_yaml_text, parse_mutation_path,
    reject_container_target, reject_unsupported_mutation_path,
};
use crate::parsers::parse_config_json_value;
use crate::schema::BASELINE_TOP_LEVEL_KEYS;
use crate::validation_values::{
    is_approval_policy_value_path, is_model_profile_approval_policy_path,
    project_overlay_path_changes_execution_authority, validate_config_syntax,
    validate_positive_usize_value, validate_theme_value,
};
use crate::validators::{
    validate_agent_enabled_actions_config, validate_agent_timeout_config,
    validate_env_whitelist_config, validate_external_editor_config, validate_frame_value,
    validate_group_whitelist_config, validate_host_config, validate_iroh_transport_config,
    validate_model_profile_reasoning_config, validate_pane_status_config,
    validate_provider_models_config, validate_provider_retry_config,
    validate_session_title_model_profile_config, validate_subagent_allowed_actions_config,
    validate_terminal_value,
};
use crate::{
    CURRENT_CONFIG_SCHEMA_VERSION, ConfigBatchMutationPlan, ConfigDiagnostic, ConfigFormat,
    ConfigMutation, ConfigMutationOperation, ConfigMutationPlan, ConfigMutationValue, ConfigScope,
    ConfigValidation, MezConfigError as MezError, Result, parse_config_schema_version,
};

/// Maximum UTF-8 byte length of a decoded hook identifier.
pub const MAX_HOOK_ID_BYTES: usize = 256;

/// Validates the exact identifier, without truncating or normalizing it.
pub fn hook_id_error(id: &str) -> Option<String> {
    if id.is_empty() {
        Some("hook id must not be empty".to_string())
    } else if id.len() > MAX_HOOK_ID_BYTES {
        Some(format!(
            "hook id exceeds {MAX_HOOK_ID_BYTES} UTF-8 bytes; shorten the hook table key"
        ))
    } else {
        None
    }
}

/// Formats diagnostics as one `path: message; ...` line for embedded errors.
pub fn format_diagnostics(diagnostics: &[ConfigDiagnostic]) -> String {
    diagnostics
        .iter()
        .map(|diagnostic| format!("{}: {}", diagnostic.path, diagnostic.message))
        .collect::<Vec<_>>()
        .join("; ")
}

/// Build a validated text update for a conservative set or unset operation.
///
/// The planner handles TOML, YAML, and JSON text using a deliberately narrow
/// subset: scalar sets and scalar or container unsets of up to three segments.
/// It rejects container sets, command rule arrays, secret-bearing paths caught
/// by validation, and any proposed result that fails schema validation.
pub fn plan_config_mutation(
    format: ConfigFormat,
    text: &str,
    scope: ConfigScope,
    mutation: ConfigMutation,
    session_title_policy_is_valid: fn(&str) -> bool,
) -> Result<ConfigMutationPlan> {
    let segments = parse_mutation_path(&mutation.path)?;
    reject_unsupported_mutation_path(&segments)?;
    reject_container_target(format, text, &segments, &mutation.operation)?;

    let mut mutated = match format {
        ConfigFormat::Toml => mutate_toml_text(text, &segments, &mutation.operation)?,
        ConfigFormat::Yaml => mutate_yaml_text(text, &segments, &mutation.operation)?,
        ConfigFormat::Json => mutate_json_text(text, &segments, &mutation.operation)?,
    };
    if scope == ConfigScope::ProjectOverlay {
        mutated = materialize_project_overlay_schema_version(format, &mutated)?;
    }
    let validation = validate_config_text(format, &mutated, scope, session_title_policy_is_valid);
    if !validation.valid {
        return Err(MezError::config(format!(
            "configuration mutation rejected; proposed config is invalid: {}",
            format_diagnostics(&validation.diagnostics)
        )));
    }

    let changed = mutated != text;
    Ok(ConfigMutationPlan {
        format,
        scope,
        path: mutation.path,
        operation: mutation.operation,
        text: mutated,
        validation,
        changed,
        reload_required: changed,
    })
}

/// Builds one validated final document from an ordered mutation batch.
///
/// Every mutation is structurally checked and applied in memory, but schema
/// validation runs only after the complete batch has been composed. Callers
/// can therefore change related fields atomically without exposing invalid
/// intermediate documents to persistence.
pub fn plan_config_mutations(
    format: ConfigFormat,
    text: &str,
    scope: ConfigScope,
    mutations: Vec<ConfigMutation>,
    session_title_policy_is_valid: fn(&str) -> bool,
) -> Result<ConfigBatchMutationPlan> {
    let mut mutated = text.to_string();
    let mut mutation_changed = Vec::with_capacity(mutations.len());
    for mutation in &mutations {
        let segments = parse_mutation_path(&mutation.path)?;
        reject_unsupported_mutation_path(&segments)?;
        reject_container_target(format, &mutated, &segments, &mutation.operation)?;
        let next = match format {
            ConfigFormat::Toml => mutate_toml_text(&mutated, &segments, &mutation.operation)?,
            ConfigFormat::Yaml => mutate_yaml_text(&mutated, &segments, &mutation.operation)?,
            ConfigFormat::Json => mutate_json_text(&mutated, &segments, &mutation.operation)?,
        };
        mutation_changed.push(next != mutated);
        mutated = next;
    }
    if scope == ConfigScope::ProjectOverlay {
        mutated = materialize_project_overlay_schema_version(format, &mutated)?;
    }
    let validation = validate_config_text(format, &mutated, scope, session_title_policy_is_valid);
    if !validation.valid {
        return Err(MezError::config(format!(
            "configuration mutation batch rejected; proposed config is invalid: {}",
            format_diagnostics(&validation.diagnostics)
        )));
    }
    let changed = mutated != text;
    Ok(ConfigBatchMutationPlan {
        format,
        scope,
        mutations,
        mutation_changed,
        text: mutated,
        validation,
        changed,
        reload_required: changed,
    })
}

/// Ensures project-overlay writes declare the current schema version.
///
/// Direct validation still rejects missing or stale overlay versions, but
/// runtime-owned persistence paths can safely materialize the current version
/// when creating or extending a project overlay document.
pub fn materialize_project_overlay_schema_version(
    format: ConfigFormat,
    text: &str,
) -> Result<String> {
    let values = extract_config_values(format, text);
    let raw_schema_version = values.get("version").map(String::as_str);
    let parsed_schema_version =
        raw_schema_version.and_then(|value| parse_config_schema_version(Some(value)).ok());
    if parsed_schema_version == Some(CURRENT_CONFIG_SCHEMA_VERSION) {
        return Ok(text.to_string());
    }
    if raw_schema_version.is_some()
        && !matches!(parsed_schema_version, Some(version) if version < CURRENT_CONFIG_SCHEMA_VERSION)
    {
        return Ok(text.to_string());
    }
    let current_version = i64::try_from(CURRENT_CONFIG_SCHEMA_VERSION)
        .map_err(|_| MezError::config("current config schema version is too large"))?;
    match format {
        ConfigFormat::Toml => {
            let mut document = text
                .parse::<toml_edit::DocumentMut>()
                .map_err(|error| MezError::config(format!("invalid TOML config: {error}")))?;
            if raw_schema_version.is_some() {
                document
                    .as_table_mut()
                    .insert("version", toml_edit::value(current_version));
                Ok(document.to_string())
            } else if text.trim().is_empty() {
                Ok(format!("version = {CURRENT_CONFIG_SCHEMA_VERSION}\n"))
            } else if text.ends_with('\n') {
                Ok(format!("version = {CURRENT_CONFIG_SCHEMA_VERSION}\n{text}"))
            } else {
                Ok(format!(
                    "version = {CURRENT_CONFIG_SCHEMA_VERSION}\n{text}\n"
                ))
            }
        }
        ConfigFormat::Yaml => {
            if raw_schema_version.is_some() {
                mutate_yaml_text(
                    text,
                    &["version".to_string()],
                    &ConfigMutationOperation::Set(ConfigMutationValue::Integer(current_version)),
                )
            } else if text.trim().is_empty() {
                Ok(format!("version: {CURRENT_CONFIG_SCHEMA_VERSION}\n"))
            } else if text.ends_with('\n') {
                Ok(format!("version: {CURRENT_CONFIG_SCHEMA_VERSION}\n{text}"))
            } else {
                Ok(format!(
                    "version: {CURRENT_CONFIG_SCHEMA_VERSION}\n{text}\n"
                ))
            }
        }
        ConfigFormat::Json => {
            let mut root: serde_json::Value = serde_json::from_str(text).map_err(|error| {
                MezError::config(format!("JSON configuration parse failed: {error}"))
            })?;
            let Some(object) = root.as_object_mut() else {
                return Err(MezError::config(
                    "JSON project overlay configuration requires an object root",
                ));
            };
            object.insert(
                "version".to_string(),
                serde_json::Value::Number(CURRENT_CONFIG_SCHEMA_VERSION.into()),
            );
            serde_json::to_string_pretty(&root)
                .map(|rendered| format!("{rendered}\n"))
                .map_err(|error| {
                    MezError::config(format!("JSON configuration render failed: {error}"))
                })
        }
    }
}

/// Runs the validate config text operation for this subsystem.
///
/// The function keeps parsing, state changes, and error propagation in
/// the owning module so callers receive typed results instead of relying
/// on duplicated control-flow logic.
pub fn validate_config_text(
    format: ConfigFormat,
    text: &str,
    scope: ConfigScope,
    session_title_policy_is_valid: fn(&str) -> bool,
) -> ConfigValidation {
    validate_config_text_with_document(format, text, scope, session_title_policy_is_valid).0
}

/// Validates a layer and retains its normalized document for runtime merging.
/// Syntax and semantic diagnostics keep the same precedence as text validation.
pub fn validate_config_text_with_document(
    format: ConfigFormat,
    text: &str,
    scope: ConfigScope,
    session_title_policy_is_valid: fn(&str) -> bool,
) -> (ConfigValidation, Option<Result<serde_json::Value>>) {
    let mut diagnostics = validate_config_syntax(format, text);
    if !diagnostics.is_empty() {
        diagnostics.sort_by(|left, right| left.path.cmp(&right.path));
        diagnostics.dedup();
        return (ConfigValidation::from_diagnostics(diagnostics), None);
    }

    let paths = match format {
        ConfigFormat::Toml => extract_toml_paths(text),
        ConfigFormat::Yaml => extract_yaml_paths(text),
        ConfigFormat::Json => extract_json_paths(text),
    };
    let values = extract_config_values(format, text);
    // Syntax was checked above. Share one normalized document across semantic
    // validators; raw text remains available for format-native path diagnostics.
    let document = parse_config_json_value(format, text);
    // A native YAML mapping can contain keys that the JSON representation
    // cannot express. Do not skip search validation in that case.
    if document.is_err()
        && format == ConfigFormat::Yaml
        && let Ok(serde_norway::Value::Mapping(mapping)) = serde_norway::from_str(text)
        && mapping.keys().any(|key| {
            key.as_str()
                .is_some_and(|key| key == "search" || key.starts_with("search."))
        })
    {
        diagnostics.push(ConfigDiagnostic {
            path: "search".to_string(),
            message: "cannot validate search settings: YAML mapping must be representable as a configuration object".to_string(),
        });
    }
    if let Ok(root) = document.as_ref() {
        if let Some(object) = root.as_object() {
            for key in object.keys() {
                if key.starts_with("search.") {
                    diagnostics.push(ConfigDiagnostic {
                        path: "search".to_string(),
                        message: "search settings must be nested under the search object"
                            .to_string(),
                    });
                } else if key == "search" && scope != ConfigScope::Primary {
                    diagnostics.push(ConfigDiagnostic {
                        path: "search".to_string(),
                        message: "primary_user_only_search: search settings belong in the primary user configuration".to_string(),
                    });
                }
            }
        }
        if let Some(hooks) = root.get("hooks").and_then(serde_json::Value::as_object) {
            diagnostics.extend(hooks.keys().filter_map(|id| {
                hook_id_error(id).map(|message| ConfigDiagnostic {
                    path: "hooks".to_string(),
                    message,
                })
            }));
        }
        diagnostics.extend(validate_agent_timeout_config(root));
        diagnostics.extend(validate_provider_retry_config(root));
        diagnostics.extend(validate_host_config(root));
        diagnostics.extend(validate_iroh_transport_config(root));
        diagnostics.extend(validate_external_editor_config(root));
        diagnostics.extend(validate_provider_models_config(root));
        diagnostics.extend(validate_model_profile_reasoning_config(root));
        diagnostics.extend(validate_session_title_model_profile_config(root));
        diagnostics.extend(validate_group_whitelist_config(root));
        diagnostics.extend(validate_env_whitelist_config(root));
        diagnostics.extend(validate_agent_enabled_actions_config(root));
        diagnostics.extend(validate_subagent_allowed_actions_config(root));
        diagnostics.extend(validate_pane_status_config(root));
        diagnostics.extend(crate::skills::validate_skills_config(root));
        if scope == ConfigScope::Primary
            && let Err(error) = crate::search::SearchRegistry::from_document(root)
        {
            diagnostics.push(ConfigDiagnostic {
                path: "search".to_string(),
                message: error.to_string(),
            });
        }

        if let Some(value) = root.pointer("/terminal/agent_log_timestamp_format") {
            let error = match value.as_str() {
                Some(source) => mez_settings::validate_log_timestamp_format(source),
                None => Some("format must be a string".to_string()),
            };
            if let Some(message) = error {
                diagnostics.push(ConfigDiagnostic {
                    path: "terminal.agent_log_timestamp_format".to_string(),
                    message,
                });
            }
        }

        if let Some(value) = root.pointer("/terminal/zen_focus_label_duration_ms")
            && value.as_u64().is_none_or(|duration| duration > 60000)
        {
            diagnostics.push(ConfigDiagnostic {
                path: "terminal.zen_focus_label_duration_ms".to_string(),
                message:
                    "terminal.zen_focus_label_duration_ms must be an integer from 0 through 60000"
                        .to_string(),
            });
        }
        if let Some(value) = root.pointer("/agents/name_mode")
            && !matches!(
                value.as_str(),
                Some("machine" | "alien" | "human" | "literal")
            )
        {
            diagnostics.push(ConfigDiagnostic {
                path: "agents.name_mode".to_string(),
                message: "agents.name_mode must be machine, alien, human, or literal".to_string(),
            });
        }
    }

    for (backend, display_name) in [("bubblewrap", "Bubblewrap"), ("seatbelt", "Seatbelt")] {
        let git_user_name = values.get(&format!("permissions.{backend}.git_user_name"));
        let git_user_email = values.get(&format!("permissions.{backend}.git_user_email"));
        if git_user_name.is_some() != git_user_email.is_some() {
            diagnostics.push(ConfigDiagnostic {
                path: format!("permissions.{backend}"),
                message: format!(
                    "{display_name} git_user_name and git_user_email must be configured together"
                ),
            });
        }
    }

    let raw_schema_version = values.get("version").map(String::as_str);
    match parse_config_schema_version(raw_schema_version) {
        Ok(version)
            if scope == ConfigScope::ProjectOverlay
                && (raw_schema_version.is_none() || version != CURRENT_CONFIG_SCHEMA_VERSION) =>
        {
            diagnostics.push(ConfigDiagnostic {
                path: "version".to_string(),
                message: format!(
                    "project overlay configuration must declare current schema version {CURRENT_CONFIG_SCHEMA_VERSION}"
                ),
            });
        }
        Ok(version) if version <= CURRENT_CONFIG_SCHEMA_VERSION => {}
        Ok(version) => diagnostics.push(ConfigDiagnostic {
            path: "version".to_string(),
            message: format!(
                "configuration schema version {version} is newer than this mez binary supports ({CURRENT_CONFIG_SCHEMA_VERSION})"
            ),
        }),
        Err(_) => diagnostics.push(ConfigDiagnostic {
            path: "version".to_string(),
            message: "configuration schema version must be a positive integer".to_string(),
        }),
    }

    for path in &paths {
        if let Some(top_level) = path.split('.').next()
            && !BASELINE_TOP_LEVEL_KEYS.contains(&top_level)
        {
            diagnostics.push(ConfigDiagnostic {
                path: top_level.to_string(),
                message: "unknown top-level configuration key".to_string(),
            });
        }

        if path == "session.default_command" {
            diagnostics.push(ConfigDiagnostic {
                path: path.clone(),
                message: "session.default_command is not supported; provide explicit pane commands"
                    .to_string(),
            });
        }

        if let Some(message) = validate_known_schema_path(path) {
            diagnostics.push(ConfigDiagnostic {
                path: path.clone(),
                message,
            });
        }

        if matches!(
            path.as_str(),
            "shell.path" | "shell.executable" | "shell.command"
        ) {
            diagnostics.push(ConfigDiagnostic {
                path: path.clone(),
                message: "configuration must not override the resolved shell path".to_string(),
            });
        }

        if contains_secret_material(path, scope) {
            diagnostics.push(ConfigDiagnostic {
                path: path.clone(),
                message: "configuration must not contain authentication secret material"
                    .to_string(),
            });
        }

        if scope == ConfigScope::ProjectOverlay
            && project_overlay_path_changes_execution_authority(path)
        {
            diagnostics.push(ConfigDiagnostic {
                path: path.clone(),
                message: "primary_user_only_execution_authority: project overlays must not change sandbox or execution-authority settings".to_string(),
            });
        }

        if let Some(message) = validate_mcp_server_path(path) {
            diagnostics.push(ConfigDiagnostic {
                path: path.clone(),
                message,
            });
        }

        if let Some(message) = validate_permissions_path(path) {
            diagnostics.push(ConfigDiagnostic {
                path: path.clone(),
                message,
            });
        }
    }

    for (path, value) in values {
        if path == "runtime.cpu_count"
            || path == "history.lines"
            || path == "history.rotate_lines"
            || path == "history.saved_sessions_limit"
            || path == "history.saved_sessions_retention_days"
            || path == "agents.max_concurrent_agents"
            || path == "agents.max_queued_turns"
            || path == "agents.max_queued_bytes"
            || path == "agents.max_root_subagents"
            || path == "agents.max_subagents_per_subagent"
            || path == "agents.max_subagent_panes_per_window"
            || path == "agents.max_depth"
            || path == "agents.action_failure_retry_limit"
            || path == "agents.turn_timeout_ms"
            || path == "agents.loop_limit"
            || path == "agents.peer_message_loop_limit"
            || path == "instructions.max_bytes"
        {
            if let Some(message) = validate_positive_usize_value(&value, &path) {
                diagnostics.push(ConfigDiagnostic { path, message });
            }
        } else if path == "agents.native_shell_timeout_ms" {
            match value.parse::<u64>() {
                Ok(timeout_ms)
                    if (1..=mez_agent::MAX_NATIVE_SHELL_TIMEOUT_MS).contains(&timeout_ms) => {}
                _ => diagnostics.push(ConfigDiagnostic {
                    path,
                    message: "agents.native_shell_timeout_ms must be an integer from 1 to 86400000"
                        .to_string(),
                }),
            }
        } else if path == "agents.compaction_mode" {
            if !matches!(value.as_str(), "summary" | "raw_tail") {
                diagnostics.push(ConfigDiagnostic {
                    path,
                    message: "agents.compaction_mode must be summary or raw_tail".to_string(),
                });
            }
        } else if path == "agents.compaction_raw_retention_percent" {
            match value.parse::<usize>() {
                Ok(percent) if (1..=100).contains(&percent) => {}
                _ => diagnostics.push(ConfigDiagnostic {
                    path,
                    message:
                        "agents.compaction_raw_retention_percent must be an integer from 1 to 100"
                            .to_string(),
                }),
            }
        } else if path == "issues.enabled" && !matches!(value.as_str(), "true" | "false") {
            diagnostics.push(ConfigDiagnostic {
                path,
                message: "issues.enabled must be true or false".to_string(),
            });
        } else if let Some(message) = validate_terminal_value(&path, &value) {
            diagnostics.push(ConfigDiagnostic { path, message });
        } else if let Some(message) = validate_frame_value(&path, &value) {
            diagnostics.push(ConfigDiagnostic { path, message });
        } else if let Some(message) = validate_theme_value(&path, &value) {
            diagnostics.push(ConfigDiagnostic { path, message });
        } else if is_approval_policy_value_path(&path) {
            if value == "host-access"
                && (scope == ConfigScope::ProjectOverlay
                    || is_model_profile_approval_policy_path(&path))
            {
                diagnostics.push(ConfigDiagnostic {
                    path,
                    message: "user_only_host_access: host-access is allowed only as the primary user approval policy"
                        .to_string(),
                });
            } else if !matches!(
                value.as_str(),
                "ask" | "auto-allow" | "full-access" | "host-access"
            ) {
                diagnostics.push(ConfigDiagnostic {
                    path,
                    message: "unsupported approval policy; use ask, auto-allow, full-access, or host-access"
                        .to_string(),
                });
            }
        } else if path == "agents.active_turn_sleep_inhibition"
            && !matches!(value.as_str(), "disabled" | "system" | "system-and-display")
        {
            diagnostics.push(ConfigDiagnostic {
                path,
                message: "agents.active_turn_sleep_inhibition must be disabled, system, or system-and-display".to_string(),
            });
        } else if path == "agents.shell_mode" && !matches!(value.as_str(), "pane" | "native") {
            diagnostics.push(ConfigDiagnostic {
                path,
                message: "agents.shell_mode must be pane or native".to_string(),
            });
        } else if path == "agents.session_title_policy"
            && !(session_title_policy_is_valid)(value.as_str())
        {
            diagnostics.push(ConfigDiagnostic {
                path,
                message: "agents.session_title_policy must be generated, objective, last_prompt, or first_prompt"
                    .to_string(),
            });
        } else if path == "agents.peer_message_log_mode"
            && !matches!(value.as_str(), "normal" | "verbose")
        {
            diagnostics.push(ConfigDiagnostic {
                path,
                message: "agents.peer_message_log_mode must be normal or verbose".to_string(),
            });
        } else if path == "agents.subagent_wait_policy"
            && !matches!(
                value.as_str(),
                "join" | "join-and-wait" | "wait" | "detach" | "fire-and-forget"
            )
        {
            diagnostics.push(ConfigDiagnostic {
                path,
                message: "unsupported subagent wait policy; use join or detach".to_string(),
            });
        } else if path == "agents.name_mode"
            && !matches!(value.as_str(), "machine" | "alien" | "human" | "literal")
        {
            diagnostics.push(ConfigDiagnostic {
                path,
                message: "agents.name_mode must be machine, alien, human, or literal".to_string(),
            });
        } else if path == "agents.auto_sizing.fallback_policy" && value != "use-default-profile" {
            diagnostics.push(ConfigDiagnostic {
                path,
                message: "unsupported auto sizing fallback policy; use use-default-profile"
                    .to_string(),
            });
        } else if path == "agents.auto_sizing.root_routing_policy"
            && !matches!(value.as_str(), "subagent" | "in-place")
        {
            diagnostics.push(ConfigDiagnostic {
                path,
                message: "unsupported root routing policy; use subagent or in-place".to_string(),
            });
        } else if path.ends_with(".context_window_tokens")
            || path.ends_with(".context_limit_tokens")
            || path.ends_with(".max_input_tokens")
            || path.ends_with(".max_output_tokens")
        {
            if let Some(message) = validate_positive_usize_value(&value, &path) {
                diagnostics.push(ConfigDiagnostic { path, message });
            }
        } else if path == "permissions.preset" && !matches!(value.as_str(), "read-only" | "auto") {
            diagnostics.push(ConfigDiagnostic {
                path,
                message:
                    "unsupported permission preset; use read-only, auto, or explicit bypass mode"
                        .to_string(),
            });
        } else if path == "permissions.bypass_mode" && value == "true" {
            diagnostics.push(ConfigDiagnostic {
                path,
                message: "permissions.bypass_mode cannot be enabled from configuration; use explicit approval bypass activation".to_string(),
            });
        } else if let Some(message) = validate_permission_value(&path, &value) {
            diagnostics.push(ConfigDiagnostic { path, message });
        }
    }
    diagnostics.extend(validate_command_rule_examples(format, text));
    diagnostics.extend(validate_command_rule_effects(format, text));

    diagnostics.sort_by(|left, right| left.path.cmp(&right.path));
    diagnostics.dedup();
    (
        ConfigValidation::from_diagnostics(diagnostics),
        Some(document),
    )
}
