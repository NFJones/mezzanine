//! Pure agent transcript measurement, wrapping and bounded preview geometry.
//!
//! Every width calculation takes the caller's captured emoji-width policy so
//! this module never reads process-wide configuration. The product resolves
//! `mez_terminal::terminal_emoji_width()` once per operation and forwards it.

use mez_terminal::width::{TerminalEmojiWidth, terminal_grapheme_width};
use unicode_segmentation::UnicodeSegmentation;

/// Display-only indentation for later physical rows of speaker-labeled messages.
pub const AGENT_MESSAGE_CONTINUATION_INDENT: &str = "     ";

/// Maximum command-source bytes inspected and retained for one preview.
pub const COMMAND_PREVIEW_SOURCE_LIMIT_BYTES: usize = 16 * 1024;

/// Maximum physical source lines inspected and retained for one preview.
pub const COMMAND_PREVIEW_SOURCE_LIMIT_LINES: usize = 256;

/// Bounded command source and whether omitted input must be disclosed.
pub struct BoundedCommandPreviewSource {
    /// UTF-8-safe source prefix used for rendering and replay persistence.
    pub text: String,
    /// Whether bytes or source lines were omitted from the command.
    pub truncated: bool,
}

/// Replaces control characters in one agent terminal line with spaces.
pub fn sanitized_agent_terminal_line(line: &str) -> String {
    line.chars()
        .map(|ch| {
            if ch == '\t' || !ch.is_control() {
                ch
            } else {
                ' '
            }
        })
        .collect()
}

/// Prefixes the first line and indents later lines of one authored message.
pub fn prefixed_agent_terminal_lines(prefix: &str, text: &str) -> Vec<String> {
    let trimmed = text.trim_end_matches(['\r', '\n']);
    if trimmed.is_empty() {
        return vec![prefix.to_string()];
    }
    trimmed
        .lines()
        .enumerate()
        .map(|(index, line)| {
            let line = sanitized_agent_terminal_line(line);
            if index == 0 {
                format!("{prefix}{line}")
            } else {
                format!("{AGENT_MESSAGE_CONTINUATION_INDENT}{line}")
            }
        })
        .collect()
}

/// Returns true when a display-only `say` body is a raw patch example.
pub fn agent_say_text_is_displayed_patch_block(text: &str) -> bool {
    let trimmed = text.trim_start_matches(['\r', '\n']);
    trimmed.starts_with("*** Begin Patch")
        || trimmed
            .strip_prefix("\\n")
            .is_some_and(|rest| rest.starts_with("*** Begin Patch"))
}

/// Returns a UTF-8-safe command prefix bounded before presentation work.
pub fn bounded_command_preview_source(command: &str) -> BoundedCommandPreviewSource {
    let mut byte_end = command.len().min(COMMAND_PREVIEW_SOURCE_LIMIT_BYTES);
    while !command.is_char_boundary(byte_end) {
        byte_end = byte_end.saturating_sub(1);
    }
    let byte_bounded = &command[..byte_end];
    let mut line_end = byte_bounded.len();
    let mut line_count = 0usize;
    for (index, byte) in byte_bounded.bytes().enumerate() {
        if byte == b'\n' {
            line_count = line_count.saturating_add(1);
            if line_count == COMMAND_PREVIEW_SOURCE_LIMIT_LINES {
                line_end = index.saturating_add(1);
                break;
            }
        }
    }
    BoundedCommandPreviewSource {
        text: byte_bounded[..line_end].to_string(),
        truncated: byte_end < command.len() || line_end < byte_bounded.len(),
    }
}

/// Wraps one already-bounded command source and discloses omitted input.
pub fn command_preview_terminal_lines_from_source(
    command: &str,
    source_truncated: bool,
    columns: usize,
    max_lines: usize,
    emoji_width: TerminalEmojiWidth,
) -> Vec<String> {
    let prefix = "$ ";
    let continuation = " ".repeat(prefix.chars().count());
    let content_width = columns.max(1);
    let (mut wrapped, wrapping_truncated) =
        wrap_agent_terminal_text_bounded(command, content_width, max_lines, emoji_width);
    if source_truncated || wrapping_truncated {
        let marker_lines =
            command_preview_truncation_marker_lines(content_width, max_lines, emoji_width);
        if max_lines > 0 {
            wrapped.truncate(max_lines.saturating_sub(marker_lines.len()));
        }
        wrapped.extend(marker_lines);
    }
    wrapped
        .into_iter()
        .enumerate()
        .map(|(index, line)| {
            if index == 0 {
                format!("{prefix}{line}")
            } else {
                format!("{continuation}{line}")
            }
        })
        .collect()
}

/// Builds explicit truncation rows that fit the available preview width.
pub fn command_preview_truncation_marker_lines(
    columns: usize,
    max_lines: usize,
    emoji_width: TerminalEmojiWidth,
) -> Vec<String> {
    let marker = "[preview truncated]";
    if agent_terminal_text_fits_width(marker, columns, emoji_width) {
        return vec![marker.to_string()];
    }
    let marker_line_limit = if max_lines == 0 {
        usize::MAX
    } else {
        max_lines
    };
    wrap_agent_terminal_text_bounded(marker, columns, marker_line_limit, emoji_width).0
}

/// Wraps command text while stopping once the display-row budget is full.
pub fn wrap_agent_terminal_text_bounded(
    text: &str,
    columns: usize,
    max_lines: usize,
    emoji_width: TerminalEmojiWidth,
) -> (Vec<String>, bool) {
    let trimmed = text.trim_end_matches(['\r', '\n']);
    if trimmed.is_empty() {
        return (vec![String::new()], false);
    }
    let columns = columns.max(1);
    let mut output = Vec::new();
    for source_line in trimmed.lines() {
        if max_lines > 0 && output.len() >= max_lines {
            return (output, true);
        }
        let sanitized = sanitized_agent_terminal_line(source_line);
        if sanitized.is_empty() {
            output.push(String::new());
            continue;
        }
        let mut remaining = sanitized.as_str();
        while !remaining.is_empty() {
            if max_lines > 0 && output.len() >= max_lines {
                return (output, true);
            }
            if agent_terminal_text_fits_width(remaining, columns, emoji_width) {
                output.push(remaining.to_string());
                break;
            }
            let Some((segment, consumed)) =
                take_agent_terminal_word_wrapped_segment(remaining, columns, emoji_width)
            else {
                output.push(remaining.to_string());
                break;
            };
            output.push(segment);
            remaining = remaining[consumed..].trim_start();
        }
    }
    if output.is_empty() {
        output.push(String::new());
    }
    (output, false)
}

/// Reports whether text fits without scanning beyond the first overflow.
pub fn agent_terminal_text_fits_width(
    text: &str,
    columns: usize,
    emoji_width: TerminalEmojiWidth,
) -> bool {
    let mut width = 0usize;
    for grapheme in UnicodeSegmentation::graphemes(text, true) {
        width = width.saturating_add(agent_terminal_grapheme_width(grapheme, emoji_width));
        if width > columns {
            return false;
        }
    }
    true
}

/// Wraps plain agent transcript text into display rows.
pub fn wrap_agent_terminal_text(
    text: &str,
    columns: usize,
    emoji_width: TerminalEmojiWidth,
) -> Vec<String> {
    let trimmed = text.trim_end_matches(['\r', '\n']);
    if trimmed.is_empty() {
        return vec![String::new()];
    }
    let mut output = Vec::new();
    for source_line in trimmed.lines() {
        let sanitized = sanitized_agent_terminal_line(source_line);
        if sanitized.is_empty() {
            output.push(String::new());
            continue;
        }
        let mut remaining = sanitized.as_str();
        while !remaining.is_empty() {
            if agent_terminal_text_width(remaining, emoji_width) <= columns {
                output.push(remaining.to_string());
                break;
            }
            let Some((segment, consumed)) =
                take_agent_terminal_word_wrapped_segment(remaining, columns, emoji_width)
            else {
                output.push(remaining.to_string());
                break;
            };
            output.push(segment);
            remaining = remaining[consumed..].trim_start();
        }
    }
    if output.is_empty() {
        output.push(String::new());
    }
    output
}

/// Wraps shell-output source into display rows and retains the newest row tail.
pub fn shell_output_preview_visual_rows(
    source_lines: &[String],
    columns: usize,
    max_rows: usize,
    emoji_width: TerminalEmojiWidth,
) -> Vec<String> {
    if max_rows == 0 {
        return Vec::new();
    }
    let mut rows = source_lines
        .iter()
        .filter(|line| !line.trim().is_empty())
        .flat_map(|line| wrap_agent_terminal_text(line, columns.max(1), emoji_width))
        .collect::<Vec<_>>();
    if rows.len() > max_rows {
        rows.drain(..rows.len() - max_rows);
    }
    rows
}

/// Returns one word-wrapped segment, hard-splitting only without whitespace.
pub fn take_agent_terminal_word_wrapped_segment(
    text: &str,
    columns: usize,
    emoji_width: TerminalEmojiWidth,
) -> Option<(String, usize)> {
    let mut width = 0usize;
    let mut last_space_break: Option<(usize, usize)> = None;
    let mut boundary_consumed = 0usize;
    for (index, grapheme) in UnicodeSegmentation::grapheme_indices(text, true) {
        let grapheme_width = agent_terminal_grapheme_width(grapheme, emoji_width);
        if width > 0 && width.saturating_add(grapheme_width) > columns {
            break;
        }
        if grapheme.chars().all(char::is_whitespace) && width > 0 {
            last_space_break = Some((index, index.saturating_add(grapheme.len())));
        }
        boundary_consumed = index.saturating_add(grapheme.len());
        width = width.saturating_add(grapheme_width);
        if width >= columns {
            break;
        }
    }
    last_space_break
        .filter(|(space_start, _)| *space_start > 0)
        .map(|(space_start, consumed)| (text[..space_start].to_string(), consumed))
        .or_else(|| {
            (boundary_consumed > 0)
                .then(|| (text[..boundary_consumed].to_string(), boundary_consumed))
        })
}

/// Bounds agent transcript presentation width to its service-local cap.
pub fn bounded_agent_terminal_presentation_columns(columns: usize, column_cap: usize) -> usize {
    columns.clamp(1, column_cap.max(1))
}

/// Returns the display width of agent transcript text.
pub fn agent_terminal_text_width(text: &str, emoji_width: TerminalEmojiWidth) -> usize {
    UnicodeSegmentation::graphemes(text, true)
        .map(|grapheme| agent_terminal_grapheme_width(grapheme, emoji_width))
        .sum()
}

/// Returns the display width of one agent transcript grapheme cluster.
pub fn agent_terminal_grapheme_width(grapheme: &str, emoji_width: TerminalEmojiWidth) -> usize {
    if grapheme == "\t" {
        4
    } else {
        terminal_grapheme_width(grapheme, emoji_width)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn supplied_policy_controls_width_without_ambient_reads() {
        let narrow = agent_terminal_text_width("⭐", TerminalEmojiWidth::Narrow);
        let wide = agent_terminal_text_width("⭐", TerminalEmojiWidth::Wide);
        assert_eq!(narrow, 1);
        assert_ne!(narrow, wide);
    }
}
