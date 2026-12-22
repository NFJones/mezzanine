//! Config Validation implementation.
//!
//! This module owns the config validation boundary for Mezzanine. It keeps related
//! state transitions and helper routines localized so neighboring modules
//! interact through typed APIs instead of duplicating subsystem details.

#[cfg(test)]
use super::write_private_config_file_async;
use super::{
    BTreeMap, CURRENT_CONFIG_SCHEMA_VERSION, ConfigBatchMutationPlan, ConfigDiagnostic,
    ConfigFormat, ConfigLayer, ConfigMutation, ConfigMutationPlan, ConfigScope, ConfigValidation,
    ConfigValue, EffectiveConfig, MezError, Path, Result, extract_config_values,
    format_diagnostics, fs, parse_config_schema_version,
};
use mez_mux::theme::{DEFAULT_UI_THEME_NAME, builtin_ui_theme_definition};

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
        super::publish_private_config_file(path, Some(Some(&text)), Some(&plan.text))?;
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
#[cfg(test)]
pub fn persist_config_text(path: &Path, scope: ConfigScope, text: &str) -> Result<()> {
    persist_config_replacement(path, scope, text, None)
}

/// Validates a replacement and publishes it only over the observed file.
pub(crate) fn persist_config_text_from_preimage(
    path: &Path,
    scope: ConfigScope,
    text: &str,
    previous: Option<&str>,
) -> Result<()> {
    persist_config_replacement(path, scope, text, Some(previous))
}

fn persist_config_replacement(
    path: &Path,
    scope: ConfigScope,
    text: &str,
    previous: Option<Option<&str>>,
) -> Result<()> {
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
    super::publish_private_config_file(path, previous, Some(&text))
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

/// Runs the compose effective config operation for this subsystem.
///
/// The function keeps parsing, state changes, and error propagation in
/// the owning module so callers receive typed results instead of relying
/// on duplicated control-flow logic.
pub fn compose_effective_config(layers: &[ConfigLayer]) -> Result<EffectiveConfig> {
    compose_effective_config_with_validation(layers, |_, layer| {
        validate_config_text(layer.format, &layer.text, layer.scope)
    })
}

/// Builds the flat view, letting a caller retain validation artifacts for the
/// same trusted layers. Pending-trust layers never enter this callback.
pub(crate) fn compose_effective_config_with_validation(
    layers: &[ConfigLayer],
    mut validate: impl FnMut(usize, &ConfigLayer) -> ConfigValidation,
) -> Result<EffectiveConfig> {
    let mut values = BTreeMap::new();
    let mut diagnostics = Vec::new();
    let mut applied_layers = Vec::new();
    let mut skipped_layers = Vec::new();

    for (index, layer) in layers.iter().enumerate() {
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

        let validation = validate(index, layer);
        if !validation.valid {
            return Err(MezError::config(format!(
                "configuration layer `{}` is invalid: {}",
                layer.name,
                format_diagnostics(&validation.diagnostics)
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

/// Reports whether one session-title policy name is supported.
fn session_title_policy_is_valid(value: &str) -> bool {
    crate::session_title::SessionTitlePolicy::parse(value).is_some()
}

/// Build a validated text update for a conservative set or unset operation.
///
/// The document rules live in `mez-config`; this boundary keeps the product
/// error type and the session-title policy fact the leaf cannot know.
pub fn plan_config_mutation(
    format: ConfigFormat,
    text: &str,
    scope: ConfigScope,
    mutation: ConfigMutation,
) -> Result<ConfigMutationPlan> {
    mez_config::document::plan_config_mutation(
        format,
        text,
        scope,
        mutation,
        session_title_policy_is_valid,
    )
    .map_err(MezError::from)
}

/// Builds one validated final document from an ordered mutation batch.
pub fn plan_config_mutations(
    format: ConfigFormat,
    text: &str,
    scope: ConfigScope,
    mutations: Vec<ConfigMutation>,
) -> Result<ConfigBatchMutationPlan> {
    mez_config::document::plan_config_mutations(
        format,
        text,
        scope,
        mutations,
        session_title_policy_is_valid,
    )
    .map_err(MezError::from)
}

/// Validates supported config text and reports bounded diagnostics.
pub fn validate_config_text(
    format: ConfigFormat,
    text: &str,
    scope: ConfigScope,
) -> ConfigValidation {
    mez_config::document::validate_config_text(format, text, scope, session_title_policy_is_valid)
}

/// Validates a layer and retains its normalized document for runtime merging.
pub(crate) fn validate_config_text_with_document(
    format: ConfigFormat,
    text: &str,
    scope: ConfigScope,
) -> (ConfigValidation, Option<Result<serde_json::Value>>) {
    let (validation, document) = mez_config::document::validate_config_text_with_document(
        format,
        text,
        scope,
        session_title_policy_is_valid,
    );
    (
        validation,
        document.map(|document| document.map_err(MezError::from)),
    )
}

/// Ensures project-overlay writes declare the current schema version.
fn materialize_project_overlay_schema_version(format: ConfigFormat, text: &str) -> Result<String> {
    mez_config::document::materialize_project_overlay_schema_version(format, text)
        .map_err(MezError::from)
}
