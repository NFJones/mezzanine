//! Pure per-value and per-path configuration validators.
//!
//! These functions read only the value or path they are handed: no
//! filesystem, no environment, and no ambient process policy. The product
//! keeps the orchestration that decides which of them to run and what to do
//! with their diagnostics.

use mez_mux::theme::{parse_hex_color, valid_color_alias_name};

use crate::{ConfigDiagnostic, ConfigFormat};

/// Reports whether a path is one model profile's approval policy.
pub fn is_model_profile_approval_policy_path(path: &str) -> bool {
    path.starts_with("model_profiles.")
        && path.ends_with(".approval_policy")
        && path.split('.').count() == 3
}

/// Runs the is approval policy value path operation for this subsystem.
pub fn is_approval_policy_value_path(path: &str) -> bool {
    path == "permissions.approval_policy" || is_model_profile_approval_policy_path(path)
}

/// Reports whether a project-overlay path could change the execution boundary.
///
/// Project configuration is writable under the trusted-project authority that
/// Bubblewrap may grant to an agent. It may therefore carry project command
/// rules, but it must not select or alter the sandbox, filesystem scopes,
/// network policy, approval behavior, or another execution boundary.
pub fn project_overlay_path_changes_execution_authority(path: &str) -> bool {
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

/// Runs the validate positive usize value operation for this subsystem.
pub fn validate_positive_usize_value(value: &str, path: &str) -> Option<String> {
    match value.parse::<usize>() {
        Ok(parsed) if parsed > 0 => None,
        _ => Some(format!("{path} must be a positive integer")),
    }
}

/// Runs the validate terminal value operation for this subsystem.
pub fn validate_terminal_value(path: &str, value: &str) -> Option<String> {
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
pub fn validate_frame_value(path: &str, value: &str) -> Option<String> {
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
pub fn validate_theme_value(path: &str, value: &str) -> Option<String> {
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
pub fn theme_alias_value_path(path: &str) -> bool {
    let segments = path.split('.').collect::<Vec<_>>();
    matches!(segments.as_slice(), ["theme", "aliases", _])
        || matches!(segments.as_slice(), ["themes", _, "aliases", _])
}

/// Runs the theme color value path operation for this subsystem.
pub fn theme_color_value_path(path: &str) -> bool {
    let segments = path.split('.').collect::<Vec<_>>();
    matches!(segments.as_slice(), ["theme", "colors", _])
        || matches!(segments.as_slice(), ["themes", _, "colors", _])
}

/// Runs the validate config syntax operation for this subsystem.
pub fn validate_config_syntax(format: ConfigFormat, text: &str) -> Vec<ConfigDiagnostic> {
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
            Ok(serde_norway::Value::Null) if crate::parsers::yaml_document_is_blank(text) => {
                Vec::new()
            }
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
