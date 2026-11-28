//! Config Validation implementation.
//!
//! This module owns the config validation boundary for Mezzanine. It keeps related
//! state transitions and helper routines localized so neighboring modules
//! interact through typed APIs instead of duplicating subsystem details.

#[cfg(test)]
use super::write_private_config_file_async;
use super::{
    BASELINE_TOP_LEVEL_KEYS, BTreeMap, CURRENT_CONFIG_SCHEMA_VERSION, ConfigBatchMutationPlan,
    ConfigDiagnostic, ConfigFormat, ConfigLayer, ConfigMutation, ConfigMutationOperation,
    ConfigMutationPlan, ConfigMutationValue, ConfigScope, ConfigValidation, ConfigValue,
    EffectiveConfig, MezError, Path, Result, contains_secret_material, extract_config_values,
    extract_json_paths, extract_toml_paths, extract_yaml_paths, format_diagnostics, fs,
    mutate_json_text, mutate_toml_text, mutate_yaml_text, parse_config_json_value,
    parse_config_schema_version, parse_mutation_path, reject_container_target,
    reject_unsupported_mutation_path, validate_command_rule_effects,
    validate_command_rule_examples, validate_known_schema_path, validate_mcp_server_path,
    validate_permission_value, validate_permissions_path, write_private_config_file,
};
use mez_mux::theme::{
    DEFAULT_UI_THEME_NAME, builtin_ui_theme_definition, parse_hex_color, valid_color_alias_name,
};

// Config file and text validation entry points.

/// Runs the validate config file operation for this subsystem.
///
/// The function keeps parsing, state changes, and error propagation in
/// the owning module so callers receive typed results instead of relying
/// on duplicated control-flow logic.
pub fn validate_config_file(path: &Path, scope: ConfigScope) -> Result<ConfigValidation> {
    let format = ConfigFormat::from_path(path)?;
    let text = fs::read_to_string(path)?;
    let mut validation = validate_config_text(format, &text, scope);
    for diagnostic in &mut validation.diagnostics {
        if diagnostic.path == "$" {
            diagnostic.path = path.display().to_string();
        }
    }
    Ok(validation)
}

/// Inspects an original primary document against the current schema, read-only.
/// Unlike migration-compatible text validation, recovery must diagnose missing
/// or legacy versions rather than accepting documents that need migration.
/// Syntax diagnostics retain precedence; format and file I/O errors propagate.
pub(crate) fn validate_current_config_file(path: &Path) -> Result<ConfigValidation> {
    let format = ConfigFormat::from_path(path)?;
    let text = fs::read_to_string(path)?;
    let (validation, document) =
        validate_config_text_with_document(format, &text, ConfigScope::Primary);
    let mut diagnostics = validation.diagnostics;
    if matches!(document, Some(Ok(_))) {
        let values = extract_config_values(format, &text);
        if let Ok(version) = parse_config_schema_version(values.get("version").map(String::as_str))
            && version < CURRENT_CONFIG_SCHEMA_VERSION
        {
            diagnostics.push(ConfigDiagnostic {
                path: "version".to_string(),
                message: format!(
                    "configuration must declare current schema version {CURRENT_CONFIG_SCHEMA_VERSION}; original document requires migration (legacy version {version})"
                ),
            });
        }
    }
    for diagnostic in &mut diagnostics {
        if diagnostic.path == "$" {
            diagnostic.path = path.display().to_string();
        }
    }
    diagnostics.sort_by(|left, right| left.path.cmp(&right.path));
    diagnostics.dedup();
    Ok(ConfigValidation::from_diagnostics(diagnostics))
}

/// Validate a config file read through Tokio filesystem APIs.
#[cfg(test)]
pub async fn validate_config_file_async(
    path: &Path,
    scope: ConfigScope,
) -> Result<ConfigValidation> {
    let format = ConfigFormat::from_path(path)?;
    let text = tokio::fs::read_to_string(path).await?;
    let mut validation = validate_config_text(format, &text, scope);
    for diagnostic in &mut validation.diagnostics {
        if diagnostic.path == "$" {
            diagnostic.path = path.display().to_string();
        }
    }
    Ok(validation)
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
    let validation = validate_config_text(format, &mutated, scope);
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
    let validation = validate_config_text(format, &mutated, scope);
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

/// Apply a validated config mutation to a file while preserving private config
/// file posture.
pub fn persist_config_mutation(
    path: &Path,
    scope: ConfigScope,
    mutation: ConfigMutation,
) -> Result<ConfigMutationPlan> {
    let format = ConfigFormat::from_path(path)?;
    let text = fs::read_to_string(path)?;
    let plan = plan_config_mutation(format, &text, scope, mutation)?;
    if plan.changed {
        write_private_config_file(path, &plan.text)?;
    }
    Ok(plan)
}

/// Persist already-mutated configuration text after validating the complete
/// replacement document against the selected config scope.
///
/// This is used by callers that need to batch several conservative scalar
/// mutations into one atomic private-file write. The function preserves the
/// same private config file posture as individual mutation persistence and
/// rejects invalid replacement text before touching disk.
pub fn persist_config_text(path: &Path, scope: ConfigScope, text: &str) -> Result<()> {
    let format = ConfigFormat::from_path(path)?;
    let text = if scope == ConfigScope::ProjectOverlay {
        materialize_project_overlay_schema_version(format, text)?
    } else {
        text.to_string()
    };
    let validation = validate_config_text(format, &text, scope);
    if !validation.valid {
        return Err(MezError::config(format!(
            "configuration write rejected; proposed config is invalid: {}",
            format_diagnostics(&validation.diagnostics)
        )));
    }
    write_private_config_file(path, &text)
}

/// Apply a validated config mutation using Tokio filesystem APIs.
#[cfg(test)]
pub async fn persist_config_mutation_async(
    path: &Path,
    scope: ConfigScope,
    mutation: ConfigMutation,
) -> Result<ConfigMutationPlan> {
    let format = ConfigFormat::from_path(path)?;
    let text = tokio::fs::read_to_string(path).await?;
    let plan = plan_config_mutation(format, &text, scope, mutation)?;
    if plan.changed {
        write_private_config_file_async(path, &plan.text).await?;
    }
    Ok(plan)
}

/// Ensures project-overlay writes declare the current schema version.
///
/// Direct validation still rejects missing or stale overlay versions, but
/// runtime-owned persistence paths can safely materialize the current version
/// when creating or extending a project overlay document.
fn materialize_project_overlay_schema_version(format: ConfigFormat, text: &str) -> Result<String> {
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
) -> ConfigValidation {
    validate_config_text_with_document(format, text, scope).0
}

/// Validates a layer and retains its normalized document for runtime merging.
/// Syntax and semantic diagnostics keep the same precedence as text validation.
pub(crate) fn validate_config_text_with_document(
    format: ConfigFormat,
    text: &str,
    scope: ConfigScope,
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
    if let Ok(root) = document.as_ref() {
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
        diagnostics.extend(super::skills::validate_skills_config(root));

        if let Some(value) = root.pointer("/terminal/agent_log_timestamp_format") {
            let error = match value.as_str() {
                Some(source) => mez_core::presentation::LogTimestampFormat::compile(source).err(),
                None => Some("format must be a string"),
            };
            if let Some(message) = error {
                diagnostics.push(ConfigDiagnostic {
                    path: "terminal.agent_log_timestamp_format".to_string(),
                    message: message.to_string(),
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
            && crate::session_title::SessionTitlePolicy::parse(value.as_str()).is_none()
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

/// Validates typed pane-status rails and named built-in definitions as one
/// atomic runtime configuration value.
fn validate_pane_status_config(root: &serde_json::Value) -> Vec<ConfigDiagnostic> {
    crate::runtime::runtime_pane_status_config_from_config(root)
        .err()
        .map(|error| {
            vec![ConfigDiagnostic {
                path: "frames.pane".to_string(),
                message: error.message().to_string(),
            }]
        })
        .unwrap_or_default()
}

/// Validates the static provider action allowlist and rejects controller-only actions.
fn validate_agent_enabled_actions_config(root: &serde_json::Value) -> Vec<ConfigDiagnostic> {
    let Some(value) = root
        .get("agents")
        .and_then(serde_json::Value::as_object)
        .and_then(|agents| agents.get("enabled_actions"))
    else {
        return Vec::new();
    };
    let Some(values) = value.as_array() else {
        return vec![ConfigDiagnostic {
            path: "agents.enabled_actions".to_string(),
            message: "agents.enabled_actions must be a non-empty string array".to_string(),
        }];
    };
    if values.is_empty() {
        return vec![ConfigDiagnostic {
            path: "agents.enabled_actions".to_string(),
            message: "agents.enabled_actions must contain at least one action".to_string(),
        }];
    }
    let (_, issues) = super::action_lists::classify_action_list(
        values.iter().map(serde_json::Value::as_str),
        true,
    );
    issues
        .into_iter()
        .map(|issue| {
            use super::action_lists::ActionListIssue;
            let message = match issue {
                ActionListIssue::NonString => {
                    "agents.enabled_actions must contain only action names".to_string()
                }
                ActionListIssue::Unknown(name) => {
                    format!("agents.enabled_actions contains unknown action `{name}`")
                }
                ActionListIssue::ControllerOnly(name) => {
                    format!("agents.enabled_actions cannot enable controller-only action `{name}`")
                }
                ActionListIssue::Duplicate(name) => {
                    format!("agents.enabled_actions contains duplicate action `{name}`")
                }
            };
            ConfigDiagnostic {
                path: "agents.enabled_actions".to_string(),
                message,
            }
        })
        .collect()
}

/// Validates optional per-profile child action restrictions before runtime
/// profile materialization. A profile restriction may only narrow the normal
/// provider-visible action catalog and must retain at least one action.
fn validate_subagent_allowed_actions_config(root: &serde_json::Value) -> Vec<ConfigDiagnostic> {
    let Some(profiles) = root.get("subagents").and_then(serde_json::Value::as_object) else {
        return Vec::new();
    };
    let mut diagnostics = Vec::new();
    for (profile_id, profile) in profiles {
        let Some(value) = profile
            .as_object()
            .and_then(|profile| profile.get("allowed_actions"))
        else {
            continue;
        };
        let path = format!("subagents.{profile_id}.allowed_actions");
        let Some(values) = value.as_array() else {
            diagnostics.push(ConfigDiagnostic {
                path,
                message: "subagent allowed_actions must be a non-empty string array".to_string(),
            });
            continue;
        };
        if values.is_empty() {
            diagnostics.push(ConfigDiagnostic {
                path,
                message: "subagent allowed_actions must contain at least one action".to_string(),
            });
            continue;
        }
        let (_, issues) = super::action_lists::classify_action_list(
            values.iter().map(serde_json::Value::as_str),
            true,
        );
        for issue in issues {
            use super::action_lists::ActionListIssue;
            let message = match issue {
                ActionListIssue::NonString => {
                    "subagent allowed_actions must contain only action names".to_string()
                }
                ActionListIssue::Unknown(name) => {
                    format!("subagent allowed_actions contains unknown action `{name}`")
                }
                ActionListIssue::ControllerOnly(name) => format!(
                    "subagent allowed_actions cannot enable controller-only action `{name}`"
                ),
                ActionListIssue::Duplicate(name) => {
                    format!("subagent allowed_actions contains duplicate action `{name}`")
                }
            };
            diagnostics.push(ConfigDiagnostic {
                path: path.clone(),
                message,
            });
        }
    }
    diagnostics
}

/// Validates structured external-editor argv candidates without interpreting
/// any value as shell syntax.
fn validate_external_editor_config(root: &serde_json::Value) -> Vec<ConfigDiagnostic> {
    let Some(editor) = root
        .get("external_editor")
        .and_then(serde_json::Value::as_object)
    else {
        return Vec::new();
    };
    let mut diagnostics = Vec::new();
    let fallback_count = editor
        .get("fallback")
        .and_then(serde_json::Value::as_array)
        .map_or(0, Vec::len);
    if fallback_count.saturating_add(1) > crate::runtime::EXTERNAL_EDITOR_MAX_CANDIDATES {
        diagnostics.push(ConfigDiagnostic {
            path: "external_editor.fallback".to_string(),
            message: format!(
                "external_editor supports at most {} command and fallback candidates",
                crate::runtime::EXTERNAL_EDITOR_MAX_CANDIDATES
            ),
        });
    }
    if let Some(command) = editor.get("command") {
        validate_external_editor_argv(command, "external_editor.command", &mut diagnostics);
    }
    if let Some(fallback) = editor.get("fallback") {
        let Some(candidates) = fallback.as_array() else {
            diagnostics.push(ConfigDiagnostic {
                path: "external_editor.fallback".to_string(),
                message: "external_editor.fallback must be an array of argv string arrays"
                    .to_string(),
            });
            return diagnostics;
        };
        for (index, candidate) in candidates.iter().enumerate() {
            validate_external_editor_argv(
                candidate,
                &format!("external_editor.fallback[{index}]"),
                &mut diagnostics,
            );
        }
    }
    diagnostics
}

/// Validates one editor candidate as a non-empty argv array with at most one
/// supported draft placeholder.
fn validate_external_editor_argv(
    value: &serde_json::Value,
    path: &str,
    diagnostics: &mut Vec<ConfigDiagnostic>,
) {
    let Some(argv) = value.as_array().filter(|argv| !argv.is_empty()) else {
        diagnostics.push(ConfigDiagnostic {
            path: path.to_string(),
            message: format!("{path} must be a non-empty argv string array"),
        });
        return;
    };
    let Some(arguments) = argv
        .iter()
        .map(serde_json::Value::as_str)
        .collect::<Option<Vec<_>>>()
    else {
        diagnostics.push(ConfigDiagnostic {
            path: path.to_string(),
            message: format!("{path} must be a non-empty argv string array"),
        });
        return;
    };
    if arguments[0].trim().is_empty() {
        diagnostics.push(ConfigDiagnostic {
            path: path.to_string(),
            message: format!("{path} executable must not be empty"),
        });
    }
    if arguments
        .iter()
        .any(|argument| crate::runtime::external_editor_argument_contains_ascii_control(argument))
    {
        diagnostics.push(ConfigDiagnostic {
            path: path.to_string(),
            message: format!("{path} arguments must not contain ASCII control bytes"),
        });
    }
    let placeholder_count = arguments
        .iter()
        .map(|argument| argument.matches("{file}").count())
        .sum::<usize>();
    if placeholder_count > 1 {
        diagnostics.push(ConfigDiagnostic {
            path: path.to_string(),
            message: format!("{path} must contain at most one {{file}} placeholder"),
        });
    }
    if arguments.iter().any(|argument| {
        let without_file = argument.replace("{file}", "");
        without_file.contains('{') || without_file.contains('}')
    }) {
        diagnostics.push(ConfigDiagnostic {
            path: path.to_string(),
            message: format!("{path} contains unsupported interpolation"),
        });
    }
}

/// Validates schema-v77 reusable provider-model metadata with value types and
/// provider-local identity relationships intact.
fn validate_provider_models_config(root: &serde_json::Value) -> Vec<ConfigDiagnostic> {
    let schema_version = root
        .get("version")
        .and_then(serde_json::Value::as_u64)
        .unwrap_or(1);
    let Some(providers) = root.get("providers").and_then(serde_json::Value::as_object) else {
        return Vec::new();
    };
    let mut diagnostics = Vec::new();
    for (provider_id, provider) in providers {
        let Some(provider) = provider.as_object() else {
            continue;
        };
        if provider.get("unknown_model_policy").is_some_and(|value| {
            value
                .as_str()
                .is_none_or(|policy| !matches!(policy, "conservative" | "api-default"))
        }) {
            diagnostics.push(ConfigDiagnostic {
                path: format!("providers.{provider_id}.unknown_model_policy"),
                message: "provider unknown_model_policy must be conservative or api-default"
                    .to_string(),
            });
        }
        let Some(models_value) = provider.get("models") else {
            continue;
        };
        let models_path = format!("providers.{provider_id}.models");
        if models_value.is_array() {
            if schema_version >= 77 {
                diagnostics.push(ConfigDiagnostic {
                    path: models_path,
                    message: "provider models must be a table of model records".to_string(),
                });
            }
            continue;
        }
        let Some(models) = models_value.as_object() else {
            diagnostics.push(ConfigDiagnostic {
                path: models_path,
                message: "provider models must be a table of model records".to_string(),
            });
            continue;
        };

        let mut identities = std::collections::BTreeMap::<String, String>::new();
        for (entry_id, model_value) in models {
            let entry_path = format!("providers.{provider_id}.models.{entry_id}");
            let Some(model) = model_value.as_object() else {
                diagnostics.push(ConfigDiagnostic {
                    path: entry_path,
                    message: "provider model record must be a table".to_string(),
                });
                continue;
            };
            let id_path = format!("{entry_path}.id");
            let model_id = model.get("id").and_then(serde_json::Value::as_str);
            match model_id {
                Some(model_id) if valid_provider_model_text(model_id) => {
                    if identities
                        .insert(model_id.trim().to_string(), id_path.clone())
                        .is_some()
                    {
                        diagnostics.push(ConfigDiagnostic {
                            path: id_path.clone(),
                            message: "provider model id collides with another id or alias"
                                .to_string(),
                        });
                    }
                }
                _ => diagnostics.push(ConfigDiagnostic {
                    path: id_path.clone(),
                    message: "provider model id must be non-empty printable text".to_string(),
                }),
            }

            if model.get("display_name").is_some_and(|value| {
                value
                    .as_str()
                    .is_none_or(|name| !valid_provider_model_text(name))
            }) {
                diagnostics.push(ConfigDiagnostic {
                    path: format!("{entry_path}.display_name"),
                    message: "provider model display_name must be non-empty printable text"
                        .to_string(),
                });
            }

            for key in ["aliases", "reasoning_levels", "capabilities"] {
                if let Some(values) = model.get(key) {
                    validate_provider_model_string_list(
                        values,
                        &format!("{entry_path}.{key}"),
                        &mut diagnostics,
                    );
                }
            }

            if let Some(levels) = model
                .get("reasoning_levels")
                .and_then(serde_json::Value::as_array)
                && let Some(vocabulary) = provider_reasoning_level_vocabulary(provider_id, provider)
            {
                let provider_kind = provider
                    .get("kind")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or(provider_id);
                let openai_responses = provider_kind == "openai"
                    && mez_agent::resolve_provider_api(
                        provider_kind,
                        provider.get("api").and_then(serde_json::Value::as_str),
                    )
                    .is_ok_and(|api| api == mez_agent::ProviderApiCompatibility::OpenAiResponses);
                let gpt6_model = matches!(
                    model_id.map(str::trim),
                    Some("gpt-6-astra" | "gpt-6-sol" | "gpt-6-luna")
                ) && openai_responses;
                for level in levels.iter().filter_map(serde_json::Value::as_str) {
                    let supported = vocabulary.contains(&level)
                        || (vocabulary.contains(&"max") && level == "xhigh")
                        || (gpt6_model && matches!(level, "none" | "max"));
                    if !supported {
                        diagnostics.push(ConfigDiagnostic {
                            path: format!("{entry_path}.reasoning_levels"),
                            message: format!(
                                "provider model reasoning level `{level}` is not supported by this provider"
                            ),
                        });
                    }
                }
            }

            if let Some(tags) = model
                .get("capabilities")
                .and_then(serde_json::Value::as_array)
            {
                for tag in tags.iter().filter_map(serde_json::Value::as_str) {
                    if !is_supported_capability_tag(tag) {
                        diagnostics.push(ConfigDiagnostic {
                            path: format!("{entry_path}.capabilities"),
                            message: format!(
                                "provider model capability tag `{tag}` is not recognized"
                            ),
                        });
                    }
                }
                let cache_generations = tags
                    .iter()
                    .filter_map(serde_json::Value::as_str)
                    .filter(|tag| {
                        matches!(
                            tag.trim(),
                            "openai_prompt_cache_gpt45"
                                | "openai_prompt_cache_earlier"
                                | "openai_prompt_cache_gpt55"
                                | "openai_prompt_cache_gpt56"
                        )
                    })
                    .count();
                if cache_generations > 1 {
                    diagnostics.push(ConfigDiagnostic {
                        path: format!("{entry_path}.capabilities"),
                        message:
                            "provider model may declare at most one OpenAI prompt-cache generation"
                                .to_string(),
                    });
                }
                let explicit_cache_mode = tags
                    .iter()
                    .filter_map(serde_json::Value::as_str)
                    .any(|tag| tag.trim() == "openai_prompt_cache_explicit");
                let incompatible_explicit_generation = tags
                    .iter()
                    .filter_map(serde_json::Value::as_str)
                    .any(|tag| {
                        matches!(
                            tag.trim(),
                            "openai_prompt_cache_gpt45"
                                | "openai_prompt_cache_earlier"
                                | "openai_prompt_cache_gpt55"
                        )
                    });
                if explicit_cache_mode && incompatible_explicit_generation {
                    diagnostics.push(ConfigDiagnostic {
                        path: format!("{entry_path}.capabilities"),
                        message:
                            "OpenAI explicit prompt-cache mode requires GPT-5.6-or-newer generation metadata"
                                .to_string(),
                    });
                }
                let gpt56_generation = tags
                    .iter()
                    .filter_map(serde_json::Value::as_str)
                    .any(|tag| tag.trim() == "openai_prompt_cache_gpt56");
                if explicit_cache_mode && !gpt56_generation {
                    diagnostics.push(ConfigDiagnostic {
                        path: format!("{entry_path}.capabilities"),
                        message:
                            "OpenAI explicit prompt-cache mode requires GPT-5.6-or-newer generation metadata"
                                .to_string(),
                    });
                }
            }

            if let Some(aliases) = model.get("aliases").and_then(serde_json::Value::as_array) {
                for alias in aliases.iter().filter_map(serde_json::Value::as_str) {
                    if !valid_provider_model_text(alias) {
                        continue;
                    }
                    let alias = alias.trim().to_string();
                    if identities
                        .insert(alias, format!("{entry_path}.aliases"))
                        .is_some()
                    {
                        diagnostics.push(ConfigDiagnostic {
                            path: format!("{entry_path}.aliases"),
                            message: "provider model alias collides with another id or alias"
                                .to_string(),
                        });
                    }
                }
            }

            for key in [
                "context_window_tokens",
                "max_input_tokens",
                "max_output_tokens",
            ] {
                if let Some(value) = model.get(key) {
                    let path = format!("{entry_path}.{key}");
                    match value
                        .as_u64()
                        .filter(|value| *value > 0)
                        .and_then(|value| usize::try_from(value).ok())
                    {
                        Some(_) => {}
                        None => diagnostics.push(ConfigDiagnostic {
                            path,
                            message: "provider model token limit must be a positive integer"
                                .to_string(),
                        }),
                    }
                }
            }
            if let Some(options) = model.get("provider_options") {
                let options_path = format!("{entry_path}.provider_options");
                match options.as_object() {
                    Some(options) => {
                        for (key, value) in options {
                            if provider_model_option_key_is_secret(key) {
                                diagnostics.push(ConfigDiagnostic {
                                    path: format!("{options_path}.{key}"),
                                    message: "provider model options must not contain credential material"
                                        .to_string(),
                                });
                            } else if !value.is_string() {
                                diagnostics.push(ConfigDiagnostic {
                                    path: format!("{options_path}.{key}"),
                                    message: "provider model options must be strings".to_string(),
                                });
                            }
                        }
                    }
                    None => diagnostics.push(ConfigDiagnostic {
                        path: options_path,
                        message: "provider model provider_options must be a table".to_string(),
                    }),
                }
            }
        }
    }
    diagnostics
}

/// Returns the per-provider reasoning-level vocabulary for configured model
/// records, keyed by provider kind and resolved API compatibility.
///
/// Unknown or permissive adapters return `None` so their level lists stay
/// unconstrained.
fn provider_reasoning_level_vocabulary(
    provider_id: &str,
    provider: &serde_json::Map<String, serde_json::Value>,
) -> Option<&'static [&'static str]> {
    let kind = provider
        .get("kind")
        .and_then(serde_json::Value::as_str)
        .unwrap_or(provider_id);
    let api = mez_agent::resolve_provider_api(
        kind,
        provider.get("api").and_then(serde_json::Value::as_str),
    )
    .ok()?;
    match (kind, api) {
        ("deepseek", mez_agent::ProviderApiCompatibility::DeepSeekChatCompletions) => {
            Some(&["low", "high", "max"])
        }
        ("openai", mez_agent::ProviderApiCompatibility::OpenAiResponses) => {
            Some(&["low", "medium", "high", "xhigh"])
        }
        ("anthropic", mez_agent::ProviderApiCompatibility::AnthropicMessages) => {
            Some(&["low", "medium", "high", "xhigh", "max"])
        }
        _ => None,
    }
}

/// Reports whether a configured capability tag is part of the
/// provider-neutral functional vocabulary or a tolerated informational tag.
fn is_supported_capability_tag(tag: &str) -> bool {
    matches!(
        tag.trim(),
        "native_thinking"
            | "function_tools"
            | "function_calling"
            | "tool_use"
            | "tools"
            | "forced_tool_choice"
            | "streaming"
            | "max_output_tokens"
            | "max_output_token_control"
            | "openai_prompt_cache_gpt45"
            | "openai_prompt_cache_earlier"
            | "openai_prompt_cache_gpt55"
            | "openai_prompt_cache_gpt56"
            | "openai_prompt_cache_explicit"
            | "vision"
    )
}

/// Rejects a session-title model-profile override that names no profile.
///
/// The optional override exists so title generation can run on a cheaper
/// model. An unknown profile name is a configuration error rather than a
/// silent fallback to the conversation profile, because silently ignoring the
/// override would spend the profile the operator explicitly redirected.
fn validate_session_title_model_profile_config(root: &serde_json::Value) -> Vec<ConfigDiagnostic> {
    let Some(profile_name) = root
        .pointer("/agents/session_title_model_profile")
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
    else {
        return Vec::new();
    };
    if root
        .get("model_profiles")
        .and_then(serde_json::Value::as_object)
        .is_some_and(|profiles| profiles.contains_key(profile_name))
    {
        return Vec::new();
    }
    vec![ConfigDiagnostic {
        path: "agents.session_title_model_profile".to_string(),
        message: format!(
            "agents.session_title_model_profile `{profile_name}` is not configured in model_profiles"
        ),
    }]
}

/// DeepSeek profiles with a reasoning selection and no declared metadata are
/// flagged because conservative unknown-model policy would reject them at
/// materialization.
fn validate_model_profile_reasoning_config(root: &serde_json::Value) -> Vec<ConfigDiagnostic> {
    let Some(providers) = root.get("providers").and_then(serde_json::Value::as_object) else {
        return Vec::new();
    };
    let Some(profiles) = root
        .get("model_profiles")
        .and_then(serde_json::Value::as_object)
    else {
        return Vec::new();
    };
    let mut diagnostics = Vec::new();
    for (profile_name, profile) in profiles {
        let Some(profile) = profile.as_object() else {
            continue;
        };
        let Some(reasoning) = profile
            .get("reasoning_profile")
            .and_then(serde_json::Value::as_str)
            .or_else(|| {
                profile
                    .get("reasoning_effort")
                    .and_then(serde_json::Value::as_str)
            })
        else {
            continue;
        };
        let Some(provider_id) = profile.get("provider").and_then(serde_json::Value::as_str) else {
            continue;
        };
        let Some(model_name) = profile.get("model").and_then(serde_json::Value::as_str) else {
            continue;
        };
        let path = format!("model_profiles.{profile_name}.reasoning_profile");
        let profile_levels = profile
            .get("reasoning_levels")
            .and_then(serde_json::Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(serde_json::Value::as_str)
                    .map(str::to_string)
                    .collect::<Vec<_>>()
            });
        let provider = providers
            .get(provider_id)
            .and_then(serde_json::Value::as_object);
        let record_levels = provider
            .and_then(|provider| provider.get("models"))
            .and_then(serde_json::Value::as_object)
            .and_then(|models| {
                models.values().find_map(|value| {
                    let record = value.as_object()?;
                    let id = record.get("id")?.as_str()?;
                    let aliases = record
                        .get("aliases")
                        .and_then(serde_json::Value::as_array)
                        .map(|items| {
                            items
                                .iter()
                                .filter_map(serde_json::Value::as_str)
                                .collect::<Vec<_>>()
                        })
                        .unwrap_or_default();
                    if id != model_name && !aliases.contains(&model_name) {
                        return None;
                    }
                    Some(
                        record
                            .get("reasoning_levels")
                            .and_then(serde_json::Value::as_array)
                            .map(|items| {
                                items
                                    .iter()
                                    .filter_map(serde_json::Value::as_str)
                                    .map(str::to_string)
                                    .collect::<Vec<_>>()
                            }),
                    )
                })
            })
            .flatten();
        let levels = profile_levels.or(record_levels);
        if let Some(levels) = levels {
            let supported = levels.iter().any(|level| {
                level == reasoning
                    || (level == "max" && reasoning == "xhigh")
                    || (level == "xhigh" && reasoning == "max")
            });
            if !supported {
                diagnostics.push(ConfigDiagnostic {
                    path,
                    message: format!(
                        "model profile reasoning effort `{reasoning}` is not supported by model `{model_name}`"
                    ),
                });
            }
        } else if provider.is_some_and(|provider| {
            provider.get("kind").and_then(serde_json::Value::as_str) == Some("deepseek")
                && provider
                    .get("unknown_model_policy")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("conservative")
                    != "api-default"
        }) {
            diagnostics.push(ConfigDiagnostic {
                path,
                message: format!(
                    "model profile reasoning effort `{reasoning}` requires explicit reasoning_levels metadata for model `{model_name}`"
                ),
            });
        }
    }
    diagnostics
}

/// Reports whether a model-level option key appears to contain a credential.
fn provider_model_option_key_is_secret(key: &str) -> bool {
    let key = key.to_ascii_lowercase();
    matches!(
        key.as_str(),
        "token" | "api_key" | "secret" | "password" | "access_token" | "refresh_token"
    ) || key.contains("authorization")
        || key.contains("credential")
        || key.ends_with("_token")
        || key.ends_with("_secret")
        || key.ends_with("_password")
}

/// Reports whether one configured model identity/list value is safe text.
fn valid_provider_model_text(value: &str) -> bool {
    !value.trim().is_empty() && !value.chars().any(char::is_control)
}

/// Validates one optional replacement list while preserving explicit emptiness.
fn validate_provider_model_string_list(
    value: &serde_json::Value,
    path: &str,
    diagnostics: &mut Vec<ConfigDiagnostic>,
) {
    let Some(values) = value.as_array() else {
        diagnostics.push(ConfigDiagnostic {
            path: path.to_string(),
            message: "provider model metadata must be a string array".to_string(),
        });
        return;
    };
    let mut seen = std::collections::BTreeSet::new();
    for value in values {
        let Some(value) = value
            .as_str()
            .filter(|value| valid_provider_model_text(value))
        else {
            diagnostics.push(ConfigDiagnostic {
                path: path.to_string(),
                message: "provider model metadata must contain non-empty strings".to_string(),
            });
            continue;
        };
        if !seen.insert(value.trim()) {
            diagnostics.push(ConfigDiagnostic {
                path: path.to_string(),
                message: "provider model metadata must not contain duplicates".to_string(),
            });
        }
    }
}

/// Validates schema-v73 persistent-host policy with structured value types.
fn validate_host_config(root: &serde_json::Value) -> Vec<ConfigDiagnostic> {
    let Some(host) = root.get("host").and_then(serde_json::Value::as_object) else {
        return Vec::new();
    };
    let mut diagnostics = Vec::new();
    for key in ["enabled", "auto_start_local"] {
        if host.get(key).is_some_and(|value| !value.is_boolean()) {
            diagnostics.push(ConfigDiagnostic {
                path: format!("host.{key}"),
                message: "host flag must be true or false".to_string(),
            });
        }
    }
    for key in [
        "max_sessions",
        "max_live_sessions",
        "shutdown_timeout_ms",
        "checkpoint_interval_seconds",
    ] {
        if host
            .get(key)
            .is_some_and(|value| value.as_u64().is_none_or(|value| value == 0))
        {
            diagnostics.push(ConfigDiagnostic {
                path: format!("host.{key}"),
                message: "host limit must be a positive integer".to_string(),
            });
        }
    }
    if host
        .get("default_session_policy")
        .is_some_and(|value| !matches!(value.as_str(), Some("most_recent_attachable" | "none")))
    {
        diagnostics.push(ConfigDiagnostic {
            path: "host.default_session_policy".to_string(),
            message: "host default session policy must be most_recent_attachable or none"
                .to_string(),
        });
    }
    if let Some(leases) = host.get("leases").and_then(serde_json::Value::as_object) {
        for key in [
            "default_ttl_seconds",
            "failed_retention_seconds",
            "released_retention_seconds",
        ] {
            if leases
                .get(key)
                .is_some_and(|value| value.as_u64().is_none())
            {
                diagnostics.push(ConfigDiagnostic {
                    path: format!("host.leases.{key}"),
                    message: "host lease duration must be a non-negative integer".to_string(),
                });
            }
        }
        if leases
            .get("max_per_remote_client")
            .is_some_and(|value| value.as_u64().is_none_or(|value| value == 0))
        {
            diagnostics.push(ConfigDiagnostic {
                path: "host.leases.max_per_remote_client".to_string(),
                message: "host lease limit must be a positive integer".to_string(),
            });
        }
    } else if host.get("leases").is_some() {
        diagnostics.push(ConfigDiagnostic {
            path: "host.leases".to_string(),
            message: "host leases must be a table".to_string(),
        });
    }
    diagnostics
}

/// Validates schema-v73 Iroh transport policy with structured value types.
fn validate_iroh_transport_config(root: &serde_json::Value) -> Vec<ConfigDiagnostic> {
    let Some(iroh) = root
        .get("transport")
        .and_then(serde_json::Value::as_object)
        .and_then(|transport| transport.get("iroh"))
        .and_then(serde_json::Value::as_object)
    else {
        return Vec::new();
    };
    let mut diagnostics = Vec::new();
    let mut reject = |path: &str, message: &str| {
        diagnostics.push(ConfigDiagnostic {
            path: path.to_string(),
            message: message.to_string(),
        });
    };

    for key in [
        "enabled",
        "outbound_enabled",
        "direct_connections",
        "port_mapping",
        "proxy_from_env",
        "system_ca_store",
    ] {
        if iroh.get(key).is_some_and(|value| !value.is_boolean()) {
            reject(
                &format!("transport.iroh.{key}"),
                "Iroh transport flag must be true or false",
            );
        }
    }
    let x11 = match iroh.get("x11") {
        None => None,
        Some(value) => match value.as_object() {
            Some(x11) => Some(x11),
            None => {
                reject("transport.iroh.x11", "transport.iroh.x11 must be a table");
                None
            }
        },
    };
    if let Some(x11) = x11 {
        for key in ["enabled", "allow_trusted"] {
            if x11.get(key).is_some_and(|value| !value.is_boolean()) {
                reject(
                    &format!("transport.iroh.x11.{key}"),
                    "X11 forwarding flag must be true or false",
                );
            }
        }
        for (key, minimum, maximum) in [
            ("max_connections_per_route", 1, 1_024),
            ("setup_timeout_ms", 100, 120_000),
        ] {
            if let Some(value) = x11.get(key) {
                match value.as_u64() {
                    Some(value) if (minimum..=maximum).contains(&value) => {}
                    _ => reject(
                        &format!("transport.iroh.x11.{key}"),
                        &format!(
                            "transport.iroh.x11.{key} must be an integer from {minimum} to {maximum}"
                        ),
                    ),
                }
            }
        }
    }
    if iroh
        .get("identity")
        .is_some_and(|value| !matches!(value.as_str(), Some("per_session" | "host")))
    {
        reject(
            "transport.iroh.identity",
            "transport.iroh.identity must be per_session or host",
        );
    }
    let address_lookup = iroh
        .get("address_lookup")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("disabled");
    if !matches!(
        address_lookup,
        "disabled" | "n0_dns" | "custom_dns" | "local"
    ) {
        reject(
            "transport.iroh.address_lookup",
            "unsupported Iroh address lookup policy",
        );
    }
    let lookup_domain = iroh
        .get("address_lookup_domain")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("");
    if iroh
        .get("address_lookup_domain")
        .is_some_and(|value| !value.is_string())
    {
        reject(
            "transport.iroh.address_lookup_domain",
            "Iroh lookup domain must be a string",
        );
    } else if address_lookup == "custom_dns"
        && (lookup_domain.is_empty()
            || !lookup_domain
                .chars()
                .all(|character| !character.is_control() && !character.is_whitespace()))
    {
        reject(
            "transport.iroh.address_lookup_domain",
            "custom DNS lookup requires a printable domain",
        );
    } else if address_lookup != "custom_dns" && !lookup_domain.is_empty() {
        reject(
            "transport.iroh.address_lookup_domain",
            "lookup domain is valid only with custom_dns",
        );
    }

    let relay_mode = iroh
        .get("relay_mode")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("disabled");
    if !matches!(relay_mode, "disabled" | "public" | "custom") {
        reject("transport.iroh.relay_mode", "unsupported Iroh relay mode");
    }
    let mut relay_urls = Vec::new();
    if let Some(value) = iroh.get("relay_urls") {
        if let Some(urls) = value.as_array() {
            for url in urls {
                match url.as_str() {
                    Some(url) => relay_urls.push(url),
                    None => reject(
                        "transport.iroh.relay_urls",
                        "relay_urls must contain only strings",
                    ),
                }
            }
        } else {
            reject(
                "transport.iroh.relay_urls",
                "relay_urls must be a string array",
            );
        }
    }
    if relay_urls.len() > 8 {
        reject(
            "transport.iroh.relay_urls",
            "relay_urls must contain at most eight URLs",
        );
    }
    if relay_urls.iter().any(|url| {
        !url.starts_with("https://")
            || url.len() <= "https://".len()
            || url.chars().any(char::is_control)
    }) {
        reject(
            "transport.iroh.relay_urls",
            "custom relay URLs must be printable HTTPS URLs",
        );
    }
    if relay_mode == "custom" && relay_urls.is_empty() {
        reject(
            "transport.iroh.relay_urls",
            "custom relay mode requires at least one relay URL",
        );
    } else if relay_mode != "custom" && !relay_urls.is_empty() {
        reject(
            "transport.iroh.relay_urls",
            "relay URLs are valid only with custom relay mode",
        );
    }
    if iroh
        .get("direct_connections")
        .and_then(serde_json::Value::as_bool)
        == Some(false)
        && relay_mode == "disabled"
    {
        reject(
            "transport.iroh.direct_connections",
            "disabling direct connections requires a relay mode",
        );
    }

    for (key, minimum, maximum) in [
        ("bind_port", 0, 65_535),
        ("invitation_ttl_seconds", 30, 86_400),
        ("max_connections", 1, 1_024),
        ("max_streams_per_connection", 1, 1),
        ("setup_timeout_ms", 100, 120_000),
        ("idle_timeout_ms", 1_000, 86_400_000),
    ] {
        if let Some(value) = iroh.get(key) {
            match value.as_u64() {
                Some(value) if (minimum..=maximum).contains(&value) => {}
                _ => reject(
                    &format!("transport.iroh.{key}"),
                    &format!("transport.iroh.{key} must be an integer from {minimum} to {maximum}"),
                ),
            }
        }
    }
    if let Some(value) = iroh.get("compression_codecs") {
        match value.as_array() {
            Some(codecs) if (1..=5).contains(&codecs.len()) => {
                let mut names = std::collections::BTreeSet::new();
                for codec in codecs {
                    match codec.as_str() {
                        Some(name)
                            if matches!(
                                name,
                                "zstd-stream" | "lz4-stream" | "zstd" | "lz4" | "none"
                            ) =>
                        {
                            if !names.insert(name) {
                                reject(
                                    "transport.iroh.compression_codecs",
                                    "compression_codecs must not contain duplicates",
                                );
                            }
                        }
                        Some(_) => reject(
                            "transport.iroh.compression_codecs",
                            "compression_codecs supports only zstd-stream, lz4-stream, zstd, lz4, and none",
                        ),
                        None => reject(
                            "transport.iroh.compression_codecs",
                            "compression_codecs must contain only strings",
                        ),
                    }
                }
            }
            Some(_) => reject(
                "transport.iroh.compression_codecs",
                "compression_codecs must contain one through five codecs",
            ),
            None => reject(
                "transport.iroh.compression_codecs",
                "compression_codecs must be a string array",
            ),
        }
    }
    if let Some(value) = iroh.get("compression_min_bytes")
        && value.as_u64().is_none_or(|value| value > 1024 * 1024)
    {
        reject(
            "transport.iroh.compression_min_bytes",
            "compression_min_bytes must be an integer from 0 to 1048576",
        );
    }
    if let Some(value) = iroh.get("compression_zstd_level")
        && !value
            .as_i64()
            .is_some_and(|value| (-5..=22).contains(&value))
    {
        reject(
            "transport.iroh.compression_zstd_level",
            "compression_zstd_level must be an integer from -5 to 22",
        );
    }
    diagnostics
}

/// Validates agent timeout settings with their structured scalar types intact.
fn validate_agent_timeout_config(root: &serde_json::Value) -> Vec<ConfigDiagnostic> {
    let Some(agents) = root.get("agents").and_then(serde_json::Value::as_object) else {
        return Vec::new();
    };
    let mut diagnostics = Vec::new();
    if let Some(value) = agents.get("turn_timeout_ms")
        && value.as_u64().is_none_or(|timeout_ms| timeout_ms == 0)
    {
        diagnostics.push(ConfigDiagnostic {
            path: "agents.turn_timeout_ms".to_string(),
            message: "agents.turn_timeout_ms must be a positive integer".to_string(),
        });
    }
    if let Some(value) = agents.get("native_shell_timeout_ms")
        && !value.as_u64().is_some_and(|timeout_ms| {
            (1..=mez_agent::MAX_NATIVE_SHELL_TIMEOUT_MS).contains(&timeout_ms)
        })
    {
        diagnostics.push(ConfigDiagnostic {
            path: "agents.native_shell_timeout_ms".to_string(),
            message: "agents.native_shell_timeout_ms must be an integer from 1 to 86400000"
                .to_string(),
        });
    }
    diagnostics
}

/// Validates provider retry count and unlimited mode with scalar types intact.
fn validate_provider_retry_config(root: &serde_json::Value) -> Vec<ConfigDiagnostic> {
    let Some(agents) = root.get("agents").and_then(serde_json::Value::as_object) else {
        return Vec::new();
    };
    let mut diagnostics = Vec::new();
    if let Some(value) = agents.get("maap_repair_attempt_limit")
        && let Err(error) = super::parse_maap_repair_attempt_limit(value)
    {
        diagnostics.push(ConfigDiagnostic {
            path: "agents.maap_repair_attempt_limit".to_string(),
            message: error.message().to_string(),
        });
    }
    if let Some(value) = agents.get("provider_error_retry_limit")
        && value
            .as_u64()
            .is_none_or(|limit| u32::try_from(limit).is_err())
    {
        diagnostics.push(ConfigDiagnostic {
            path: "agents.provider_error_retry_limit".to_string(),
            message:
                "agents.provider_error_retry_limit must be a non-negative integer no greater than 4294967295"
                    .to_string(),
        });
    }
    if let Some(value) = agents.get("provider_error_retry_unlimited")
        && value.as_bool().is_none()
    {
        diagnostics.push(ConfigDiagnostic {
            path: "agents.provider_error_retry_unlimited".to_string(),
            message: "agents.provider_error_retry_unlimited must be true or false".to_string(),
        });
    }
    diagnostics
}

/// Validates schema-v49 group whitelist names without consulting NSS.
fn validate_group_whitelist_config(root: &serde_json::Value) -> Vec<ConfigDiagnostic> {
    let Some(value) = root
        .get("permissions")
        .and_then(serde_json::Value::as_object)
        .and_then(|permissions| permissions.get("bubblewrap"))
        .and_then(serde_json::Value::as_object)
        .and_then(|bubblewrap| bubblewrap.get("group_whitelist"))
    else {
        return Vec::new();
    };
    let path = "permissions.bubblewrap.group_whitelist";
    let Some(groups) = value.as_array() else {
        return vec![ConfigDiagnostic {
            path: path.to_string(),
            message: "group_whitelist must be a string array".to_string(),
        }];
    };
    if groups.len() > 64 {
        return vec![ConfigDiagnostic {
            path: path.to_string(),
            message: "group_whitelist must contain at most 64 names".to_string(),
        }];
    }
    let mut diagnostics = Vec::new();
    let mut seen = std::collections::BTreeSet::new();
    let mut encoded_bytes = 0usize;
    for group in groups {
        let Some(name) = group.as_str() else {
            diagnostics.push(ConfigDiagnostic {
                path: path.to_string(),
                message: "group_whitelist must contain only strings".to_string(),
            });
            continue;
        };
        encoded_bytes = encoded_bytes.saturating_add(name.len());
        if name.is_empty() || name.chars().any(char::is_control) {
            diagnostics.push(ConfigDiagnostic {
                path: path.to_string(),
                message: "supplementary group names must be non-empty printable text".to_string(),
            });
        } else if name.bytes().all(|byte| byte.is_ascii_digit()) {
            diagnostics.push(ConfigDiagnostic {
                path: path.to_string(),
                message: "supplementary group names must not be numeric GIDs".to_string(),
            });
        } else if !seen.insert(name) {
            diagnostics.push(ConfigDiagnostic {
                path: path.to_string(),
                message: "supplementary group names must not contain duplicates".to_string(),
            });
        }
    }
    if encoded_bytes > 8 * 1024 {
        diagnostics.push(ConfigDiagnostic {
            path: path.to_string(),
            message: "group_whitelist exceeds the 8 KiB input limit".to_string(),
        });
    }
    diagnostics
}

/// Validates schema-v50 environment whitelist names without reading any environment.
fn validate_env_whitelist_config(root: &serde_json::Value) -> Vec<ConfigDiagnostic> {
    let Some(permissions) = root
        .get("permissions")
        .and_then(serde_json::Value::as_object)
    else {
        return Vec::new();
    };
    permissions
        .get("env_whitelist")
        .map(|value| validate_env_whitelist_value("permissions", value))
        .unwrap_or_default()
}

/// Validates one shared bounded portable environment-name list.
fn validate_env_whitelist_value(backend: &str, value: &serde_json::Value) -> Vec<ConfigDiagnostic> {
    let path = format!("{backend}.env_whitelist");
    let Some(names) = value.as_array() else {
        return vec![ConfigDiagnostic {
            path,
            message: "env_whitelist must be a string array".to_string(),
        }];
    };
    if names.len() > 128 {
        return vec![ConfigDiagnostic {
            path,
            message: "env_whitelist must contain at most 128 names".to_string(),
        }];
    }
    let mut diagnostics = Vec::new();
    let mut seen = std::collections::BTreeSet::new();
    let mut encoded_bytes = 0usize;
    for value in names {
        let Some(name) = value.as_str() else {
            diagnostics.push(ConfigDiagnostic {
                path: path.clone(),
                message: "env_whitelist must contain only strings".to_string(),
            });
            continue;
        };
        encoded_bytes = encoded_bytes.saturating_add(name.len());
        let mut bytes = name.bytes();
        let valid = bytes
            .next()
            .is_some_and(|byte| byte == b'_' || byte.is_ascii_alphabetic())
            && bytes.all(|byte| byte == b'_' || byte.is_ascii_alphanumeric());
        if !valid {
            diagnostics.push(ConfigDiagnostic {
                path: path.clone(),
                message: "environment names must match [A-Za-z_][A-Za-z0-9_]*".to_string(),
            });
        } else if !seen.insert(name) {
            diagnostics.push(ConfigDiagnostic {
                path: path.clone(),
                message: "environment names must not contain duplicates".to_string(),
            });
        }
    }
    if encoded_bytes > 16 * 1024 {
        diagnostics.push(ConfigDiagnostic {
            path,
            message: "env_whitelist exceeds the 16 KiB name limit".to_string(),
        });
    }
    diagnostics
}

/// Runs the is approval policy value path operation for this subsystem.
///
/// The function keeps parsing, state changes, and error propagation in
/// the owning module so callers receive typed results instead of relying
/// on duplicated control-flow logic.
fn is_approval_policy_value_path(path: &str) -> bool {
    path == "permissions.approval_policy" || is_model_profile_approval_policy_path(path)
}

/// Reports whether a project-overlay path could change the execution boundary.
///
/// Project configuration is writable under the trusted-project authority that
/// Bubblewrap may grant to an agent. It may therefore carry project command
/// rules, but it must not select or alter the sandbox, filesystem scopes,
/// network policy, approval behavior, or another execution boundary.
fn project_overlay_path_changes_execution_authority(path: &str) -> bool {
    matches!(
        path,
        "permissions.approval_policy"
            | "permissions.preset"
            | "permissions.sandbox"
            | "permissions.env_whitelist"
            | "permissions.read_scopes"
            | "permissions.write_scopes"
            | "permissions.network_policy"
            | "permissions.destructive_action_policy"
            | "permissions.bypass_mode"
            | "permissions.bubblewrap"
            | "permissions.seatbelt"
    ) || path.starts_with("permissions.bubblewrap.")
        || path.starts_with("permissions.seatbelt.")
        || path == "host"
        || path.starts_with("host.")
        || path == "transport"
        || path.starts_with("transport.")
        || path == "external_editor"
        || path.starts_with("external_editor.")
        || path == "skills"
        || path.starts_with("skills.")
        || is_model_profile_approval_policy_path(path)
}

/// Reports whether a path is one model profile's approval policy.
fn is_model_profile_approval_policy_path(path: &str) -> bool {
    path.starts_with("model_profiles.")
        && path.ends_with(".approval_policy")
        && path.split('.').count() == 3
}

/// Runs the validate positive usize value operation for this subsystem.
///
/// The function keeps parsing, state changes, and error propagation in
/// the owning module so callers receive typed results instead of relying
/// on duplicated control-flow logic.
pub(super) fn validate_positive_usize_value(value: &str, path: &str) -> Option<String> {
    match value.parse::<usize>() {
        Ok(parsed) if parsed > 0 => None,
        _ => Some(format!("{path} must be a positive integer")),
    }
}

/// Runs the validate terminal value operation for this subsystem.
///
/// The function keeps parsing, state changes, and error propagation in
/// the owning module so callers receive typed results instead of relying
/// on duplicated control-flow logic.
pub(super) fn validate_terminal_value(path: &str, value: &str) -> Option<String> {
    match path {
        "terminal.term" => {
            if value.trim().is_empty() || value.bytes().any(|byte| byte.is_ascii_control()) {
                Some("terminal.term must be a non-empty printable string".to_string())
            } else {
                None
            }
        }
        "terminal.profile" => {
            if matches!(value, "xterm-compatible" | "dumb") {
                None
            } else {
                Some("unsupported terminal profile".to_string())
            }
        }
        "terminal.pane_spawn_directory" => {
            if matches!(value, "home" | "same-directory") {
                None
            } else {
                Some("terminal.pane_spawn_directory must be home or same-directory".to_string())
            }
        }
        "terminal.pane_spawn_view" => {
            if matches!(value, "shell" | "agent") {
                None
            } else {
                Some("terminal.pane_spawn_view must be shell or agent".to_string())
            }
        }
        "terminal.cursor_style" => {
            if matches!(value, "block" | "underline" | "bar") {
                None
            } else {
                Some("terminal.cursor_style must be block, underline, or bar".to_string())
            }
        }
        "terminal.emoji_width" => {
            if matches!(value, "wide" | "narrow") {
                None
            } else {
                Some("terminal.emoji_width must be wide or narrow".to_string())
            }
        }
        "terminal.cursor_blink"
        | "terminal.zen_mode"
        | "terminal.reduced_motion"
        | "terminal.streaming_output"
        | "terminal.agent_log_timestamps"
        | "terminal.enhanced_keyboard_reporting"
        | "terminal.completion_attention_flashing" => {
            if matches!(value, "true" | "false") {
                None
            } else {
                Some(format!("{path} must be true or false"))
            }
        }
        "terminal.cursor_blink_interval_ms"
        | "terminal.resize_debounce_ms"
        | "terminal.clipboard_read_timeout_ms"
        | "terminal.clipboard_read_max_bytes"
        | "terminal.shell_output_preview_lines"
        | "terminal.agent_wrap_column_cap" => match value.parse::<u64>() {
            Ok(interval) if interval > 0 => None,
            _ => Some(format!("{path} must be a positive integer")),
        },
        "terminal.zen_focus_label_duration_ms" => match value.parse::<u64>() {
            Ok(duration) if duration <= 60000 => None,
            _ => Some(format!("{path} must be an integer from 0 through 60000")),
        },
        "terminal.render_rate_limit_fps" => match value.parse::<u64>() {
            Ok(_) => None,
            _ => Some(format!("{path} must be a non-negative integer")),
        },
        _ => None,
    }
}

/// Runs the validate frame value operation for this subsystem.
///
/// The function keeps parsing, state changes, and error propagation in
/// the owning module so callers receive typed results instead of relying
/// on duplicated control-flow logic.
pub(super) fn validate_frame_value(path: &str, value: &str) -> Option<String> {
    let segments = path.split('.').collect::<Vec<_>>();
    if matches!(
        segments.as_slice(),
        [
            "frames",
            "window" | "pane",
            "pills",
            _,
            "foreground" | "background"
        ]
    ) {
        return (!valid_color_alias_name(value)).then(|| {
            format!(
                "{path} must be a palette name using ASCII letters, digits, underscores, or hyphens"
            )
        });
    }
    match path {
        "frames.window.enabled" | "frames.pane.enabled" => {
            if matches!(value, "true" | "false") {
                None
            } else {
                Some(format!("{path} must be true or false"))
            }
        }
        "frames.window.position" | "frames.pane.position" => {
            if matches!(value, "top" | "bottom" | "border") {
                None
            } else {
                Some(format!("{path} must be top, bottom, or border"))
            }
        }
        "frames.window.style" | "frames.pane.style" => {
            if matches!(
                value,
                "default" | "bold" | "underline" | "inverse" | "reverse"
            ) {
                None
            } else {
                Some(format!(
                    "{path} must be default, bold, underline, inverse, or reverse"
                ))
            }
        }
        "frames.pane.overflow" => {
            if matches!(value, "compact" | "hide" | "menu") {
                None
            } else {
                Some("frames.pane.overflow must be compact, hide, or menu".to_string())
            }
        }
        "frames.pane.title_min_width" => match value.parse::<u64>() {
            Ok(width) if (1..=4096).contains(&width) => None,
            _ => Some("frames.pane.title_min_width must be an integer from 1 to 4096".to_string()),
        },
        _ => None,
    }
}

/// Runs the validate theme value operation for this subsystem.
///
/// The function keeps parsing, state changes, and error propagation in
/// the owning module so callers receive typed results instead of relying
/// on duplicated control-flow logic.
pub(super) fn validate_theme_value(path: &str, value: &str) -> Option<String> {
    if path == "theme.active" {
        if value.trim().is_empty() || !valid_color_alias_name(value) {
            return Some("theme.active must be a non-empty theme identifier".to_string());
        }
        return None;
    }
    if theme_alias_value_path(path) {
        if parse_hex_color(value).is_none() {
            return Some("theme aliases must be #rgb or #rrggbb hex colors".to_string());
        }
        return None;
    }
    if theme_color_value_path(path) {
        if parse_hex_color(value).is_some() || valid_color_alias_name(value) {
            return None;
        }
        return Some("theme colors must be hex colors or alias names".to_string());
    }
    None
}

/// Runs the theme alias value path operation for this subsystem.
///
/// The function keeps parsing, state changes, and error propagation in
/// the owning module so callers receive typed results instead of relying
/// on duplicated control-flow logic.
fn theme_alias_value_path(path: &str) -> bool {
    let segments = path.split('.').collect::<Vec<_>>();
    matches!(segments.as_slice(), ["theme", "aliases", _])
        || matches!(segments.as_slice(), ["themes", _, "aliases", _])
}

/// Runs the theme color value path operation for this subsystem.
///
/// The function keeps parsing, state changes, and error propagation in
/// the owning module so callers receive typed results instead of relying
/// on duplicated control-flow logic.
fn theme_color_value_path(path: &str) -> bool {
    let segments = path.split('.').collect::<Vec<_>>();
    matches!(segments.as_slice(), ["theme", "colors", _])
        || matches!(segments.as_slice(), ["themes", _, "colors", _])
}

/// Runs the compose effective config operation for this subsystem.
///
/// The function keeps parsing, state changes, and error propagation in
/// the owning module so callers receive typed results instead of relying
/// on duplicated control-flow logic.
pub fn compose_effective_config(layers: &[ConfigLayer]) -> Result<EffectiveConfig> {
    let mut values = BTreeMap::new();
    let mut diagnostics = Vec::new();
    let mut applied_layers = Vec::new();
    let mut skipped_layers = Vec::new();

    for layer in layers {
        if layer.scope == ConfigScope::ProjectOverlay && !layer.trusted {
            diagnostics.push(ConfigDiagnostic {
                path: layer
                    .path
                    .as_ref()
                    .map(|path| path.display().to_string())
                    .unwrap_or_else(|| layer.name.clone()),
                message: "project overlay is pending trust and was not applied".to_string(),
            });
            skipped_layers.push(layer.name.clone());
            continue;
        }

        let validation = validate_config_text(layer.format, &layer.text, layer.scope);
        if !validation.valid {
            return Err(MezError::config(format!(
                "configuration layer `{}` is invalid: {}",
                layer.name,
                validation
                    .diagnostics
                    .iter()
                    .map(|diagnostic| format!("{}: {}", diagnostic.path, diagnostic.message))
                    .collect::<Vec<_>>()
                    .join("; ")
            )));
        }

        for (path, value) in extract_config_values(layer.format, &layer.text) {
            values.insert(
                path,
                ConfigValue {
                    value,
                    source_layer: layer.name.clone(),
                },
            );
        }
        applied_layers.push(layer.name.clone());
    }

    validate_effective_status_pill_palette_names(&values)?;

    Ok(EffectiveConfig {
        values,
        diagnostics,
        applied_layers,
        skipped_layers,
    })
}

/// Validates named-pill palette references after all trusted layers compose.
fn validate_effective_status_pill_palette_names(
    values: &BTreeMap<String, ConfigValue>,
) -> Result<()> {
    let active = values
        .get("theme.active")
        .map(|value| value.value.as_str())
        .unwrap_or(DEFAULT_UI_THEME_NAME);
    let mut aliases = if let Some(definition) = builtin_ui_theme_definition(active) {
        definition
            .aliases
            .into_keys()
            .collect::<std::collections::BTreeSet<_>>()
    } else {
        let mut aliases: std::collections::BTreeSet<String> =
            builtin_ui_theme_definition(DEFAULT_UI_THEME_NAME)
                .map(|definition| definition.aliases.into_keys().collect())
                .unwrap_or_default();
        let prefix = format!("themes.{active}.aliases.");
        aliases.extend(
            values
                .keys()
                .filter_map(|path| path.strip_prefix(&prefix).map(ToOwned::to_owned)),
        );
        aliases
    };
    aliases.extend(
        values
            .keys()
            .filter_map(|path| path.strip_prefix("theme.aliases.").map(ToOwned::to_owned)),
    );

    for (path, value) in values {
        let segments = path.split('.').collect::<Vec<_>>();
        if matches!(
            segments.as_slice(),
            [
                "frames",
                "window" | "pane",
                "pills",
                _,
                "foreground" | "background"
            ]
        ) && !aliases.contains(&value.value)
        {
            return Err(MezError::config(format!(
                "{path} references unknown effective theme palette name `{}`",
                value.value
            )));
        }
    }
    Ok(())
}
/// Runs the validate config syntax operation for this subsystem.
///
/// The function keeps parsing, state changes, and error propagation in
/// the owning module so callers receive typed results instead of relying
/// on duplicated control-flow logic.
pub(super) fn validate_config_syntax(format: ConfigFormat, text: &str) -> Vec<ConfigDiagnostic> {
    match format {
        ConfigFormat::Toml => match text.parse::<toml::Table>() {
            Ok(_) => Vec::new(),
            Err(error) => vec![ConfigDiagnostic {
                path: "$".to_string(),
                message: format!("invalid TOML configuration syntax: {error}"),
            }],
        },
        ConfigFormat::Yaml => match serde_norway::from_str::<serde_norway::Value>(text) {
            Ok(serde_norway::Value::Mapping(_)) => Vec::new(),
            Ok(serde_norway::Value::Null) if text.trim().is_empty() => Vec::new(),
            Ok(_) => vec![ConfigDiagnostic {
                path: "$".to_string(),
                message: "YAML configuration root must be a mapping".to_string(),
            }],
            Err(error) => vec![ConfigDiagnostic {
                path: "$".to_string(),
                message: format!("invalid YAML configuration syntax: {error}"),
            }],
        },
        ConfigFormat::Json => match serde_json::from_str::<serde_json::Value>(text) {
            Ok(serde_json::Value::Object(_)) => Vec::new(),
            Ok(_) => vec![ConfigDiagnostic {
                path: "$".to_string(),
                message: "JSON configuration root must be an object".to_string(),
            }],
            Err(error) => vec![ConfigDiagnostic {
                path: "$".to_string(),
                message: format!("invalid JSON configuration syntax: {error}"),
            }],
        },
    }
}
