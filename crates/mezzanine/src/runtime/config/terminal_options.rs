//! Runtime terminal and history option readers.
//!
//! This module owns history, terminal identity, cursor, timing, clipboard,
//! and host-clipboard option materialization from the effective runtime
//! configuration value. Keeping these readers together separates terminal
//! live-option parsing from frame, agent, permission, provider, and hook
//! config domains.

use serde_json::Value;
use std::time::Duration;

use crate::error::{MezError, Result};
use crate::host::terminal::{
    DEFAULT_AGENT_WRAP_COLUMN_CAP, DEFAULT_HOST_CLIPBOARD_READ_MAX_BYTES,
    DEFAULT_HOST_CLIPBOARD_READ_TIMEOUT, HostClipboard, HostClipboardCommand,
};
use crate::storage::transcript::{
    DEFAULT_SAVED_AGENT_SESSION_LIMIT, DEFAULT_SAVED_AGENT_SESSION_RETENTION_DAYS,
    SavedSessionRetentionPolicy,
};
use mez_mux::clipboard::ClipboardPolicy;
use mez_mux::presentation::TerminalCursorStyle;
use mez_terminal::{
    DEFAULT_HISTORY_LIMIT, DEFAULT_HISTORY_ROTATE_LINES, DEFAULT_PANE_TERM, TerminalEmojiWidth,
};

use super::{runtime_json_object, runtime_json_string, validate_runtime_terminal_term};

/// Selects the starting directory for ordinary pane creation when the caller
/// does not provide one explicitly.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PaneSpawnDirectoryPolicy {
    /// Start new panes in the user's usable home directory.
    Home,
    /// Start new panes in the source pane's tracked directory when usable.
    SameDirectory,
}

/// Reads the configured implicit pane-spawn directory policy.
pub(crate) fn runtime_pane_spawn_directory_policy_from_config(
    root: &Value,
) -> Result<PaneSpawnDirectoryPolicy> {
    let Some(terminal) = runtime_json_object(root, "terminal") else {
        return Ok(PaneSpawnDirectoryPolicy::Home);
    };
    let Some(value) = terminal.get("pane_spawn_directory") else {
        return Ok(PaneSpawnDirectoryPolicy::Home);
    };
    let Some(policy) = runtime_json_string(Some(value)) else {
        return Err(MezError::config(
            "terminal.pane_spawn_directory must be a string",
        ));
    };
    match policy {
        "home" => Ok(PaneSpawnDirectoryPolicy::Home),
        "same-directory" => Ok(PaneSpawnDirectoryPolicy::SameDirectory),
        _ => Err(MezError::config(
            "terminal.pane_spawn_directory must be home or same-directory",
        )),
    }
}

/// Selects the surface shown after an ordinary pane process is created.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PaneSpawnViewPolicy {
    /// Leave the retained process shell visible.
    Shell,
    /// Enter the pane-local agent shell after retaining the process shell.
    Agent,
}

/// Groups the policies applied only to future ordinary pane creation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct PaneSpawnPolicy {
    /// Starting-directory behavior when creation omits an explicit directory.
    pub(crate) directory: PaneSpawnDirectoryPolicy,
    /// Surface shown after the retained process shell has started.
    pub(crate) view: PaneSpawnViewPolicy,
}

impl Default for PaneSpawnPolicy {
    fn default() -> Self {
        Self {
            directory: PaneSpawnDirectoryPolicy::Home,
            view: PaneSpawnViewPolicy::Shell,
        }
    }
}

/// Reads the configured initial surface policy for ordinary pane creation.
pub(crate) fn runtime_pane_spawn_view_policy_from_config(
    root: &Value,
) -> Result<PaneSpawnViewPolicy> {
    let Some(terminal) = runtime_json_object(root, "terminal") else {
        return Ok(PaneSpawnViewPolicy::Shell);
    };
    let Some(value) = terminal.get("pane_spawn_view") else {
        return Ok(PaneSpawnViewPolicy::Shell);
    };
    let Some(policy) = runtime_json_string(Some(value)) else {
        return Err(MezError::config(
            "terminal.pane_spawn_view must be a string",
        ));
    };
    match policy {
        "shell" => Ok(PaneSpawnViewPolicy::Shell),
        "agent" => Ok(PaneSpawnViewPolicy::Agent),
        _ => Err(MezError::config(
            "terminal.pane_spawn_view must be shell or agent",
        )),
    }
}

/// Runs the runtime history limit from config operation for this subsystem.
///
/// The function keeps parsing, state changes, and error propagation in
/// the owning module so callers receive typed results instead of relying
/// on duplicated control-flow logic.
pub(crate) fn runtime_history_limit_from_config(root: &Value) -> Result<usize> {
    let Some(history) = runtime_json_object(root, "history") else {
        return Ok(DEFAULT_HISTORY_LIMIT);
    };
    let Some(value) = history.get("lines") else {
        return Ok(DEFAULT_HISTORY_LIMIT);
    };
    let Some(limit) = value.as_u64() else {
        return Err(MezError::config("history.lines must be a positive integer"));
    };
    let limit = usize::try_from(limit)
        .map_err(|_| MezError::config("history.lines is too large for this platform"))?;
    if limit == 0 {
        return Err(MezError::config("history.lines must be greater than zero"));
    }
    Ok(limit)
}

/// Reads the configured active saved-conversation retention policy.
pub(crate) fn runtime_saved_session_retention_policy_from_config(
    root: &Value,
) -> Result<SavedSessionRetentionPolicy> {
    let Some(history) = runtime_json_object(root, "history") else {
        return Ok(SavedSessionRetentionPolicy {
            max_active_sessions: DEFAULT_SAVED_AGENT_SESSION_LIMIT,
            retention_days: DEFAULT_SAVED_AGENT_SESSION_RETENTION_DAYS,
        });
    };
    let max_active_sessions = match history.get("saved_sessions_limit") {
        Some(value) => parse_positive_saved_session_usize(value, "history.saved_sessions_limit")?,
        None => DEFAULT_SAVED_AGENT_SESSION_LIMIT,
    };
    let retention_days = match history.get("saved_sessions_retention_days") {
        Some(value) => {
            parse_positive_saved_session_u64(value, "history.saved_sessions_retention_days")?
        }
        None => DEFAULT_SAVED_AGENT_SESSION_RETENTION_DAYS,
    };
    Ok(SavedSessionRetentionPolicy {
        max_active_sessions,
        retention_days,
    })
}

/// Parses one positive platform-sized saved-session setting.
fn parse_positive_saved_session_usize(value: &Value, path: &str) -> Result<usize> {
    let value = parse_positive_saved_session_u64(value, path)?;
    usize::try_from(value)
        .map_err(|_| MezError::config(format!("{path} is too large for this platform")))
}

/// Parses one positive unsigned saved-session setting.
fn parse_positive_saved_session_u64(value: &Value, path: &str) -> Result<u64> {
    let Some(value) = value.as_u64() else {
        return Err(MezError::config(format!(
            "{path} must be a positive integer"
        )));
    };
    if value == 0 {
        return Err(MezError::config(format!(
            "{path} must be greater than zero"
        )));
    }
    Ok(value)
}

/// Reads the configured terminal history overflow rotation batch.
pub(crate) fn runtime_history_rotate_lines_from_config(root: &Value) -> Result<usize> {
    let Some(history) = runtime_json_object(root, "history") else {
        return Ok(DEFAULT_HISTORY_ROTATE_LINES);
    };
    let Some(value) = history.get("rotate_lines") else {
        return Ok(DEFAULT_HISTORY_ROTATE_LINES);
    };
    let Some(rotate_lines) = value.as_u64() else {
        return Err(MezError::config(
            "history.rotate_lines must be a positive integer",
        ));
    };
    let rotate_lines = usize::try_from(rotate_lines)
        .map_err(|_| MezError::config("history.rotate_lines is too large for this platform"))?;
    if rotate_lines == 0 {
        return Err(MezError::config(
            "history.rotate_lines must be greater than zero",
        ));
    }
    Ok(rotate_lines)
}

/// Runs the runtime terminal term from config operation for this subsystem.
///
/// The function keeps parsing, state changes, and error propagation in
/// the owning module so callers receive typed results instead of relying
/// on duplicated control-flow logic.
pub(crate) fn runtime_terminal_term_from_config(root: &Value) -> Result<String> {
    let Some(terminal) = runtime_json_object(root, "terminal") else {
        return Ok(DEFAULT_PANE_TERM.to_string());
    };
    let Some(value) = terminal.get("term") else {
        return Ok(DEFAULT_PANE_TERM.to_string());
    };
    let Some(term) = runtime_json_string(Some(value)) else {
        return Err(MezError::config("terminal.term must be a string"));
    };
    validate_runtime_terminal_term(term)?;
    Ok(term.to_string())
}

/// Runs the runtime terminal cursor style from config operation for this subsystem.
///
/// The function keeps parsing, state changes, and error propagation in
/// the owning module so callers receive typed results instead of relying
/// on duplicated control-flow logic.
pub(crate) fn runtime_terminal_cursor_style_from_config(
    root: &Value,
) -> Result<TerminalCursorStyle> {
    let Some(terminal) = runtime_json_object(root, "terminal") else {
        return Ok(TerminalCursorStyle::Block);
    };
    let Some(value) = terminal.get("cursor_style") else {
        return Ok(TerminalCursorStyle::Block);
    };
    let Some(style) = runtime_json_string(Some(value)) else {
        return Err(MezError::config("terminal.cursor_style must be a string"));
    };
    match style {
        "block" => Ok(TerminalCursorStyle::Block),
        "underline" => Ok(TerminalCursorStyle::Underline),
        "bar" => Ok(TerminalCursorStyle::Bar),
        _ => Err(MezError::config(
            "terminal.cursor_style must be block, underline, or bar",
        )),
    }
}

/// Runs the runtime terminal cursor blink from config operation for this subsystem.
///
/// The function keeps parsing, state changes, and error propagation in
/// the owning module so callers receive typed results instead of relying
/// on duplicated control-flow logic.
pub(crate) fn runtime_terminal_cursor_blink_from_config(root: &Value) -> Result<bool> {
    let Some(terminal) = runtime_json_object(root, "terminal") else {
        return Ok(false);
    };
    let Some(value) = terminal.get("cursor_blink") else {
        return Ok(false);
    };
    value
        .as_bool()
        .ok_or_else(|| MezError::config("terminal.cursor_blink must be a boolean"))
}

/// Runs the runtime terminal cursor blink interval ms from config operation for this subsystem.
///
/// The function keeps parsing, state changes, and error propagation in
/// the owning module so callers receive typed results instead of relying
/// on duplicated control-flow logic.
pub(crate) fn runtime_terminal_cursor_blink_interval_ms_from_config(root: &Value) -> Result<u64> {
    let Some(terminal) = runtime_json_object(root, "terminal") else {
        return Ok(500);
    };
    let Some(value) = terminal.get("cursor_blink_interval_ms") else {
        return Ok(500);
    };
    let Some(interval) = value.as_u64() else {
        return Err(MezError::config(
            "terminal.cursor_blink_interval_ms must be a positive integer",
        ));
    };
    if interval == 0 {
        return Err(MezError::config(
            "terminal.cursor_blink_interval_ms must be greater than zero",
        ));
    }
    Ok(interval)
}

/// Returns the configured emoji status-glyph width policy for terminal
/// measurement.
pub(crate) fn runtime_terminal_emoji_width_from_config(root: &Value) -> Result<TerminalEmojiWidth> {
    let Some(terminal) = runtime_json_object(root, "terminal") else {
        return Ok(TerminalEmojiWidth::Wide);
    };
    let Some(value) = terminal.get("emoji_width") else {
        return Ok(TerminalEmojiWidth::Wide);
    };
    let Some(emoji_width) = runtime_json_string(Some(value)) else {
        return Err(MezError::config("terminal.emoji_width must be a string"));
    };
    match emoji_width {
        "wide" => Ok(TerminalEmojiWidth::Wide),
        "narrow" => Ok(TerminalEmojiWidth::Narrow),
        _ => Err(MezError::config(
            "terminal.emoji_width must be wide or narrow",
        )),
    }
}

/// Runs the runtime terminal resize debounce ms from config operation for this subsystem.
///
/// The function keeps parsing, state changes, and error propagation in
/// the owning module so callers receive typed results instead of relying
/// on duplicated control-flow logic.
pub(crate) fn runtime_terminal_resize_debounce_ms_from_config(root: &Value) -> Result<u64> {
    let Some(terminal) = runtime_json_object(root, "terminal") else {
        return Ok(200);
    };
    let Some(value) = terminal.get("resize_debounce_ms") else {
        return Ok(200);
    };
    let Some(interval) = value.as_u64() else {
        return Err(MezError::config(
            "terminal.resize_debounce_ms must be a positive integer",
        ));
    };
    if interval == 0 {
        return Err(MezError::config(
            "terminal.resize_debounce_ms must be greater than zero",
        ));
    }
    Ok(interval)
}

/// Returns the configured attached-terminal render rate limit in frames per second.
pub(crate) fn runtime_terminal_render_rate_limit_fps_from_config(root: &Value) -> Result<u64> {
    let Some(terminal) = runtime_json_object(root, "terminal") else {
        return Ok(30);
    };
    let Some(value) = terminal.get("render_rate_limit_fps") else {
        return Ok(30);
    };
    value.as_u64().ok_or_else(|| {
        MezError::config("terminal.render_rate_limit_fps must be a non-negative integer")
    })
}

/// Returns the configured hidden shell-output preview visual-row tail count.
pub(crate) fn runtime_terminal_shell_output_preview_lines_from_config(
    root: &Value,
) -> Result<usize> {
    let Some(terminal) = runtime_json_object(root, "terminal") else {
        return Ok(5);
    };
    let Some(value) = terminal.get("shell_output_preview_lines") else {
        return Ok(5);
    };
    let Some(lines) = value.as_u64() else {
        return Err(MezError::config(
            "terminal.shell_output_preview_lines must be a positive integer",
        ));
    };
    if lines == 0 {
        return Err(MezError::config(
            "terminal.shell_output_preview_lines must be greater than zero",
        ));
    }
    usize::try_from(lines).map_err(|_| {
        MezError::config("terminal.shell_output_preview_lines is too large for this platform")
    })
}

/// Returns the configured maximum display width for Mezzanine-owned agent rows.
pub(crate) fn runtime_terminal_agent_wrap_column_cap_from_config(root: &Value) -> Result<usize> {
    let Some(terminal) = runtime_json_object(root, "terminal") else {
        return Ok(DEFAULT_AGENT_WRAP_COLUMN_CAP);
    };
    let Some(value) = terminal.get("agent_wrap_column_cap") else {
        return Ok(DEFAULT_AGENT_WRAP_COLUMN_CAP);
    };
    let Some(columns) = value.as_u64() else {
        return Err(MezError::config(
            "terminal.agent_wrap_column_cap must be a positive integer",
        ));
    };
    if columns == 0 {
        return Err(MezError::config(
            "terminal.agent_wrap_column_cap must be greater than zero",
        ));
    }
    usize::try_from(columns).map_err(|_| {
        MezError::config("terminal.agent_wrap_column_cap is too large for this platform")
    })
}

/// Returns whether optional terminal animations should render as static UI.
pub(crate) fn runtime_terminal_reduced_motion_from_config(root: &Value) -> Result<bool> {
    let Some(terminal) = runtime_json_object(root, "terminal") else {
        return Ok(false);
    };
    let Some(value) = terminal.get("reduced_motion") else {
        return Ok(false);
    };
    value
        .as_bool()
        .ok_or_else(|| MezError::config("terminal.reduced_motion must be true or false"))
}

/// Returns whether passive Mezzanine chrome is configured to be hidden.
pub(crate) fn runtime_terminal_zen_mode_from_config(root: &Value) -> Result<bool> {
    let Some(terminal) = runtime_json_object(root, "terminal") else {
        return Ok(false);
    };
    let Some(value) = terminal.get("zen_mode") else {
        return Ok(false);
    };
    value
        .as_bool()
        .ok_or_else(|| MezError::config("terminal.zen_mode must be true or false"))
}

/// Returns bounded focus-label milliseconds; zero disables transient labels.
/// Invalid types or values above one minute reject the configuration.
pub(crate) fn runtime_terminal_zen_focus_label_duration_ms_from_config(
    root: &Value,
) -> Result<u64> {
    let Some(value) = root
        .get("terminal")
        .and_then(|terminal| terminal.get("zen_focus_label_duration_ms"))
    else {
        return Ok(1000);
    };
    value
        .as_u64()
        .filter(|duration| *duration <= 60000)
        .ok_or_else(|| {
            MezError::config(
                "terminal.zen_focus_label_duration_ms must be an integer from 0 through 60000",
            )
        })
}

/// Parses the structured-log display setting. Missing values use the enabled
/// product default; non-boolean authored values fail before settings replacement.
pub(crate) fn runtime_terminal_agent_log_timestamps_from_config(root: &Value) -> Result<bool> {
    let Some(terminal) = runtime_json_object(root, "terminal") else {
        return Ok(true);
    };
    let Some(value) = terminal.get("agent_log_timestamps") else {
        return Ok(true);
    };
    value
        .as_bool()
        .ok_or_else(|| MezError::config("terminal.agent_log_timestamps must be true or false"))
}

#[cfg(test)]
#[test]
fn runtime_log_timestamp_setting_defaults_on_and_preserves_authored_booleans() {
    use serde_json::json;

    for (config, enabled) in [
        (json!({}), true),
        (json!({"terminal": {}}), true),
        (json!({"terminal": {"agent_log_timestamps": true}}), true),
        (json!({"terminal": {"agent_log_timestamps": false}}), false),
    ] {
        assert_eq!(
            runtime_terminal_agent_log_timestamps_from_config(&config).unwrap(),
            enabled
        );
    }
    assert!(
        runtime_terminal_agent_log_timestamps_from_config(&json!({
            "terminal": {"agent_log_timestamps": "sometimes"}
        }))
        .is_err()
    );
}

/// Captures the finite format once before a complete immutable settings
/// replacement. Missing values preserve the original eight-cell default;
/// non-string or malformed authored values fail without echoing their contents.
pub(crate) fn runtime_terminal_agent_log_timestamp_format_from_config(
    root: &Value,
) -> Result<mez_core::presentation::LogTimestampFormat> {
    let Some(value) = root
        .get("terminal")
        .and_then(|terminal| terminal.get("agent_log_timestamp_format"))
    else {
        return Ok(mez_core::presentation::LogTimestampFormat::default());
    };
    let source = value
        .as_str()
        .ok_or_else(|| MezError::config("terminal.agent_log_timestamp_format must be a string"))?;
    mez_core::presentation::LogTimestampFormat::compile(source).map_err(|message| {
        MezError::config(format!("terminal.agent_log_timestamp_format: {message}"))
    })
}

/// Returns whether provisional provider output should render while it arrives.
pub(crate) fn runtime_terminal_streaming_output_from_config(root: &Value) -> Result<bool> {
    let Some(terminal) = runtime_json_object(root, "terminal") else {
        return Ok(true);
    };
    let Some(value) = terminal.get("streaming_output") else {
        return Ok(true);
    };
    value
        .as_bool()
        .ok_or_else(|| MezError::config("terminal.streaming_output must be true or false"))
}

/// Returns whether Mez-owned readline prompts may request enhanced keyboard input.
pub(crate) fn runtime_terminal_enhanced_keyboard_reporting_from_config(
    root: &Value,
) -> Result<bool> {
    let Some(terminal) = runtime_json_object(root, "terminal") else {
        return Ok(false);
    };
    let Some(value) = terminal.get("enhanced_keyboard_reporting") else {
        return Ok(false);
    };
    value.as_bool().ok_or_else(|| {
        MezError::config("terminal.enhanced_keyboard_reporting must be true or false")
    })
}

/// Returns whether completion-attention title pills should alternate colors.
pub(crate) fn runtime_terminal_completion_attention_flashing_from_config(
    root: &Value,
) -> Result<bool> {
    let Some(terminal) = runtime_json_object(root, "terminal") else {
        return Ok(true);
    };
    let Some(value) = terminal.get("completion_attention_flashing") else {
        return Ok(true);
    };
    value.as_bool().ok_or_else(|| {
        MezError::config("terminal.completion_attention_flashing must be true or false")
    })
}

/// Runs the runtime terminal clipboard from config operation for this subsystem.
///
/// The function keeps parsing, state changes, and error propagation in
/// the owning module so callers receive typed results instead of relying
/// on duplicated control-flow logic.
pub(crate) fn runtime_terminal_clipboard_from_config(root: &Value) -> Result<ClipboardPolicy> {
    let Some(terminal) = runtime_json_object(root, "terminal") else {
        return Ok(ClipboardPolicy::External);
    };
    let Some(value) = terminal.get("clipboard") else {
        return Ok(ClipboardPolicy::External);
    };
    let Some(clipboard) = runtime_json_string(Some(value)) else {
        return Err(MezError::config("terminal.clipboard must be a string"));
    };
    ClipboardPolicy::from_config_value(clipboard).ok_or_else(|| {
        MezError::config("terminal.clipboard must be external, internal, or disabled")
    })
}

/// Runs the runtime host clipboard from config operation for this subsystem.
///
/// The function keeps parsing, state changes, and error propagation in
/// the owning module so callers receive typed results instead of relying
/// on duplicated control-flow logic.
pub(crate) fn runtime_host_clipboard_from_config(root: &Value) -> Result<HostClipboard> {
    let Some(terminal) = runtime_json_object(root, "terminal") else {
        return Ok(HostClipboard::system());
    };
    let copy = runtime_clipboard_command_from_config(
        terminal.get("clipboard_copy_command"),
        "terminal.clipboard_copy_command",
    )?;
    let paste = runtime_clipboard_command_from_config(
        terminal.get("clipboard_paste_command"),
        "terminal.clipboard_paste_command",
    )?;
    let timeout_ms = runtime_positive_clipboard_u64(
        terminal.get("clipboard_read_timeout_ms"),
        "terminal.clipboard_read_timeout_ms",
        u64::try_from(DEFAULT_HOST_CLIPBOARD_READ_TIMEOUT.as_millis()).unwrap_or(u64::MAX),
    )?;
    let max_bytes = runtime_positive_clipboard_usize(
        terminal.get("clipboard_read_max_bytes"),
        "terminal.clipboard_read_max_bytes",
        DEFAULT_HOST_CLIPBOARD_READ_MAX_BYTES,
    )?;
    let clipboard = if copy.is_none() && paste.is_none() {
        HostClipboard::system()
    } else {
        HostClipboard::configured(copy, paste)
    };
    Ok(clipboard.with_read_limits(Duration::from_millis(timeout_ms), max_bytes))
}

/// Parses one optional positive host-clipboard integer setting.
fn runtime_positive_clipboard_u64(value: Option<&Value>, name: &str, default: u64) -> Result<u64> {
    let Some(value) = value else {
        return Ok(default);
    };
    match value.as_u64() {
        Some(parsed) if parsed > 0 => Ok(parsed),
        _ => Err(MezError::config(format!(
            "{name} must be a positive integer"
        ))),
    }
}

/// Parses one optional positive host-clipboard byte-count setting.
fn runtime_positive_clipboard_usize(
    value: Option<&Value>,
    name: &str,
    default: usize,
) -> Result<usize> {
    let parsed = runtime_positive_clipboard_u64(value, name, default as u64)?;
    usize::try_from(parsed)
        .map_err(|_| MezError::config(format!("{name} exceeds the platform size limit")))
}

/// Parses one optional host clipboard command value.
///
/// # Parameters
/// - `value`: The configuration value to parse.
/// - `name`: The dotted configuration key used in diagnostics.
fn runtime_clipboard_command_from_config(
    value: Option<&Value>,
    name: &str,
) -> Result<Option<HostClipboardCommand>> {
    let Some(value) = value else {
        return Ok(None);
    };
    match value {
        Value::String(command) => runtime_clipboard_command_from_string(command, name).map(Some),
        Value::Array(arguments) => runtime_clipboard_command_from_array(arguments, name).map(Some),
        _ => Err(MezError::config(format!(
            "{name} must be a command string or array of strings"
        ))),
    }
}

/// Parses one shell-like clipboard command string.
///
/// # Parameters
/// - `command`: The command text to split.
/// - `name`: The dotted configuration key used in diagnostics.
fn runtime_clipboard_command_from_string(
    command: &str,
    name: &str,
) -> Result<HostClipboardCommand> {
    let arguments = shlex::split(command).ok_or_else(|| {
        MezError::config(format!("{name} must contain a valid shell-like command"))
    })?;
    runtime_clipboard_command_from_arguments(arguments, name)
}

/// Parses one clipboard command array.
///
/// # Parameters
/// - `arguments`: The command tokens supplied in configuration.
/// - `name`: The dotted configuration key used in diagnostics.
fn runtime_clipboard_command_from_array(
    arguments: &[Value],
    name: &str,
) -> Result<HostClipboardCommand> {
    let mut parsed = Vec::new();
    for argument in arguments {
        let Some(argument) = argument.as_str() else {
            return Err(MezError::config(format!(
                "{name} must contain only string arguments"
            )));
        };
        parsed.push(argument.to_string());
    }
    runtime_clipboard_command_from_arguments(parsed, name)
}

/// Builds a clipboard command from parsed command tokens.
///
/// # Parameters
/// - `arguments`: The command tokens with the program in the first slot.
/// - `name`: The dotted configuration key used in diagnostics.
fn runtime_clipboard_command_from_arguments(
    mut arguments: Vec<String>,
    name: &str,
) -> Result<HostClipboardCommand> {
    if arguments.is_empty() || arguments[0].trim().is_empty() {
        return Err(MezError::config(format!("{name} must not be empty")));
    }
    let program = arguments.remove(0);
    Ok(HostClipboardCommand::new(program, arguments))
}

#[cfg(test)]
mod tests {
    use super::runtime_terminal_zen_mode_from_config;

    /// Zen focus feedback accepts bounded integral milliseconds, including zero
    /// to disable feedback. Invalid types must fail before live settings change.
    #[test]
    fn zen_focus_duration_defaults_and_validates() {
        use super::runtime_terminal_zen_focus_label_duration_ms_from_config as parse;
        assert_eq!(parse(&serde_json::json!({})).unwrap(), 1000);
        for value in [0, 1, 1000, 60000] {
            assert_eq!(
                parse(&serde_json::json!({"terminal": {
                    "zen_focus_label_duration_ms": value
                }}))
                .unwrap(),
                value
            );
        }
        for value in [
            serde_json::json!(-1),
            serde_json::json!(60001),
            serde_json::json!(1.5),
            serde_json::json!(true),
            serde_json::json!("1000"),
            serde_json::Value::Null,
        ] {
            assert!(
                parse(&serde_json::json!({"terminal": {
                    "zen_focus_label_duration_ms": value
                }}))
                .is_err()
            );
        }
    }

    /// Verifies omitted and explicit zen settings produce strict booleans.
    ///
    /// Runtime presentation stores the configured value independently from
    /// frame toggles, so malformed values must fail before settings replace.
    #[test]
    fn runtime_terminal_zen_mode_defaults_and_validates() {
        assert!(!runtime_terminal_zen_mode_from_config(&serde_json::json!({})).unwrap());
        assert!(
            runtime_terminal_zen_mode_from_config(
                &serde_json::json!({"terminal": {"zen_mode": true}})
            )
            .unwrap()
        );
        assert!(
            runtime_terminal_zen_mode_from_config(
                &serde_json::json!({"terminal": {"zen_mode": "true"}})
            )
            .unwrap_err()
            .to_string()
            .contains("terminal.zen_mode must be true or false")
        );
    }
}
