//! Normalization of captured diff output before styling or copy projection.

/// Removes Mezzanine wrapper and prompt echo lines around a diff.
/// Once a diff begins, source lines with a unified-diff body prefix are kept
/// verbatim, even if they are blank or resemble wrapper traffic.
pub fn cleaned_agent_diff_source_lines(text: &str) -> Vec<String> {
    let mut lines = Vec::new();
    let mut seen_diff = false;
    for raw_line in text.replace("\r\n", "\n").replace('\r', "\n").lines() {
        let preserves_diff_prefix =
            seen_diff && matches!(raw_line.chars().next(), Some(' ' | '+' | '-' | '\\'));
        let line = if preserves_diff_prefix {
            raw_line
        } else {
            strip_agent_diff_prompt_prefix(raw_line)
        };
        let is_diff_body_line =
            seen_diff && matches!(line.chars().next(), Some(' ' | '+' | '-' | '\\'));
        let trimmed = line.trim();
        if trimmed.is_empty() {
            if is_diff_body_line {
                lines.push(line.to_string());
            }
            continue;
        }
        if !is_diff_body_line && agent_diff_line_is_prompt_glyph(trimmed) {
            continue;
        }
        if !is_diff_body_line && agent_diff_line_is_wrapper_traffic(trimmed) {
            continue;
        }
        let starts_diff = trimmed.starts_with("diff --")
            || trimmed.starts_with("--- ")
            || trimmed.starts_with("+++ ")
            || trimmed.starts_with("@@ ");
        if starts_diff {
            seen_diff = true;
        }
        if !seen_diff {
            continue;
        }
        lines.push(line.to_string());
    }
    lines
}

/// Strips prompt glyphs that can be echoed by the shell around commands.
fn strip_agent_diff_prompt_prefix(line: &str) -> &str {
    let mut remaining = line.trim_start();
    loop {
        let trimmed = remaining.trim_start();
        if let Some(next) = trimmed.strip_prefix('') {
            remaining = next;
            continue;
        }
        if let Some(next) = trimmed.strip_prefix('∙') {
            remaining = next;
            continue;
        }
        if let Some(next) = trimmed.strip_prefix("$ ") {
            remaining = next;
            continue;
        }
        if let Some(next) = trimmed.strip_prefix("> ") {
            remaining = next;
            continue;
        }
        return trimmed;
    }
}

/// Returns true when a line only contains decorative prompt glyphs.
fn agent_diff_line_is_prompt_glyph(trimmed: &str) -> bool {
    trimmed
        .chars()
        .all(|ch| matches!(ch, '' | '∙' | ' ' | '\t'))
}

/// Returns true for shell wrapper echo that should never appear in diff output.
fn agent_diff_line_is_wrapper_traffic(trimmed: &str) -> bool {
    [
        "MEZ_MARKER_TOKEN",
        "MEZ_TURN",
        "MEZ_AGENT",
        "MEZ_PANE",
        "MEZ_STATUS",
        "MEZ_RESTORE_",
        "MEZ_HISTORY_",
        "HISTFILE=/dev/null",
        "MEZ_COMMAND_",
        "mez_marker=",
        "printf '\\033]133",
        "command printf '\\033]133",
        "env -u MEZ_MARKER_TOKEN",
        "command env -u MEZ_MARKER_TOKEN",
        "unset MEZ_",
        "set +o history",
        "set -o history",
        "history -d",
    ]
    .iter()
    .any(|marker| trimmed.contains(marker))
}

#[cfg(test)]
mod tests {
    use super::cleaned_agent_diff_source_lines;

    #[test]
    fn diff_cleanup_removes_shell_traffic_without_changing_body_bytes() {
        let captured = concat!(
            " MEZ_TURN=fixture\r\n",
            " ∙ $ > diff -- update file\r",
            "--- a/note.txt\n+++ b/note.txt\n@@ -1,2 +1,2 @@\n",
            " \n-MEZ_STATUS=old  \n+unset MEZ_STATUS\n\\ No newline at end of file\n",
            " MEZ_STATUS=0\n∙\n",
        );
        assert_eq!(
            cleaned_agent_diff_source_lines(captured),
            [
                "diff -- update file",
                "--- a/note.txt",
                "+++ b/note.txt",
                "@@ -1,2 +1,2 @@",
                " ",
                "-MEZ_STATUS=old  ",
                "+unset MEZ_STATUS",
                "\\ No newline at end of file",
            ],
        );
        assert!(cleaned_agent_diff_source_lines(" ordinary output\r\n∙\n").is_empty());
    }
}
