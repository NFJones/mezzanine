//! Runtime config and theme command helpers.
//!
//! This child module owns live config/theme command support, including option
//! mutation planning, theme materialization and persistence, source-file
//! application, live override storage, and refresh-client diagnostics. The
//! parent command-support module keeps command dispatch while this module
//! isolates config materialization and persistence rules.

use super::super::{
    CommandInvocation, ConfigFormat, ConfigLayer, ConfigMutation, ConfigMutationOperation,
    ConfigMutationValue, ConfigPaths, ConfigScope, EventKind, MezError, PathBuf, Result,
    RuntimeConfigAffectedSubsystems, RuntimeSessionService, UiThemeDefinition, Value,
    builtin_ui_theme_definition, compose_effective_config, fs, json_escape, plan_config_mutation,
    resolve_ui_theme, runtime_config_apply_event_payload, runtime_effective_config_value,
    validate_config_text,
};
use super::{
    TERMINAL_COMMAND_LIVE_OVERRIDE_LAYER, binding_config_key, key_chord_notation,
    runtime_expand_user_path, runtime_positional_args,
};
use crate::config::plan_config_mutations;
use mez_mux::input::{KeyBindings, KeyChord};
use mez_mux::key_preset::{
    BUILTIN_KEY_PRESET_NAMES, KeyPresetDefinition, builtin_key_preset_definition,
    key_preset_list_table_header, key_preset_list_table_row,
};
use mez_mux::theme::{
    BUILTIN_UI_THEME_NAMES, UI_COLOR_SLOT_NAMES, ui_theme_list_table_header,
    ui_theme_list_table_row,
};
use std::collections::BTreeMap;

/// Lists built-in and configured key-assignment presets.
pub(crate) fn runtime_list_key_presets_command(service: &RuntimeSessionService) -> Result<String> {
    let structured = runtime_effective_config_value(service.integration.config_layers())?;
    let (active, _, _) = super::super::runtime_active_key_preset(&structured)?;
    let mut lines = vec![key_preset_list_table_header()];
    for name in BUILTIN_KEY_PRESET_NAMES {
        let definition = builtin_key_preset_definition(name).ok_or_else(|| {
            MezError::config(format!("built-in key preset `{name}` is unavailable"))
        })?;
        lines.push(key_preset_list_table_row(
            name,
            "builtin",
            *name == active,
            &definition,
        ));
    }
    let mut configured = structured
        .get("key_presets")
        .and_then(Value::as_object)
        .map(|presets| presets.keys().cloned().collect::<Vec<_>>())
        .unwrap_or_default();
    configured.sort();
    configured.dedup();
    for name in configured {
        if BUILTIN_KEY_PRESET_NAMES.contains(&name.as_str()) {
            continue;
        }
        let value = &structured["key_presets"][&name];
        let definition = super::super::runtime_key_preset_definition_from_value(
            value,
            &format!("key_presets.{name}"),
        )?;
        lines.push(key_preset_list_table_row(
            &name,
            "config",
            name == active,
            &definition,
        ));
    }
    Ok(lines.join("\n"))
}

/// Selects, materializes, applies, and persists one key-assignment preset.
pub(crate) fn runtime_set_key_preset_command(
    service: &mut RuntimeSessionService,
    invocation: &CommandInvocation,
) -> Result<String> {
    let args = runtime_positional_args(invocation);
    let name = args
        .first()
        .copied()
        .ok_or_else(|| MezError::invalid_args("set-key-preset requires a preset name"))?;
    if args.len() != 1 {
        return Err(MezError::invalid_args(
            "set-key-preset accepts exactly one preset name",
        ));
    }
    let structured = runtime_effective_config_value(service.integration.config_layers())?;
    let definition = runtime_key_preset_definition_for_selection(&structured, name)?;
    let mutations = runtime_key_preset_config_mutations(&structured, name, &definition)?;

    if let Some(path) = runtime_primary_config_path(service)? {
        let report = runtime_apply_persisted_config_mutation_batch(
            service,
            path,
            &mutations,
            "terminal/command:set-key-preset",
        )?;
        return Ok(format!(
            "key_preset={name}:changed={}:reload_required={}:persisted=true:mutations={}",
            report.changed, report.reload_required, report.mutation_count
        ));
    }

    let batch = runtime_apply_theme_live_override(service, &mutations)?;
    let report = service.apply_runtime_config_layers()?;
    service.append_lifecycle_event(
        EventKind::ConfigChanged,
        runtime_config_apply_event_payload("terminal/command:set-key-preset", &report),
    )?;
    Ok(format!(
        "key_preset={name}:changed={}:reload_required={}:persisted=false:mutations={}",
        batch.changed,
        batch.reload_required,
        mutations.len()
    ))
}

fn runtime_key_preset_definition_for_selection(
    structured: &Value,
    name: &str,
) -> Result<KeyPresetDefinition> {
    if let Some(definition) = builtin_key_preset_definition(name) {
        return Ok(definition);
    }
    let value = structured
        .get("key_presets")
        .and_then(Value::as_object)
        .and_then(|presets| presets.get(name))
        .ok_or_else(|| {
            MezError::invalid_args(format!(
                "set-key-preset unknown preset `{name}`; run list-key-presets to see available presets"
            ))
        })?;
    super::super::runtime_key_preset_definition_from_value(value, &format!("key_presets.{name}"))
        .map_err(MezError::from)
}

fn runtime_key_preset_config_mutations(
    structured: &Value,
    name: &str,
    definition: &KeyPresetDefinition,
) -> Result<Vec<ConfigMutation>> {
    let bindings = definition.materialize(KeyBindings::default());
    let mut mutations = vec![config_set_string_mutation("key_preset.active", name)];
    mutations.push(config_set_string_mutation(
        "keys.escape",
        key_chord_notation(bindings.escape),
    ));
    push_optional_key_mutation(&mut mutations, "split_vertical", bindings.split_vertical);
    push_optional_key_mutation(
        &mut mutations,
        "split_horizontal",
        bindings.split_horizontal,
    );
    push_optional_key_mutation(&mut mutations, "new_window", bindings.new_window);
    push_optional_key_mutation(&mut mutations, "new_group", bindings.new_group);
    push_optional_key_mutation(&mut mutations, "agent_shell", bindings.agent_shell);
    push_optional_key_mutation(&mut mutations, "edit_prompt", bindings.edit_prompt);
    push_optional_key_mutation(&mut mutations, "focus_up", bindings.focus_up);
    push_optional_key_mutation(&mut mutations, "focus_down", bindings.focus_down);
    push_optional_key_mutation(&mut mutations, "focus_left", bindings.focus_left);
    push_optional_key_mutation(&mut mutations, "focus_right", bindings.focus_right);
    push_optional_key_mutation(
        &mut mutations,
        "focus_previous_window",
        bindings.focus_previous_window,
    );
    push_optional_key_mutation(
        &mut mutations,
        "focus_next_window",
        bindings.focus_next_window,
    );
    push_optional_key_mutation(
        &mut mutations,
        "focus_previous_group",
        bindings.focus_previous_group,
    );
    push_optional_key_mutation(
        &mut mutations,
        "focus_next_group",
        bindings.focus_next_group,
    );

    if let Some(existing) = structured
        .get("keys")
        .and_then(Value::as_object)
        .and_then(|keys| keys.get("command_bindings"))
        .and_then(Value::as_object)
    {
        mutations.extend(existing.keys().map(|key| ConfigMutation {
            path: format!("keys.command_bindings.{key}"),
            operation: ConfigMutationOperation::Unset,
        }));
    }
    for (config_key, command) in &definition.command_bindings {
        let (chord, _) =
            super::super::runtime_chord_from_binding_config_key(config_key).map_err(|error| {
                MezError::config(format!(
                    "key preset `{name}` command binding `{config_key}` is invalid: {error}"
                ))
            })?;
        super::parse_command_sequence(command).map_err(|error| {
            MezError::config(format!(
                "key preset `{name}` command binding `{config_key}` is invalid: {error}"
            ))
        })?;
        mutations.push(config_set_string_mutation(
            format!(
                "keys.command_bindings.{}",
                binding_config_key(&key_chord_notation(chord))
            ),
            command,
        ));
    }
    Ok(mutations)
}

fn push_optional_key_mutation(
    mutations: &mut Vec<ConfigMutation>,
    field: &str,
    chord: Option<KeyChord>,
) {
    let path = format!("keys.{field}");
    mutations.push(match chord {
        Some(chord) => config_set_string_mutation(path, key_chord_notation(chord)),
        None => ConfigMutation {
            path,
            operation: ConfigMutationOperation::Unset,
        },
    });
}

fn config_set_string_mutation(path: impl Into<String>, value: impl Into<String>) -> ConfigMutation {
    ConfigMutation {
        path: path.into(),
        operation: ConfigMutationOperation::Set(ConfigMutationValue::String(value.into())),
    }
}

/// Runs the runtime show options command operation for this subsystem.
///
/// The function keeps parsing, state changes, and error propagation in
/// the owning module so callers receive typed results instead of relying
/// on duplicated control-flow logic.
pub(crate) fn runtime_show_options_command(
    service: &RuntimeSessionService,
    invocation: &CommandInvocation,
) -> Result<String> {
    let effective = compose_effective_config(service.integration.config_layers())?;
    let filter = runtime_positional_args(invocation).first().copied();
    let mut lines = vec![format!(
        "options={}:applied_layers={}:skipped_layers={}:source=runtime-config",
        effective.values().len(),
        effective.applied_layers().len(),
        effective.skipped_layers().len()
    )];
    for (path, value) in effective.values() {
        if let Some(filter) = filter
            && path != filter
        {
            continue;
        }
        lines.push(format!(
            "path={path}:value={}:source={}:live_mutable={}",
            json_escape(&value.value),
            json_escape(&value.source_layer),
            runtime_option_live_mutable(path)
        ));
    }
    Ok(lines.join("\n"))
}

/// Runs the runtime set option command operation for this subsystem.
///
/// The function keeps parsing, state changes, and error propagation in
/// the owning module so callers receive typed results instead of relying
/// on duplicated control-flow logic.
pub(crate) fn runtime_set_option_command(
    service: &mut RuntimeSessionService,
    invocation: &CommandInvocation,
) -> Result<String> {
    let args = runtime_positional_args(invocation);
    let path = args
        .first()
        .copied()
        .ok_or_else(|| MezError::invalid_args("set-option requires an option path"))?;
    let value = args
        .get(1)
        .copied()
        .ok_or_else(|| MezError::invalid_args("set-option requires a value"))?;
    if path == "theme.active" {
        let definition = runtime_theme_definition_for_selection(service, value)?;
        let mutations = runtime_theme_config_mutations(value, &definition)?;
        let plan = runtime_apply_theme_live_override(service, &mutations)?;
        let report = service.apply_runtime_config_layers()?;
        service.append_lifecycle_event(
            EventKind::ConfigChanged,
            runtime_config_apply_event_payload("terminal/command:set-option", &report),
        )?;
        return Ok(format!(
            "path={path}:value={value}:changed={}:reload_required={}:source=runtime-config:layer={TERMINAL_COMMAND_LIVE_OVERRIDE_LAYER}:aliases={}:color_slots={}",
            plan.changed,
            plan.reload_required,
            definition.aliases.len(),
            UI_COLOR_SLOT_NAMES.len()
        ));
    }
    let mutation = ConfigMutation {
        path: path.to_string(),
        operation: ConfigMutationOperation::Set(runtime_config_command_value(value)),
    };
    let plan = runtime_plan_live_override_mutation(service, mutation)?;
    runtime_store_live_override_plan(service, &plan.text);
    let report = service.apply_runtime_config_layers()?;
    service.append_lifecycle_event(
        EventKind::ConfigChanged,
        runtime_config_apply_event_payload("terminal/command:set-option", &report),
    )?;
    Ok(format!(
        "path={path}:value={value}:changed={}:reload_required={}:source=runtime-config:layer={TERMINAL_COMMAND_LIVE_OVERRIDE_LAYER}",
        plan.changed, plan.reload_required
    ))
}

/// Applies `zen on|off|toggle` through the terminal-command live override.
///
/// Returns whether the live override document changed. Arguments are checked
/// directly so flags cannot be discarded by generic positional parsing.
pub(crate) fn runtime_zen_command(
    service: &mut RuntimeSessionService,
    invocation: &CommandInvocation,
) -> Result<bool> {
    let enabled = match invocation.args.as_slice() {
        [mode] if mode == "on" => true,
        [mode] if mode == "off" => false,
        [mode] if mode == "toggle" => !service.terminal_zen_mode(),
        _ => return Err(MezError::invalid_args("usage: zen on|off|toggle")),
    };
    if service.terminal_zen_mode() == enabled {
        return Ok(false);
    }
    let mutation = ConfigMutation {
        path: "terminal.zen_mode".to_string(),
        operation: ConfigMutationOperation::Set(ConfigMutationValue::Boolean(enabled)),
    };
    let plan = runtime_plan_live_override_mutation(service, mutation)?;
    if !plan.changed {
        return Ok(false);
    }
    let previous_structured = runtime_effective_config_value(service.integration.config_layers())?;
    runtime_store_live_override_plan(service, &plan.text);
    let effective = compose_effective_config(service.integration.config_layers())?;
    let structured = runtime_effective_config_value(service.integration.config_layers())?;
    let affected = RuntimeConfigAffectedSubsystems::between(&previous_structured, &structured);
    let report = service.apply_prepared_runtime_config(effective, structured, affected)?;
    service.append_lifecycle_event(
        EventKind::ConfigChanged,
        runtime_config_apply_event_payload("terminal/command:zen", &report),
    )?;
    Ok(true)
}

/// Runs the runtime set theme command operation for this subsystem.
///
/// The function keeps parsing, state changes, and error propagation in
/// the owning module so callers receive typed results instead of relying
/// on duplicated control-flow logic.
pub(crate) fn runtime_set_theme_command(
    service: &mut RuntimeSessionService,
    invocation: &CommandInvocation,
) -> Result<String> {
    let args = runtime_positional_args(invocation);
    let theme = args
        .first()
        .copied()
        .ok_or_else(|| MezError::invalid_args("set-theme requires a theme name"))?;
    if args.len() > 1 {
        return Err(MezError::invalid_args(
            "set-theme accepts exactly one theme name",
        ));
    }
    if !runtime_theme_available(service, theme)? {
        return Err(MezError::invalid_args(format!(
            "set-theme unknown theme `{theme}`; run list-themes to see available themes"
        )));
    }

    let definition = runtime_theme_definition_for_selection(service, theme)?;
    let mutations = runtime_theme_config_mutations(theme, &definition)?;
    let persist_plan = runtime_plan_theme_persistence(service, &mutations)?;
    let previous_layers = service.integration.config_layers().to_vec();
    let live_plan = runtime_plan_theme_live_override(service, &mutations)?;
    // Preserve the outgoing immutable catalog while the old policy is still
    // installed. Neither a committed write nor recovery may bypass this gate.
    service.preserve_outgoing_agent_action_catalogs()?;
    #[cfg(test)]
    if service.integration.take_theme_selection_fault("persist") {
        return Err(MezError::config("injected theme persistence failure"));
    }
    let persist_report = match runtime_persist_theme_plan(service, persist_plan.as_ref()) {
        Ok(report) => report,
        Err(error) => {
            // The atomic writer may fail after rename (for example chmod).
            // Read the exact destination before claiming that nothing changed;
            // never overwrite a concurrent writer to manufacture rollback.
            let Some(plan) = persist_plan.as_ref() else {
                return Err(error);
            };
            return match fs::read_to_string(&plan.path) {
                Ok(text) if text == plan.text => {
                    runtime_store_primary_config_text(
                        service,
                        plan.path.clone(),
                        plan.format,
                        text,
                    );
                    runtime_store_live_override_plan(service, &live_plan.text);
                    Err(runtime_theme_committed_failure(
                        service,
                        "persistence",
                        error,
                    ))
                }
                Ok(text) if text == plan.previous_text => Err(error),
                _ => Err(MezError::config(format!(
                    "theme selection persistence outcome unknown; runtime unchanged; no write replay: {error}"
                )).with_config_mutation_failure(crate::error::ConfigMutationFailureEvidence {
                    persisted: None, live_state: "unchanged", effective_theme: service.ui_theme().name.clone(),
                })),
            };
        }
    };
    runtime_store_live_override_plan(service, &live_plan.text);
    let application = runtime_apply_selected_theme(service);
    let report = match application {
        Ok(report) => report,
        Err(error) if persist_report.persisted => {
            return Err(runtime_theme_committed_failure(
                service,
                "runtime_apply",
                error,
            ));
        }
        Err(error) => {
            service.integration.replace_config_layers(previous_layers);
            return match service.restore_runtime_config_layers_without_catalog_freeze() {
                Ok(_) => Err(error),
                Err(restore) => Err(MezError::config(format!(
                    "theme selection unpersisted apply failed: {error}; runtime restoration failed: {restore}"
                ))),
            };
        }
    };
    #[cfg(test)]
    if service.integration.take_theme_selection_fault("event") {
        return Err(MezError::config(format!(
            "theme selection applied; persisted={}; event publication failed: injected theme event failure",
            persist_report.persisted
        )).with_config_mutation_failure(crate::error::ConfigMutationFailureEvidence {
            persisted: Some(persist_report.persisted), live_state: "applied", effective_theme: service.ui_theme().name.clone(),
        }));
    }
    if let Err(error) = service.append_lifecycle_event(
        EventKind::ConfigChanged,
        runtime_config_apply_event_payload("terminal/command:set-theme", &report),
    ) {
        return Err(MezError::config(format!(
            "theme selection applied; persisted={}; event publication failed: {error}",
            persist_report.persisted
        ))
        .with_config_mutation_failure(crate::error::ConfigMutationFailureEvidence {
            persisted: Some(persist_report.persisted),
            live_state: "applied",
            effective_theme: service.ui_theme().name.clone(),
        }));
    }
    let persisted_path = persist_report
        .path
        .as_ref()
        .map(|path| path.display().to_string())
        .unwrap_or_else(|| "none".to_string());
    Ok(format!(
        "theme={theme}:changed={}:reload_required={}:source=runtime-config:layer={TERMINAL_COMMAND_LIVE_OVERRIDE_LAYER}:persisted={}:persisted_changed={}:persisted_reload_required={}:persisted_path={}:aliases={}:color_slots={}",
        live_plan.changed,
        live_plan.reload_required,
        persist_report.persisted,
        persist_report.changed,
        persist_report.reload_required,
        json_escape(&persisted_path),
        definition.aliases.len(),
        UI_COLOR_SLOT_NAMES.len()
    ))
}

/// Accumulates a sequence of scalar configuration mutations into one validated
/// replacement document.
struct RuntimeConfigMutationBatch {
    /// Final config text after all mutations are applied.
    text: String,
    /// Whether any mutation changed the input text.
    changed: bool,
    /// Whether applying the mutations requires runtime config reload.
    reload_required: bool,
    /// Per-mutation change flags in request order.
    mutation_changed: Vec<bool>,
}

/// Planned persisted theme update for the primary config file.
struct RuntimeThemePersistencePlan {
    /// Primary config file to rewrite.
    path: PathBuf,
    /// Exact precommit text, used only to classify a failed writer's boundary.
    previous_text: String,
    /// Config format inferred from the primary file extension.
    format: ConfigFormat,
    /// Final validated primary config text.
    text: String,
    /// Whether the final text differs from the current primary config.
    changed: bool,
    /// Whether runtime reload is needed after persistence.
    reload_required: bool,
}

/// Result of applying a persisted theme update.
struct RuntimeThemePersistenceReport {
    /// Whether a primary config target was available and updated.
    persisted: bool,
    /// Whether the persisted target changed.
    changed: bool,
    /// Whether the persisted update would require reload.
    reload_required: bool,
    /// Primary config file that received the selected theme, when available.
    path: Option<PathBuf>,
}

/// Result of applying a persisted model-authored config mutation batch.
#[derive(Debug)]
pub(crate) struct RuntimePersistedConfigMutationBatchReport {
    /// Primary config file that received the batch.
    pub path: PathBuf,
    /// Whether the persisted target changed.
    pub changed: bool,
    /// Whether the batch required a runtime reload.
    pub reload_required: bool,
    /// Number of scalar mutations included in the batch.
    pub mutation_count: usize,
    /// Per-mutation change flags in request order.
    pub mutation_changed: Vec<bool>,
    /// Whether persistence was deferred to the async side-effect writer.
    pub deferred: bool,
}

/// Returns the full theme definition that should be materialized for a selected
/// theme name.
fn runtime_theme_definition_for_selection(
    service: &RuntimeSessionService,
    theme: &str,
) -> Result<UiThemeDefinition> {
    if let Some(definition) = builtin_ui_theme_definition(theme) {
        resolve_ui_theme(theme, definition.clone())?;
        return Ok(definition);
    }

    let structured = runtime_effective_config_value(service.integration.config_layers())?;
    let Some(custom_theme) = structured
        .get("themes")
        .and_then(Value::as_object)
        .and_then(|themes| themes.get(theme))
    else {
        return Err(MezError::invalid_args(format!(
            "set-theme unknown theme `{theme}`; run list-themes to see available themes"
        )));
    };

    let mut definition = builtin_ui_theme_definition("deepforest")
        .ok_or_else(|| MezError::config("built-in deepforest theme is unavailable"))?;
    definition.merge(runtime_theme_definition_from_json(
        custom_theme,
        &format!("themes.{theme}"),
    )?);
    resolve_ui_theme(theme, definition.clone())?;
    Ok(definition)
}

/// Extracts a string-based theme definition from structured config JSON.
fn runtime_theme_definition_from_json(value: &Value, path: &str) -> Result<UiThemeDefinition> {
    let object = value
        .as_object()
        .ok_or_else(|| MezError::config(format!("{path} must be a table")))?;
    Ok(UiThemeDefinition {
        aliases: runtime_string_map_from_json(object.get("aliases"), &format!("{path}.aliases"))?,
        colors: runtime_string_map_from_json(object.get("colors"), &format!("{path}.colors"))?,
    })
}

/// Extracts a string-to-string map from a structured config object.
fn runtime_string_map_from_json(
    value: Option<&Value>,
    path: &str,
) -> Result<BTreeMap<String, String>> {
    let Some(value) = value else {
        return Ok(BTreeMap::new());
    };
    let object = value
        .as_object()
        .ok_or_else(|| MezError::config(format!("{path} must be a table")))?;
    object
        .iter()
        .map(|(key, value)| {
            value
                .as_str()
                .map(|value| (key.clone(), value.to_string()))
                .ok_or_else(|| MezError::config(format!("{path}.{key} must be a string")))
        })
        .collect()
}

/// Builds the scalar config mutations that make a selected theme self-contained
/// in a root `theme` table.
fn runtime_theme_config_mutations(
    theme: &str,
    definition: &UiThemeDefinition,
) -> Result<Vec<ConfigMutation>> {
    let missing_slots = UI_COLOR_SLOT_NAMES
        .iter()
        .filter(|slot| !definition.colors.contains_key(**slot))
        .copied()
        .collect::<Vec<_>>();
    if !missing_slots.is_empty() {
        return Err(MezError::config(format!(
            "theme `{theme}` is missing color slots: {}",
            missing_slots.join(", ")
        )));
    }

    let mut mutations =
        Vec::with_capacity(1 + definition.aliases.len() + UI_COLOR_SLOT_NAMES.len());
    mutations.push(ConfigMutation {
        path: "theme.active".to_string(),
        operation: ConfigMutationOperation::Set(ConfigMutationValue::String(theme.to_string())),
    });
    for (alias, value) in &definition.aliases {
        mutations.push(ConfigMutation {
            path: format!("theme.aliases.{alias}"),
            operation: ConfigMutationOperation::Set(ConfigMutationValue::String(value.clone())),
        });
    }
    for slot in UI_COLOR_SLOT_NAMES {
        let value = definition.colors.get(*slot).ok_or_else(|| {
            MezError::config(format!("theme `{theme}` is missing color slot `{slot}`"))
        })?;
        mutations.push(ConfigMutation {
            path: format!("theme.colors.{slot}"),
            operation: ConfigMutationOperation::Set(ConfigMutationValue::String(value.clone())),
        });
    }
    Ok(mutations)
}

/// Applies a theme mutation batch to the terminal-command live override layer.
fn runtime_apply_theme_live_override(
    service: &mut RuntimeSessionService,
    mutations: &[ConfigMutation],
) -> Result<RuntimeConfigMutationBatch> {
    let batch = runtime_plan_theme_live_override(service, mutations)?;
    runtime_store_live_override_plan(service, &batch.text);
    Ok(batch)
}

/// Validates candidate live text without installing any override.
fn runtime_plan_theme_live_override(
    service: &RuntimeSessionService,
    mutations: &[ConfigMutation],
) -> Result<RuntimeConfigMutationBatch> {
    let current_text = service
        .integration
        .config_layers()
        .iter()
        .find(|layer| {
            layer.name == TERMINAL_COMMAND_LIVE_OVERRIDE_LAYER
                && layer.scope == ConfigScope::LiveOverride
        })
        .map(|layer| layer.text.as_str())
        .unwrap_or("");
    runtime_plan_config_mutations(
        ConfigFormat::Toml,
        current_text,
        ConfigScope::LiveOverride,
        mutations,
    )
}

/// Plans a persisted primary-config update for a selected theme.
fn runtime_plan_theme_persistence(
    service: &RuntimeSessionService,
    mutations: &[ConfigMutation],
) -> Result<Option<RuntimeThemePersistencePlan>> {
    let Some(path) = runtime_primary_config_path(service)? else {
        return Ok(None);
    };
    let format = ConfigFormat::from_path(&path)?;
    let text = fs::read_to_string(&path)?;
    let batch = runtime_plan_config_mutations(format, &text, ConfigScope::Primary, mutations)?;
    Ok(Some(RuntimeThemePersistencePlan {
        path,
        previous_text: text,
        format,
        text: batch.text,
        changed: batch.changed,
        reload_required: batch.reload_required,
    }))
}

/// Persists a planned selected-theme update and mirrors the updated primary
/// layer text into the live runtime service.
fn runtime_persist_theme_plan(
    service: &mut RuntimeSessionService,
    plan: Option<&RuntimeThemePersistencePlan>,
) -> Result<RuntimeThemePersistenceReport> {
    let Some(plan) = plan else {
        return Ok(RuntimeThemePersistenceReport {
            persisted: false,
            changed: false,
            reload_required: false,
            path: None,
        });
    };

    if plan.changed {
        crate::config::publish_private_config_file(
            &plan.path,
            Some(Some(&plan.previous_text)),
            Some(&plan.text),
        )?;
    }
    #[cfg(test)]
    if service.integration.take_theme_selection_fault("post_write") {
        return Err(MezError::config("injected theme post-write failure"));
    }
    runtime_store_primary_config_text(service, plan.path.clone(), plan.format, plan.text.clone());
    Ok(RuntimeThemePersistenceReport {
        persisted: true,
        changed: plan.changed,
        reload_required: plan.reload_required,
        path: Some(plan.path.clone()),
    })
}

/// Applies candidate live configuration with a task-local test fault boundary.
fn runtime_apply_selected_theme(
    service: &mut RuntimeSessionService,
) -> Result<crate::runtime::RuntimeConfigApplyReport> {
    #[cfg(test)]
    if service.integration.take_theme_selection_fault("apply") {
        return Err(MezError::config("injected theme runtime apply failure"));
    }
    service.apply_runtime_config_layers()
}

/// Reconciles committed configuration without retrying the durable mutation.
fn runtime_theme_committed_failure(
    service: &mut RuntimeSessionService,
    phase: &str,
    error: MezError,
) -> MezError {
    let reconciliation = service.apply_runtime_config_layers();
    let live_state = if reconciliation.is_ok() {
        "reconciled"
    } else {
        "reconciliation_failed"
    };
    let runtime = match reconciliation {
        Ok(_) => "reconciled".to_string(),
        Err(error) => format!("reconciliation_failed:{error}"),
    };
    MezError::config(format!(
        "theme selection partial outcome: phase={phase}; persisted=true; runtime={runtime}; effective_theme={}; no write replay; original={error}",
        service.ui_theme().name
    )).with_config_mutation_failure(crate::error::ConfigMutationFailureEvidence {
        persisted: Some(true), live_state, effective_theme: service.ui_theme().name.clone(),
    })
}

/// Applies one validated persisted config mutation batch and reloads once.
///
/// # Parameters
/// - `service`: Runtime service receiving the applied configuration.
/// - `path`: Primary config path to update or queue for persistence.
/// - `mutations`: Ordered scalar mutations to fold into the target document.
/// - `event_source`: Event payload source used for the resulting config-change
///   lifecycle event.
pub(crate) fn runtime_apply_persisted_config_mutation_batch(
    service: &mut RuntimeSessionService,
    path: PathBuf,
    mutations: &[ConfigMutation],
    event_source: &str,
) -> Result<RuntimePersistedConfigMutationBatchReport> {
    if mutations.is_empty() {
        return Err(MezError::invalid_args(
            "persisted config mutation batch requires at least one mutation",
        ));
    }
    let format = ConfigFormat::from_path(&path)?;
    let current_text = service
        .integration
        .config_layers()
        .iter()
        .find(|layer| layer.scope == ConfigScope::Primary && layer.path.as_ref() == Some(&path))
        .map(|layer| Ok(layer.text.clone()))
        .unwrap_or_else(|| fs::read_to_string(&path))?;
    let batch =
        runtime_plan_config_mutations(format, &current_text, ConfigScope::Primary, mutations)?;
    if batch.changed {
        let uses_adapter = service.persistence.config_uses_adapter();
        let recover_absent = uses_adapter
            && service.persistence.failed_config_destination_is_absent(
                &path,
                &current_text,
                service.session.config_generation,
            );
        let previous_disk_text = if uses_adapter {
            None
        } else {
            match fs::read_to_string(&path) {
                Ok(text) => Some(Some(text)),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => Some(None),
                Err(error) => return Err(error.into()),
            }
        };
        if let Some(previous) = &previous_disk_text {
            if previous.as_ref().is_some_and(|text| text != &current_text) {
                return Err(MezError::conflict(
                    "configuration changed on disk; reload before retrying",
                ));
            }
            crate::config::publish_private_config_file(
                &path,
                Some(previous.as_deref()),
                Some(&batch.text),
            )?;
        }
        let previous_layers = service.integration.config_layers().to_vec();
        runtime_store_primary_config_text(service, path.clone(), format, batch.text.clone());
        match service.apply_runtime_config_layers() {
            Ok(report) => {
                service.append_lifecycle_event(
                    EventKind::ConfigChanged,
                    runtime_config_apply_event_payload(event_source, &report),
                )?;
                service.session.advance_config_generation();
                if uses_adapter {
                    service.persistence.queue_tracked_config(
                        path.clone(),
                        (!recover_absent).then_some(current_text),
                        batch.text.clone(),
                        service.session.config_generation,
                    );
                } else {
                    service.persistence.record_durable_config(
                        path.clone(),
                        current_text.clone(),
                        batch.text.clone(),
                        service.session.config_generation,
                    );
                }
            }
            Err(error) => {
                service.integration.replace_config_layers(previous_layers);
                let runtime_rollback_error = service
                    .restore_runtime_config_layers_without_catalog_freeze()
                    .err();
                let disk_rollback_error = previous_disk_text.as_ref().and_then(|previous_text| {
                    crate::config::publish_private_config_file(
                        &path,
                        Some(Some(&batch.text)),
                        previous_text.as_deref(),
                    )
                    .err()
                });
                if runtime_rollback_error.is_some() || disk_rollback_error.is_some() {
                    return Err(MezError::config(format!(
                        "persisted config mutation live apply failed: {error}; rollback failed: runtime={}; disk={}",
                        runtime_rollback_error
                            .as_ref()
                            .map(ToString::to_string)
                            .unwrap_or_else(|| "restored".to_string()),
                        disk_rollback_error
                            .as_ref()
                            .map(ToString::to_string)
                            .unwrap_or_else(|| "restored".to_string())
                    )));
                }
                return Err(error);
            }
        }
    }
    Ok(RuntimePersistedConfigMutationBatchReport {
        path,
        changed: batch.changed,
        reload_required: batch.reload_required,
        mutation_count: mutations.len(),
        mutation_changed: batch.mutation_changed,
        deferred: service.persistence.config_uses_adapter(),
    })
}

/// Finds or creates the primary config file used for persisted command changes.
pub(crate) fn runtime_primary_config_path(
    service: &RuntimeSessionService,
) -> Result<Option<PathBuf>> {
    if let Some(path) = service
        .integration
        .config_layers()
        .iter()
        .find(|layer| layer.scope == ConfigScope::Primary && layer.path.is_some())
        .and_then(|layer| layer.path.clone())
    {
        return Ok(Some(path));
    }
    let Some(root) = service.integration.config_root() else {
        return Ok(None);
    };
    ConfigPaths::from_root(root.to_path_buf())
        .ensure_default_config()
        .map(Some)
}

/// Updates the in-memory primary config layer after persisting a selected theme.
fn runtime_store_primary_config_text(
    service: &mut RuntimeSessionService,
    path: PathBuf,
    format: ConfigFormat,
    text: String,
) {
    if let Some(layer) = service
        .integration
        .config_layers_mut()
        .iter_mut()
        .find(|layer| layer.scope == ConfigScope::Primary && layer.path.as_ref() == Some(&path))
    {
        layer.text = text;
        layer.format = format;
        return;
    }
    service.integration.config_layers_mut().push(ConfigLayer {
        name: "primary".to_string(),
        path: Some(path),
        format,
        scope: ConfigScope::Primary,
        trusted: true,
        text,
    });
}

/// Applies a validated sequence of scalar config mutations to in-memory text.
fn runtime_plan_config_mutations(
    format: ConfigFormat,
    text: &str,
    scope: ConfigScope,
    mutations: &[ConfigMutation],
) -> Result<RuntimeConfigMutationBatch> {
    let plan = plan_config_mutations(format, text, scope, mutations.to_vec())?;
    Ok(RuntimeConfigMutationBatch {
        text: plan.text,
        changed: plan.changed,
        reload_required: plan.reload_required,
        mutation_changed: plan.mutation_changed,
    })
}

/// Runs the runtime theme available operation for this subsystem.
///
/// The function keeps parsing, state changes, and error propagation in
/// the owning module so callers receive typed results instead of relying
/// on duplicated control-flow logic.
fn runtime_theme_available(service: &RuntimeSessionService, theme: &str) -> Result<bool> {
    if BUILTIN_UI_THEME_NAMES.contains(&theme) {
        return Ok(true);
    }
    let structured = runtime_effective_config_value(service.integration.config_layers())?;
    Ok(structured
        .get("themes")
        .and_then(|value| value.as_object())
        .map(|themes| themes.contains_key(theme))
        .unwrap_or(false))
}

/// Runs the runtime list themes command operation for this subsystem.
///
/// The function keeps parsing, state changes, and error propagation in
/// the owning module so callers receive typed results instead of relying
/// on duplicated control-flow logic.
pub(crate) fn runtime_list_themes_command(service: &RuntimeSessionService) -> Result<String> {
    let mut lines = vec![ui_theme_list_table_header()];
    for (name, source, definition) in runtime_theme_catalog(service)? {
        lines.push(ui_theme_list_table_row(
            &name,
            source,
            name == service.ui_theme().name,
            &definition,
        ));
    }
    Ok(lines.join("\n"))
}

/// Returns typed definitions in built-in then sorted custom order, without I/O.
fn runtime_theme_catalog(
    service: &RuntimeSessionService,
) -> Result<Vec<(String, &'static str, UiThemeDefinition)>> {
    let structured = runtime_effective_config_value(service.integration.config_layers())?;
    let mut custom_theme_names = structured
        .get("themes")
        .and_then(|value| value.as_object())
        .map(|themes| themes.keys().cloned().collect::<Vec<_>>())
        .unwrap_or_default();
    custom_theme_names.sort();
    custom_theme_names.dedup();

    let mut catalog = Vec::new();
    for theme in BUILTIN_UI_THEME_NAMES {
        let definition = builtin_ui_theme_definition(theme)
            .ok_or_else(|| MezError::config(format!("built-in theme `{theme}` is unavailable")))?;
        catalog.push((theme.to_string(), "builtin", definition));
    }
    catalog.extend(
        custom_theme_names
            .iter()
            .filter(|theme| !BUILTIN_UI_THEME_NAMES.contains(&theme.as_str()))
            .map(|theme| {
                let definition = runtime_theme_definition_for_selection(service, theme)?;
                Ok((theme.clone(), "config", definition))
            })
            .collect::<Result<Vec<_>>>()?,
    );
    Ok(catalog)
}

impl RuntimeSessionService {
    /// Builds the retained theme catalog with inert metadata and stable names.
    pub(crate) fn theme_record_browser(&self) -> Result<mez_mux::record_browser::RecordBrowser> {
        use mez_mux::record_browser::{RecordBrowser, RecordBrowserRecord};
        let mut styles = BTreeMap::new();
        let records = runtime_theme_catalog(self)?
            .into_iter()
            .map(|(name, source, definition)| {
                let (preview, colors) = mez_mux::theme::ui_theme_preview_fields(&definition);
                let spans = colors
                    .split(',')
                    .enumerate()
                    .filter_map(|(index, color)| {
                        Some(mez_terminal::TerminalStyleSpan {
                            start: index,
                            length: 1,
                            rendition: mez_terminal::GraphicRendition {
                                foreground: Some(mez_mux::theme::parse_hex_color(color)?),
                                ..Default::default()
                            },
                        })
                    })
                    .collect();
                styles.insert((name.clone(), "Palette".into()), spans);
                RecordBrowserRecord {
                    id: name.clone(),
                    open_command: None,
                    title: name.clone(),
                    metadata: vec![
                        (
                            "Active".into(),
                            if name == self.ui_theme().name {
                                "★ active"
                            } else {
                                "—"
                            }
                            .into(),
                        ),
                        ("Palette".into(), preview),
                        ("Source".into(), source.into()),
                        ("Colors".into(), colors),
                    ],
                    markdown: ui_theme_list_table_row(
                        &name,
                        source,
                        name == self.ui_theme().name,
                        &definition,
                    ),
                }
            })
            .collect();
        let mut browser = RecordBrowser::new("UI themes", records, Vec::new())?;
        browser.set_cell_styles(styles);
        browser.set_table_columns(vec![
            "Active".into(),
            "Palette".into(),
            "Source".into(),
            "Colors".into(),
        ]);
        browser.set_help(Some("**Keys:** Enter apply · r refresh · / search · y copy · s save · Esc dismiss. Navigation does not preview or apply.".into()), None);
        browser.set_active_record_id(&self.ui_theme().name);
        Ok(browser)
    }
}

/// Runs the runtime source file command operation for this subsystem.
///
/// The function keeps parsing, state changes, and error propagation in
/// the owning module so callers receive typed results instead of relying
/// on duplicated control-flow logic.
pub(crate) fn runtime_source_file_command(
    service: &mut RuntimeSessionService,
    invocation: &CommandInvocation,
) -> Result<String> {
    let path = runtime_positional_args(invocation)
        .first()
        .copied()
        .ok_or_else(|| MezError::invalid_args("source-file requires a path"))?;
    let path = runtime_expand_user_path(path);
    let format = ConfigFormat::from_path(&path)?;
    let text = fs::read_to_string(&path)?;
    let validation = validate_config_text(format, &text, ConfigScope::LiveOverride);
    if !validation.valid {
        return Err(MezError::config(format!(
            "source-file rejected invalid config: {}",
            validation
                .diagnostics
                .iter()
                .map(|diagnostic| format!("{}: {}", diagnostic.path, diagnostic.message))
                .collect::<Vec<_>>()
                .join("; ")
        )));
    }
    let layer_name = format!("source-file:{}", path.display());
    if let Some(layer) = service
        .integration
        .config_layers_mut()
        .iter_mut()
        .find(|layer| layer.name == layer_name)
    {
        layer.text = text;
        layer.format = format;
        layer.path = Some(path.clone());
        layer.scope = ConfigScope::LiveOverride;
        layer.trusted = true;
    } else {
        service.integration.config_layers_mut().push(ConfigLayer {
            name: layer_name.clone(),
            path: Some(path.clone()),
            format,
            scope: ConfigScope::LiveOverride,
            trusted: true,
            text,
        });
    }
    let report = service.apply_runtime_config_layers()?;
    service.append_lifecycle_event(
        EventKind::ConfigChanged,
        runtime_config_apply_event_payload("terminal/command:source-file", &report),
    )?;
    Ok(format!(
        "path={}:applied=true:changed=true:source=runtime-config:layer={}",
        path.display(),
        json_escape(&layer_name)
    ))
}

/// Runs the runtime refresh client command operation for this subsystem.
///
/// The function keeps parsing, state changes, and error propagation in
/// the owning module so callers receive typed results instead of relying
/// on duplicated control-flow logic.
pub(crate) fn runtime_refresh_client_command(
    service: &mut RuntimeSessionService,
) -> Result<String> {
    let primary = service
        .session
        .layout_owner_client_id()
        .cloned()
        .ok_or_else(|| MezError::invalid_state("refresh-client requires an attached primary"))?;
    let size = service.session.authoritative_size;
    service.append_lifecycle_event(
        EventKind::Diagnostic,
        format!(
            r#"{{"client_id":"{}","refresh_client":true,"columns":{},"rows":{}}}"#,
            json_escape(primary.as_str()),
            size.columns,
            size.rows
        ),
    )?;
    Ok(format!(
        "client={primary}:refreshed=true:columns={}:rows={}:source=runtime-client-state",
        size.columns, size.rows
    ))
}

/// Runs the runtime plan live override mutation operation for this subsystem.
///
/// The function keeps parsing, state changes, and error propagation in
/// the owning module so callers receive typed results instead of relying
/// on duplicated control-flow logic.
pub(crate) fn runtime_plan_live_override_mutation(
    service: &RuntimeSessionService,
    mutation: ConfigMutation,
) -> Result<crate::config::ConfigMutationPlan> {
    let current_text = service
        .integration
        .config_layers()
        .iter()
        .find(|layer| {
            layer.name == TERMINAL_COMMAND_LIVE_OVERRIDE_LAYER
                && layer.scope == ConfigScope::LiveOverride
        })
        .map(|layer| layer.text.as_str())
        .unwrap_or("");
    plan_config_mutation(
        ConfigFormat::Toml,
        current_text,
        ConfigScope::LiveOverride,
        mutation,
    )
}

/// Runs the runtime store live override plan operation for this subsystem.
///
/// The function keeps parsing, state changes, and error propagation in
/// the owning module so callers receive typed results instead of relying
/// on duplicated control-flow logic.
pub(crate) fn runtime_store_live_override_plan(service: &mut RuntimeSessionService, text: &str) {
    if let Some(layer) = service
        .integration
        .config_layers_mut()
        .iter_mut()
        .find(|layer| {
            layer.name == TERMINAL_COMMAND_LIVE_OVERRIDE_LAYER
                && layer.scope == ConfigScope::LiveOverride
        })
    {
        layer.text = text.to_string();
    } else {
        service.integration.config_layers_mut().push(ConfigLayer {
            name: TERMINAL_COMMAND_LIVE_OVERRIDE_LAYER.to_string(),
            path: None,
            format: ConfigFormat::Toml,
            scope: ConfigScope::LiveOverride,
            trusted: true,
            text: text.to_string(),
        });
    }
}

/// Runs the runtime config command value operation for this subsystem.
///
/// The function keeps parsing, state changes, and error propagation in
/// the owning module so callers receive typed results instead of relying
/// on duplicated control-flow logic.
pub(crate) fn runtime_config_command_value(value: &str) -> ConfigMutationValue {
    match value {
        "true" => ConfigMutationValue::Boolean(true),
        "false" => ConfigMutationValue::Boolean(false),
        _ => value
            .parse::<i64>()
            .map(ConfigMutationValue::Integer)
            .unwrap_or_else(|_| ConfigMutationValue::String(value.to_string())),
    }
}

/// Runs the runtime option live mutable operation for this subsystem.
///
/// The function keeps parsing, state changes, and error propagation in
/// the owning module so callers receive typed results instead of relying
/// on duplicated control-flow logic.
pub(crate) fn runtime_option_live_mutable(path: &str) -> bool {
    path.starts_with("mcp_servers.")
        || path.starts_with("agents.auto_sizing.")
        || path.starts_with("theme.aliases.")
        || path.starts_with("theme.colors.")
        || matches!(
            path,
            "history.lines"
                | "history.rotate_lines"
                | "history.saved_sessions_limit"
                | "history.saved_sessions_retention_days"
                | "agents.max_concurrent_agents"
                | "agents.max_queued_turns"
                | "agents.max_queued_bytes"
                | "agents.max_root_subagents"
                | "agents.max_subagents_per_subagent"
                | "agents.max_depth"
                | "agents.enabled_actions"
                | "agents.compaction_mode"
                | "agents.compaction_raw_retention_percent"
                | "agents.routing"
                | "agents.active_turn_sleep_inhibition"
                | "agents.action_failure_retry_limit"
                | "agents.maap_repair_attempt_limit"
                | "agents.provider_error_retry_limit"
                | "agents.provider_error_retry_unlimited"
                | "agents.turn_timeout_ms"
                | "agents.loop_limit"
                | "agents.peer_message_loop_limit"
                | "agents.shell_only"
                | "agents.subagent_placement"
                | "agents.subagent_wait_policy"
                | "agents.name_mode"
                | "frames.window.enabled"
                | "frames.window.template"
                | "frames.window.right_status"
                | "frames.window.position"
                | "frames.window.style"
                | "frames.window.visible_fields"
                | "frames.pane.enabled"
                | "frames.pane.template"
                | "frames.pane.position"
                | "frames.pane.style"
                | "frames.pane.visible_fields"
                | "terminal.term"
                | "terminal.profile"
                | "terminal.pane_spawn_directory"
                | "terminal.pane_spawn_view"
                | "terminal.cursor_style"
                | "terminal.cursor_blink"
                | "terminal.cursor_blink_interval_ms"
                | "terminal.emoji_width"
                | "terminal.reduced_motion"
                | "terminal.streaming_output"
                | "terminal.agent_log_timestamps"
                | "terminal.agent_log_timestamp_format"
                | "terminal.resize_debounce_ms"
                | "terminal.render_rate_limit_fps"
                | "terminal.shell_output_preview_lines"
                | "terminal.true_color"
                | "terminal.mouse"
                | "terminal.clipboard"
                | "terminal.bracketed_paste"
                | "terminal.focus_events"
                | "terminal.alternate_screen"
                | "theme.active"
                | "permissions.preset"
                | "permissions.approval_policy"
                | "permissions.bypass_mode"
                | "permissions.network_policy"
                | "permissions.destructive_action_policy"
                | "instructions.max_bytes"
                | "instructions.include_hidden_directories"
                | "instructions.on_truncation"
        )
}
