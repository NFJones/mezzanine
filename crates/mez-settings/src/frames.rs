//! Pure frame, pane-status and keybinding settings rules.
//!
//! These rules turn already-materialized configuration values into typed frame,
//! pane-status and keybinding settings. Trusted discovery, live apply and
//! terminal ownership stay with the product.

use mez_mux::input::{KeyChord, KeyCode};

/// Carries one configured command binding for a named runtime command.
///
/// The type keeps related data explicit so callers can inspect and move
/// structured runtime state without parsing display text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuntimeCommandBinding {
    /// Configured key chord notation for this binding.
    pub notation: String,
    /// Configured command target for this binding.
    pub command: String,
    /// Exact configuration layer that supplied the binding.
    pub source_layer: String,
}

/// Returns the canonical key-chord notation for one configured binding chord.
pub fn key_chord_notation(chord: KeyChord) -> String {
    if chord.code == KeyCode::Char('+')
        && chord.modifiers.alt
        && !chord.modifiers.ctrl
        && !chord.modifiers.shift
    {
        return "A-S-=".to_string();
    }
    let mut notation = String::new();
    if chord.modifiers.ctrl {
        notation.push_str("C-");
    }
    if chord.modifiers.alt {
        notation.push_str("A-");
    }
    if chord.modifiers.shift {
        notation.push_str("S-");
    }
    notation.push_str(
        match chord.code {
            KeyCode::Char(' ') => "Space".to_string(),
            KeyCode::Char(ch) => ch.to_string(),
            KeyCode::Up => "Up".to_string(),
            KeyCode::Down => "Down".to_string(),
            KeyCode::Left => "Left".to_string(),
            KeyCode::Right => "Right".to_string(),
            KeyCode::PageUp => "PageUp".to_string(),
            KeyCode::PageDown => "PageDown".to_string(),
            KeyCode::Home => "Home".to_string(),
            KeyCode::End => "End".to_string(),
        }
        .as_str(),
    );
    notation
}

// ---- Frame, pane-template and keybinding materialization ----
//
// These rules read only an already-decoded JSON document; provenance-aware
// materialization stays with the document crate.

use mez_mux::input::{ConfigurableKeyAction, KeyBindings, classify_prefix_binding};
use mez_mux::presentation::{TerminalFramePosition, TerminalFrameStyle};
use serde_json::Value;
use std::collections::BTreeMap;

use crate::MezSettingsError as MezError;
use crate::Result;
use crate::key_preset::runtime_active_key_preset;

pub fn runtime_pane_frames_enabled_from_config(root: &Value) -> Result<bool> {
    let Some(frames) = runtime_json_object(root, "frames") else {
        return Ok(true);
    };
    let Some(pane) = frames.get("pane").and_then(Value::as_object) else {
        return Ok(true);
    };
    let Some(value) = pane.get("enabled") else {
        return Ok(true);
    };
    value
        .as_bool()
        .ok_or_else(|| MezError::config("frames.pane.enabled must be a boolean"))
}

/// Runs the runtime window frames enabled from config operation for this subsystem.
///
/// The function keeps parsing, state changes, and error propagation in
/// the owning module so callers receive typed results instead of relying
/// on duplicated control-flow logic.
pub fn runtime_window_frames_enabled_from_config(root: &Value) -> Result<bool> {
    let Some(frames) = runtime_json_object(root, "frames") else {
        return Ok(true);
    };
    let Some(window) = frames.get("window").and_then(Value::as_object) else {
        return Ok(true);
    };
    let Some(value) = window.get("enabled") else {
        return Ok(true);
    };
    value
        .as_bool()
        .ok_or_else(|| MezError::config("frames.window.enabled must be a boolean"))
}

/// Runs the runtime window frame template from config operation for this subsystem.
///
/// The function keeps parsing, state changes, and error propagation in
/// the owning module so callers receive typed results instead of relying
/// on duplicated control-flow logic.
pub fn runtime_window_frame_template_from_config(root: &Value) -> Result<String> {
    runtime_frame_template_from_config(
        root,
        "window",
        crate::pane_status::DEFAULT_WINDOW_FRAME_TEMPLATE,
        crate::pane_status::DEFAULT_WINDOW_FRAME_VISIBLE_FIELDS,
    )
}

/// Runs the runtime window frame right status template from config operation for this subsystem.
///
/// The function keeps parsing, state changes, and error propagation in
/// the owning module so callers receive typed results instead of relying
/// on duplicated control-flow logic.
pub fn runtime_window_frame_right_status_template_from_config(root: &Value) -> Result<String> {
    let Some(frames) = runtime_json_object(root, "frames") else {
        return Ok(crate::pane_status::DEFAULT_WINDOW_FRAME_RIGHT_STATUS_TEMPLATE.to_string());
    };
    let Some(window) = frames.get("window").and_then(Value::as_object) else {
        return Ok(crate::pane_status::DEFAULT_WINDOW_FRAME_RIGHT_STATUS_TEMPLATE.to_string());
    };
    let Some(value) = window.get("right_status") else {
        return Ok(crate::pane_status::DEFAULT_WINDOW_FRAME_RIGHT_STATUS_TEMPLATE.to_string());
    };
    value
        .as_str()
        .map(ToOwned::to_owned)
        .ok_or_else(|| MezError::config("frames.window.right_status must be a string"))
}

/// Runs the runtime pane frame template from config operation for this subsystem.
///
/// The function keeps parsing, state changes, and error propagation in
/// the owning module so callers receive typed results instead of relying
/// on duplicated control-flow logic.
pub fn runtime_pane_frame_template_from_config(root: &Value) -> Result<String> {
    runtime_frame_template_from_config(
        root,
        "pane",
        crate::pane_status::DEFAULT_PANE_FRAME_TEMPLATE,
        crate::pane_status::DEFAULT_PANE_FRAME_VISIBLE_FIELDS,
    )
}

/// Parses pane-status rails and named built-in pill definitions.
///
/// The complete value is built before runtime presentation settings are
pub fn runtime_window_frame_position_from_config(root: &Value) -> Result<TerminalFramePosition> {
    runtime_frame_position_from_config(root, "window", TerminalFramePosition::Bottom)
}

/// Runs the runtime pane frame position from config operation for this subsystem.
///
/// The function keeps parsing, state changes, and error propagation in
/// the owning module so callers receive typed results instead of relying
/// on duplicated control-flow logic.
pub fn runtime_pane_frame_position_from_config(root: &Value) -> Result<TerminalFramePosition> {
    runtime_frame_position_from_config(root, "pane", TerminalFramePosition::Top)
}

/// Runs the runtime window frame style from config operation for this subsystem.
///
/// The function keeps parsing, state changes, and error propagation in
/// the owning module so callers receive typed results instead of relying
/// on duplicated control-flow logic.
pub fn runtime_window_frame_style_from_config(root: &Value) -> Result<TerminalFrameStyle> {
    runtime_frame_style_from_config(root, "window")
}

/// Runs the runtime pane frame style from config operation for this subsystem.
///
/// The function keeps parsing, state changes, and error propagation in
/// the owning module so callers receive typed results instead of relying
/// on duplicated control-flow logic.
pub fn runtime_pane_frame_style_from_config(root: &Value) -> Result<TerminalFrameStyle> {
    runtime_frame_style_from_config(root, "pane")
}

/// Runs the runtime window frame visible fields from config operation for this subsystem.
///
/// The function keeps parsing, state changes, and error propagation in
/// the owning module so callers receive typed results instead of relying
/// on duplicated control-flow logic.
pub fn runtime_window_frame_visible_fields_from_config(root: &Value) -> Result<Vec<String>> {
    runtime_frame_visible_fields_from_config(
        root,
        "window",
        crate::pane_status::DEFAULT_WINDOW_FRAME_VISIBLE_FIELDS,
    )
}

/// Runs the runtime pane frame visible fields from config operation for this subsystem.
///
/// The function keeps parsing, state changes, and error propagation in
/// the owning module so callers receive typed results instead of relying
/// on duplicated control-flow logic.
pub fn runtime_pane_frame_visible_fields_from_config(root: &Value) -> Result<Vec<String>> {
    runtime_frame_visible_fields_from_config(
        root,
        "pane",
        crate::pane_status::DEFAULT_PANE_FRAME_VISIBLE_FIELDS,
    )
}

/// Runs the runtime frame template from config operation for this subsystem.
///
/// The function keeps parsing, state changes, and error propagation in
/// the owning module so callers receive typed results instead of relying
/// on duplicated control-flow logic.
fn runtime_frame_template_from_config(
    root: &Value,
    target: &str,
    default_template: &str,
    default_visible_fields: &[&str],
) -> Result<String> {
    let Some(frames) = runtime_json_object(root, "frames") else {
        return Ok(default_template.to_string());
    };
    let Some(frame) = frames.get(target).and_then(Value::as_object) else {
        return Ok(default_template.to_string());
    };
    if let Some(value) = frame.get("template") {
        let Some(template) = value.as_str() else {
            return Err(MezError::config(format!(
                "frames.{target}.template must be a string"
            )));
        };
        if !template.is_empty() {
            return Ok(template.to_string());
        }
    }
    let visible_fields =
        runtime_frame_visible_fields_from_config(root, target, default_visible_fields)?;
    Ok(frame_template_from_visible_fields(&visible_fields))
}

/// Runs the runtime frame position from config operation for this subsystem.
///
/// The function keeps parsing, state changes, and error propagation in
/// the owning module so callers receive typed results instead of relying
/// on duplicated control-flow logic.
fn runtime_frame_position_from_config(
    root: &Value,
    target: &str,
    default: TerminalFramePosition,
) -> Result<TerminalFramePosition> {
    let Some(frames) = runtime_json_object(root, "frames") else {
        return Ok(default);
    };
    let Some(frame) = frames.get(target).and_then(Value::as_object) else {
        return Ok(default);
    };
    let Some(value) = frame.get("position") else {
        return Ok(default);
    };
    let Some(position) = runtime_json_string(Some(value)) else {
        return Err(MezError::config(format!(
            "frames.{target}.position must be a string"
        )));
    };
    match position {
        "top" | "border" => Ok(TerminalFramePosition::Top),
        "bottom" => Ok(TerminalFramePosition::Bottom),
        _ => Err(MezError::config(format!(
            "frames.{target}.position must be top, bottom, or border"
        ))),
    }
}

/// Runs the runtime frame style from config operation for this subsystem.
///
/// The function keeps parsing, state changes, and error propagation in
/// the owning module so callers receive typed results instead of relying
/// on duplicated control-flow logic.
fn runtime_frame_style_from_config(root: &Value, target: &str) -> Result<TerminalFrameStyle> {
    let Some(frames) = runtime_json_object(root, "frames") else {
        return Ok(TerminalFrameStyle::Default);
    };
    let Some(frame) = frames.get(target).and_then(Value::as_object) else {
        return Ok(TerminalFrameStyle::Default);
    };
    let Some(value) = frame.get("style") else {
        return Ok(TerminalFrameStyle::Default);
    };
    let Some(style) = runtime_json_string(Some(value)) else {
        return Err(MezError::config(format!(
            "frames.{target}.style must be a string"
        )));
    };
    match style {
        "default" => Ok(TerminalFrameStyle::Default),
        "bold" => Ok(TerminalFrameStyle::Bold),
        "underline" => Ok(TerminalFrameStyle::Underline),
        "inverse" | "reverse" => Ok(TerminalFrameStyle::Inverse),
        _ => Err(MezError::config(format!(
            "frames.{target}.style must be default, bold, underline, or inverse"
        ))),
    }
}

/// Runs the runtime frame visible fields from config operation for this subsystem.
///
/// The function keeps parsing, state changes, and error propagation in
/// the owning module so callers receive typed results instead of relying
/// on duplicated control-flow logic.
fn runtime_frame_visible_fields_from_config(
    root: &Value,
    target: &str,
    default_visible_fields: &[&str],
) -> Result<Vec<String>> {
    let Some(frames) = runtime_json_object(root, "frames") else {
        return Ok(default_visible_fields
            .iter()
            .map(|field| (*field).to_string())
            .collect());
    };
    let Some(frame) = frames.get(target).and_then(Value::as_object) else {
        return Ok(default_visible_fields
            .iter()
            .map(|field| (*field).to_string())
            .collect());
    };
    let fields = runtime_json_string_array(frame.get("visible_fields"))?.unwrap_or_else(|| {
        default_visible_fields
            .iter()
            .map(|field| (*field).to_string())
            .collect()
    });
    Ok(fields)
}

/// Runs the frame template from visible fields operation for this subsystem.
///
/// The function keeps parsing, state changes, and error propagation in
/// the owning module so callers receive typed results instead of relying
/// on duplicated control-flow logic.
fn frame_template_from_visible_fields(fields: &[String]) -> String {
    fields
        .iter()
        .map(|field| format!("#{{{field}}}"))
        .collect::<Vec<_>>()
        .join(" ")
}

/// Runs the runtime key bindings from config operation for this subsystem.
///
/// The function keeps parsing, state changes, and error propagation in
/// the owning module so callers receive typed results instead of relying
/// on duplicated control-flow logic.
pub fn runtime_key_bindings_from_config(root: &Value) -> Result<KeyBindings> {
    let (_, mut bindings, _) = runtime_active_key_preset(root)?;
    let Some(keys) = runtime_json_object(root, "keys") else {
        return Ok(bindings);
    };
    bindings.escape = runtime_key_binding_value(keys, "escape", bindings.escape)?;
    bindings.split_vertical =
        runtime_optional_key_binding_value(keys, "split_vertical", bindings.split_vertical)?;
    bindings.split_horizontal =
        runtime_optional_key_binding_value(keys, "split_horizontal", bindings.split_horizontal)?;
    bindings.new_window =
        runtime_optional_key_binding_value(keys, "new_window", bindings.new_window)?;
    bindings.new_group = runtime_optional_key_binding_value(keys, "new_group", bindings.new_group)?;
    bindings.agent_shell =
        runtime_optional_key_binding_value(keys, "agent_shell", bindings.agent_shell)?;
    bindings.edit_prompt =
        runtime_optional_key_binding_value(keys, "edit_prompt", bindings.edit_prompt)?;
    bindings.focus_up = runtime_optional_key_binding_value(keys, "focus_up", bindings.focus_up)?;
    bindings.focus_down =
        runtime_optional_key_binding_value(keys, "focus_down", bindings.focus_down)?;
    bindings.focus_left =
        runtime_optional_key_binding_value(keys, "focus_left", bindings.focus_left)?;
    bindings.focus_right =
        runtime_optional_key_binding_value(keys, "focus_right", bindings.focus_right)?;
    bindings.focus_previous_window = runtime_optional_key_binding_value(
        keys,
        "focus_previous_window",
        bindings.focus_previous_window,
    )?;
    bindings.focus_next_window =
        runtime_optional_key_binding_value(keys, "focus_next_window", bindings.focus_next_window)?;
    bindings.focus_previous_group = runtime_optional_key_binding_value(
        keys,
        "focus_previous_group",
        bindings.focus_previous_group,
    )?;
    bindings.focus_next_group =
        runtime_optional_key_binding_value(keys, "focus_next_group", bindings.focus_next_group)?;
    for action in ConfigurableKeyAction::ALL {
        if keys.contains_key(action.config_field()) {
            bindings.replace_default_prefix_action(action);
        }
    }
    Ok(bindings)
}

/// Runs the runtime key binding value operation for this subsystem.
///
/// The function keeps parsing, state changes, and error propagation in
/// the owning module so callers receive typed results instead of relying
/// on duplicated control-flow logic.
pub fn runtime_key_binding_value(
    keys: &serde_json::Map<String, Value>,
    field: &str,
    default: KeyChord,
) -> Result<KeyChord> {
    let Some(value) = keys.get(field) else {
        return Ok(default);
    };
    let Some(notation) = value.as_str() else {
        return Err(MezError::config(format!("keys.{field} must be a string")));
    };
    KeyChord::parse(notation)
        .map_err(|error| MezError::config(format!("keys.{field} is invalid: {error}")))
}

/// Reads an optional direct key binding from effective configuration.
///
/// Missing fields keep the generated default. A string configures the direct
/// binding, while `null` disables it explicitly.
///
/// # Parameters
/// - `keys`: The effective `[keys]` object.
/// - `field`: The direct binding field name.
/// - `default`: The generated default binding state.
pub fn runtime_optional_key_binding_value(
    keys: &serde_json::Map<String, Value>,
    field: &str,
    default: Option<KeyChord>,
) -> Result<Option<KeyChord>> {
    let Some(value) = keys.get(field) else {
        return Ok(default);
    };
    if value.is_null() {
        return Ok(None);
    }
    let Some(notation) = value.as_str() else {
        return Err(MezError::config(format!(
            "keys.{field} must be a string or null"
        )));
    };
    KeyChord::parse(notation)
        .map(Some)
        .map_err(|error| MezError::config(format!("keys.{field} is invalid: {error}")))
}

/// Runs the runtime command bindings from effective operation for this subsystem.
///
/// The function keeps parsing, state changes, and error propagation in
/// the owning module so callers receive typed results instead of relying
pub fn runtime_validate_key_binding_collisions(
    bindings: &KeyBindings,
    command_bindings: &BTreeMap<KeyChord, RuntimeCommandBinding>,
) -> Result<()> {
    let Some(edit_prompt) = bindings.edit_prompt else {
        return Ok(());
    };
    let mut bindings_without_edit_prompt = bindings.clone();
    bindings_without_edit_prompt.edit_prompt = None;
    if classify_prefix_binding(edit_prompt, &bindings_without_edit_prompt).is_some() {
        return Err(MezError::config(
            "keys.edit_prompt conflicts with a built-in prefix binding",
        ));
    }
    if command_bindings.contains_key(&edit_prompt) {
        return Err(MezError::config(
            "keys.edit_prompt conflicts with a configured prefix command binding",
        ));
    }
    Ok(())
}

/// Runs the runtime chord from binding config key operation for this subsystem.
///
/// The function keeps parsing, state changes, and error propagation in
/// the owning module so callers receive typed results instead of relying
/// on duplicated control-flow logic.
pub fn runtime_chord_from_binding_config_key(config_key: &str) -> Result<(KeyChord, String)> {
    let notation = if let Some(encoded) = config_key.strip_prefix("key_") {
        runtime_decode_binding_config_key(encoded)?
    } else {
        config_key.to_string()
    };
    let chord = KeyChord::parse(&notation).map_err(|error| {
        MezError::config(format!(
            "keys.command_bindings.{config_key} is not a valid key binding: {error}"
        ))
    })?;
    Ok((chord, key_chord_notation(chord)))
}

/// Runs the runtime decode binding config key operation for this subsystem.
///
/// The function keeps parsing, state changes, and error propagation in
/// the owning module so callers receive typed results instead of relying
/// on duplicated control-flow logic.
pub fn runtime_decode_binding_config_key(encoded: &str) -> Result<String> {
    if encoded.is_empty() {
        return Err(MezError::config("encoded key binding must not be empty"));
    }
    let mut bytes = Vec::new();
    for segment in encoded.split('_') {
        if segment.len() != 2 {
            return Err(MezError::config("encoded key binding segment is invalid"));
        }
        let byte = u8::from_str_radix(segment, 16)
            .map_err(|_| MezError::config("encoded key binding segment is not hexadecimal"))?;
        bytes.push(byte);
    }
    String::from_utf8(bytes).map_err(|_| MezError::config("encoded key binding is not valid UTF-8"))
}
pub fn runtime_json_object<'a>(
    value: &'a Value,
    field: &str,
) -> Option<&'a serde_json::Map<String, Value>> {
    value.get(field).and_then(Value::as_object)
}

/// Returns one non-empty string field from a decoded configuration document.
pub fn runtime_json_string(value: Option<&Value>) -> Option<&str> {
    value
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
}

/// Returns one bounded string array field without per-item coercion.
pub fn runtime_json_string_array(value: Option<&Value>) -> Result<Option<Vec<String>>> {
    let Some(value) = value else {
        return Ok(None);
    };
    let array = value
        .as_array()
        .ok_or_else(|| MezError::config("configuration value must be an array of strings"))?;
    let mut output = Vec::with_capacity(array.len());
    for item in array {
        let Some(item) = item.as_str() else {
            return Err(MezError::config(
                "configuration array values must all be strings",
            ));
        };
        output.push(item.to_string());
    }
    Ok(Some(output))
}
