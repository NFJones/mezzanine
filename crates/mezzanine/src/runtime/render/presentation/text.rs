//! Agent text, Markdown, wrapping, and styled-line composition.

use super::diff::{agent_command_syntax_theme, agent_shell_command_highlighter};
use super::style::{
    AGENT_TERMINAL_MESSAGE_PREFIX, AgentTerminalPresentationStyle, agent_terminal_sgr_sequence,
    agent_text_foreground_rendition,
};
use super::{
    GraphicRendition, RenderedClientView, RichTextLine, RichTextLineKind, RichTextTheme,
    ShellClassification, TerminalColor, TerminalStyleSpan, TerminalStyledLine, UiTheme,
    UnicodeSegmentation, UnicodeWidthStr, append_syntax_spans, overlay_fixed_column_style_spans,
    overlay_text_cells, prefix_rich_text_lines, render_markdown,
    render_markdown_with_fenced_block_renderer, runtime_mezzanine_error_code,
};
use crate::error::MezError;
use mez_mux::render::push_or_extend_style_span;

pub(super) use mez_presentation::text_measure::AGENT_MESSAGE_CONTINUATION_INDENT;

/// Runs the sanitized agent terminal line operation for this subsystem.
///
/// The function keeps parsing, state changes, and error propagation in
/// the owning module so callers receive typed results instead of relying
/// on duplicated control-flow logic.
/// Runs the prefixed agent terminal lines operation for this subsystem.
///
/// The function keeps parsing, state changes, and error propagation in
/// the owning module so callers receive typed results instead of relying
/// on duplicated control-flow logic.
/// Builds width-wrapped rendered agent transcript rows for simple text.
///
/// Speaker-labeled message rows use the same five-cell display-only indent for
/// authored newlines, whitespace wrapping, and hard-split unbroken tokens.
/// Returns true when a display-only `say` body is a raw Mezzanine patch example.
///
/// Markdown treats leading `***` as structural syntax in some contexts. Raw
/// patch examples should stay literal and copyable instead of being parsed as
/// markdown or an executable action.
/// Renders model-authored markdown body lines without the surrounding frame.
///
/// The returned display text intentionally omits markdown delimiters where the
/// terminal style can carry the same meaning. Callers add frame rows and keep
/// the raw markdown in copy metadata so this is only a visual transformation.
pub(crate) fn render_agent_markdown_body_lines(
    markdown: &str,
    ui_theme: &UiTheme,
    table_display_width: usize,
) -> Vec<RichTextLine> {
    render_agent_markdown_body_lines_with_prefix(
        markdown,
        ui_theme,
        table_display_width,
        "mez> ",
        "     ",
    )
}

/// Renders Markdown body lines using caller-provided transcript prefixes.
///
/// Retained in the product: the multiplexer Markdown table geometry reads the
/// process-wide emoji-width policy, so moving this operation would violate the
/// captured-input contract until that renderer accepts an explicit policy.
pub(crate) fn render_agent_markdown_body_lines_with_prefix(
    markdown: &str,
    ui_theme: &UiTheme,
    table_display_width: usize,
    first_prefix: &str,
    continuation_prefix: &str,
) -> Vec<RichTextLine> {
    let trimmed = markdown.trim_end_matches(['\r', '\n']);
    if trimmed.is_empty() {
        return vec![RichTextLine {
            display: first_prefix.to_string(),
            style_spans: Vec::new(),
            copy_text: None,
            kind: RichTextLineKind::Normal,
        }];
    }
    let table_body_display_width = table_display_width
        .saturating_sub(UnicodeWidthStr::width(first_prefix))
        .saturating_sub(1)
        .max(1);
    let mut mermaid_fence_count = 0;
    let mermaid_ui_theme = ui_theme.clone();
    let mut mermaid_renderer = move |fence: mez_mux::render::FencedCodeBlock<'_>| {
        mez_presentation::mermaid::render_agent_mermaid_fence(
            fence,
            table_body_display_width,
            &mermaid_ui_theme,
            &mut mermaid_fence_count,
        )
    };
    prefix_rich_text_lines(
        render_markdown_with_fenced_block_renderer(
            trimmed,
            &agent_rich_text_theme(ui_theme),
            Some(table_body_display_width),
            &mut mermaid_renderer,
        ),
        first_prefix,
        continuation_prefix,
    )
}

#[cfg(test)]
pub(crate) fn render_command_markdown_body_lines(
    markdown: &str,
    ui_theme: &UiTheme,
) -> Vec<RichTextLine> {
    render_command_markdown_body_lines_for_width(markdown, ui_theme, None)
}

/// Renders runtime command Markdown with width-aware table layout.
pub(crate) fn render_command_markdown_body_lines_for_width(
    markdown: &str,
    ui_theme: &UiTheme,
    table_display_width: Option<usize>,
) -> Vec<RichTextLine> {
    let trimmed = markdown.trim_end_matches(['\r', '\n']);
    if trimmed.is_empty() {
        return Vec::new();
    }
    render_markdown(
        trimmed,
        &agent_rich_text_theme(ui_theme),
        table_display_width,
    )
}

/// Maps product theme slots onto the neutral rich-text semantic palette.
pub(crate) fn agent_rich_text_theme(ui_theme: &UiTheme) -> RichTextTheme {
    RichTextTheme {
        heading: ui_theme.colors.agent_transcript_user.foreground,
        structural: markdown_structural_foreground(ui_theme),
        link: ui_theme.colors.agent_transcript_command.foreground,
        inline_code: markdown_inline_code_foreground(ui_theme),
        table_alternate_row: markdown_table_alternate_row_foreground(ui_theme),
        diff_addition: ui_theme.colors.agent_transcript_user.foreground,
        diff_deletion: ui_theme.colors.agent_transcript_error.foreground,
        syntax: Some(super::diff::agent_syntax_theme_palette(ui_theme, None)),
    }
}

/// Returns the foreground used for inline markdown code on the active theme.
pub(crate) fn markdown_inline_code_foreground(ui_theme: &UiTheme) -> TerminalColor {
    mez_presentation::text_markdown::markdown_inline_code_foreground(ui_theme)
}

/// Returns the foreground used to distinguish alternating markdown table rows.
pub(crate) fn markdown_table_alternate_row_foreground(ui_theme: &UiTheme) -> TerminalColor {
    mez_presentation::text_markdown::markdown_table_alternate_row_foreground(ui_theme)
}

/// Returns the foreground used for subdued markdown structural accents.
pub(crate) fn markdown_structural_foreground(ui_theme: &UiTheme) -> TerminalColor {
    mez_presentation::text_markdown::markdown_structural_foreground(ui_theme)
}

/// Returns whether markdown should use dark neutral text accents.
use mez_presentation::text_measure as leaf_measure;
#[allow(unused_imports)]
pub(crate) use mez_presentation::text_measure::{
    BoundedCommandPreviewSource, COMMAND_PREVIEW_SOURCE_LIMIT_BYTES,
    agent_say_text_is_displayed_patch_block, bounded_command_preview_source,
    prefixed_agent_terminal_lines, sanitized_agent_terminal_line,
};

pub(crate) fn wrapped_prefixed_agent_terminal_lines(
    prefix: &str,
    text: &str,
    display_width: usize,
) -> Vec<RichTextLine> {
    let indent = &AGENT_MESSAGE_CONTINUATION_INDENT[..AGENT_MESSAGE_CONTINUATION_INDENT
        .len()
        .min(display_width.saturating_sub(1))];
    prefixed_agent_terminal_lines(prefix, text)
        .into_iter()
        .map(|display| RichTextLine {
            display,
            style_spans: Vec::new(),
            copy_text: None,
            kind: RichTextLineKind::Normal,
        })
        .flat_map(|line| {
            mez_mux::render::wrap_rich_text_line_to_width_with_continuation_indent_hard(
                line,
                display_width,
                indent,
            )
        })
        .collect()
}

fn command_preview_terminal_lines_from_source(
    command: &str,
    source_truncated: bool,
    columns: usize,
    max_lines: usize,
) -> Vec<String> {
    leaf_measure::command_preview_terminal_lines_from_source(
        command,
        source_truncated,
        columns,
        max_lines,
        mez_terminal::terminal_emoji_width(),
    )
}

pub(crate) fn wrap_agent_terminal_text(text: &str, columns: usize) -> Vec<String> {
    leaf_measure::wrap_agent_terminal_text(text, columns, mez_terminal::terminal_emoji_width())
}

pub(crate) fn shell_output_preview_visual_rows(
    source_lines: &[String],
    columns: usize,
    max_rows: usize,
) -> Vec<String> {
    leaf_measure::shell_output_preview_visual_rows(
        source_lines,
        columns,
        max_rows,
        mez_terminal::terminal_emoji_width(),
    )
}

#[allow(dead_code)]
pub(crate) fn take_agent_terminal_word_wrapped_segment(
    text: &str,
    columns: usize,
) -> Option<(String, usize)> {
    leaf_measure::take_agent_terminal_word_wrapped_segment(
        text,
        columns,
        mez_terminal::terminal_emoji_width(),
    )
}

pub(crate) fn bounded_agent_terminal_presentation_columns(
    columns: usize,
    column_cap: usize,
) -> usize {
    leaf_measure::bounded_agent_terminal_presentation_columns(columns, column_cap)
}

pub(crate) fn agent_terminal_text_width(text: &str) -> usize {
    leaf_measure::agent_terminal_text_width(text, mez_terminal::terminal_emoji_width())
}

pub(crate) fn agent_terminal_grapheme_width(grapheme: &str) -> usize {
    leaf_measure::agent_terminal_grapheme_width(grapheme, mez_terminal::terminal_emoji_width())
}

/// Renders a shell command preview with bounded wrapping and syntax spans.
pub(crate) fn command_preview_terminal_rendered_lines(
    command: &str,
    source_was_truncated: bool,
    columns: usize,
    max_lines: usize,
    classification: ShellClassification,
    ui_theme: &UiTheme,
) -> Vec<RichTextLine> {
    let mut source = bounded_command_preview_source(command);
    source.truncated |= source_was_truncated;
    render_bounded_command_preview_terminal_lines(
        &source.text,
        source.truncated,
        columns,
        max_lines,
        classification,
        ui_theme,
    )
}

/// Renders one already-bounded command source with explicit omission state.
fn render_bounded_command_preview_terminal_lines(
    command: &str,
    source_truncated: bool,
    columns: usize,
    max_lines: usize,
    classification: ShellClassification,
    ui_theme: &UiTheme,
) -> Vec<RichTextLine> {
    let syntax_theme = agent_command_syntax_theme(ui_theme);
    let mut highlighter = agent_shell_command_highlighter(classification, &syntax_theme);
    let command_rendition =
        agent_terminal_label_rendition(AgentTerminalPresentationStyle::Command, ui_theme);
    command_preview_terminal_lines_from_source(command, source_truncated, columns, max_lines)
        .into_iter()
        .map(|display| {
            let mut rendered = RichTextLine {
                display,
                style_spans: Vec::new(),
                copy_text: None,
                kind: RichTextLineKind::Normal,
            };
            let line_width = agent_terminal_text_width(rendered.display.as_str());
            push_or_extend_style_span(
                &mut rendered.style_spans,
                TerminalStyleSpan {
                    start: 0,
                    length: line_width,
                    rendition: command_rendition,
                },
            );
            let (text_start, syntax_text) = rendered
                .display
                .strip_prefix("$ ")
                .or_else(|| rendered.display.strip_prefix("  "))
                .map(|text| (2, text.to_string()))
                .unwrap_or_else(|| (0, rendered.display.clone()));
            if let Some(highlighter) = highlighter.as_mut() {
                append_syntax_spans(&mut rendered, text_start, &syntax_text, highlighter);
            }
            rendered
        })
        .collect()
}

/// Wraps command text while stopping once the display-row budget is full.
/// Reports whether text fits without scanning beyond the first overflow.
/// Runs the wrap agent terminal text operation for this subsystem.
///
/// The function keeps parsing, state changes, and error propagation in
/// the owning module so callers receive typed results instead of relying
/// on duplicated control-flow logic.
/// Wraps shell-output source into display rows and retains the newest row tail.
/// Runs the agent display lines are error operation for this subsystem.
///
/// The function keeps parsing, state changes, and error propagation in
/// the owning module so callers receive typed results instead of relying
/// on duplicated control-flow logic.
pub(crate) fn agent_display_lines_are_error(lines: &[String]) -> bool {
    lines.iter().any(|line| {
        line.contains("provider_error")
            || line.contains("hook_blocked")
            || line.contains("failed")
            || line.contains("error:")
    })
}

/// Runs the agent display lines are low level status operation for this subsystem.
///
/// The function keeps parsing, state changes, and error propagation in
/// the owning module so callers receive typed results instead of relying
/// on duplicated control-flow logic.
pub(crate) fn agent_display_lines_are_low_level_status(lines: &[String]) -> bool {
    let mut nonempty = lines
        .iter()
        .map(|line| line.trim())
        .filter(|line| !line.is_empty());
    let Some(first) = nonempty.next() else {
        return false;
    };
    let first_is_low_level =
        first == "agent-shell:turn_started" || agent_display_line_is_low_level_status(first);
    first_is_low_level && nonempty.all(agent_display_line_is_low_level_status)
}

/// Runs the agent display line is low level status operation for this subsystem.
///
/// The function keeps parsing, state changes, and error propagation in
/// the owning module so callers receive typed results instead of relying
/// on duplicated control-flow logic.
pub(crate) fn agent_display_line_is_low_level_status(line: &str) -> bool {
    line.starts_with("agent: turn ")
        || line.starts_with("agent: context ")
        || line.starts_with("agent: provider ")
        || line.starts_with("agent: dispatched ")
        || line.starts_with("agent: recorded ")
        || line.starts_with("agent: waiting ")
        || line.starts_with("agent: submitting ")
}

/// Runs the agent prompt error display lines operation for this subsystem.
///
/// The function keeps parsing, state changes, and error propagation in
/// the owning module so callers receive typed results instead of relying
/// on duplicated control-flow logic.
pub(crate) fn agent_prompt_error_display_lines(error: &MezError) -> Vec<String> {
    vec![format!(
        "agent command error: {} ({})",
        error.message(),
        runtime_mezzanine_error_code(error.kind())
    )]
}

/// Runs the overlay styled lines operation for this subsystem.
///
/// The function keeps parsing, state changes, and error propagation in
/// the owning module so callers receive typed results instead of relying
/// on duplicated control-flow logic.
pub(crate) fn overlay_styled_lines(
    view: &mut RenderedClientView,
    row_start: usize,
    column_start: usize,
    columns: usize,
    rows: usize,
    lines: &[TerminalStyledLine],
) {
    if columns == 0 || rows == 0 {
        return;
    }
    for row_offset in 0..rows {
        let row_index = row_start.saturating_add(row_offset);
        let Some(row) = view.lines.get_mut(row_index) else {
            break;
        };
        let line = lines.get(row_offset);
        let text = line.map(|line| line.text.as_str()).unwrap_or_default();
        overlay_text_cells(row, column_start, columns, text);
        let Some(style_spans) = view.line_style_spans.get_mut(row_index) else {
            continue;
        };
        overlay_fixed_column_style_spans(
            style_spans,
            column_start,
            columns,
            line.map(|line| line.style_spans.as_slice())
                .unwrap_or_default(),
        );
    }
}

/// Appends one agent presentation line with the right color span boundaries.
pub(crate) fn append_styled_agent_terminal_line(
    bytes: &mut String,
    style: AgentTerminalPresentationStyle,
    line: &str,
    ui_theme: &UiTheme,
) {
    let line = sanitized_agent_terminal_line(line);
    bytes.push_str(&style.sgr_prefix(ui_theme));
    bytes.push_str(AGENT_TERMINAL_MESSAGE_PREFIX);
    let Some(indicator) = style.speaker_indicator() else {
        bytes.push_str(&line);
        return;
    };
    if let Some(rest) = line.strip_prefix(indicator) {
        bytes.push_str(indicator);
        bytes.push_str("\x1b[0m");
        bytes.push_str(rest);
    } else {
        bytes.push_str("\x1b[0m");
        bytes.push_str(&line);
    }
}

/// Appends one transformed agent line, styling the gutter/label and body spans.
pub(crate) fn append_styled_agent_terminal_rendered_line(
    bytes: &mut String,
    style: AgentTerminalPresentationStyle,
    line: &RichTextLine,
    ui_theme: &UiTheme,
) {
    let line_text = sanitized_agent_terminal_line(&line.display);
    let label_rendition = agent_terminal_label_rendition(style, ui_theme);
    bytes.push_str(&agent_terminal_sgr_sequence(label_rendition));
    bytes.push_str(AGENT_TERMINAL_MESSAGE_PREFIX);
    let indicator_width = style
        .speaker_indicator()
        .filter(|indicator| line_text.starts_with(indicator))
        .map(agent_terminal_text_width)
        .unwrap_or_default();
    let mut active = label_rendition;
    let mut column = 0usize;
    for grapheme in UnicodeSegmentation::graphemes(line_text.as_str(), true) {
        let width = agent_terminal_grapheme_width(grapheme);
        if width == 0 {
            bytes.push_str(grapheme);
            continue;
        }
        let rendition = if column < indicator_width {
            label_rendition
        } else {
            rendered_line_rendition_at(&line.style_spans, column)
        };
        if rendition != active {
            bytes.push_str(&agent_terminal_sgr_sequence(rendition));
            active = rendition;
        }
        bytes.push_str(grapheme);
        column = column.saturating_add(width);
    }
}

/// Returns the baseline category rendition for transcript gutters and labels.
pub(crate) fn agent_terminal_label_rendition(
    style: AgentTerminalPresentationStyle,
    ui_theme: &UiTheme,
) -> GraphicRendition {
    let mut rendition = agent_text_foreground_rendition(style.color_pair(ui_theme));
    match style {
        AgentTerminalPresentationStyle::Status | AgentTerminalPresentationStyle::DiffContext => {
            rendition.dim = true;
        }
        AgentTerminalPresentationStyle::UserPrompt
        | AgentTerminalPresentationStyle::Assistant
        | AgentTerminalPresentationStyle::Error
        | AgentTerminalPresentationStyle::Command
        | AgentTerminalPresentationStyle::DiffHeader
        | AgentTerminalPresentationStyle::DiffAddition
        | AgentTerminalPresentationStyle::DiffDeletion => {
            rendition.bold = true;
        }
        AgentTerminalPresentationStyle::CommandDisplay => {}
    }
    rendition
}

/// Returns the presentation rendition active at one display column.
pub(crate) fn rendered_line_rendition_at(
    spans: &[TerminalStyleSpan],
    column: usize,
) -> GraphicRendition {
    spans
        .iter()
        .filter(|span| column >= span.start && column < span.start.saturating_add(span.length))
        .fold(GraphicRendition::default(), |active, span| {
            merge_agent_rendered_line_renditions(active, span.rendition)
        })
}

/// Merges layered rendered-line style spans without treating partial overlays
/// as full terminal-state replacements.
pub(super) fn merge_agent_rendered_line_renditions(
    mut active: GraphicRendition,
    overlay: GraphicRendition,
) -> GraphicRendition {
    if overlay.background.is_some() {
        return overlay;
    }
    active.bold |= overlay.bold;
    active.dim |= overlay.dim;
    active.italic |= overlay.italic;
    active.underline |= overlay.underline;
    active.double_underline |= overlay.double_underline;
    active.strikethrough |= overlay.strikethrough;
    active.inverse |= overlay.inverse;
    active.hidden |= overlay.hidden;
    if overlay.foreground.is_some() {
        active.foreground = overlay.foreground;
    }
    if overlay.background.is_some() {
        active.background = overlay.background;
    }
    active
}

/// Verifies syntax-token foreground spans preserve surrounding diff emphasis.
///
/// Apply-patch previews can layer syntax colors over diff addition/deletion
/// styling. The focused pane path renders from the live terminal screen, so
/// dropping the base diff attributes at colored tokens can make those symbols
/// visually diverge from the same row in unfocused or copy-mode redraws.
#[cfg(test)]
#[test]
pub(super) fn rendered_line_rendition_at_merges_diff_base_with_syntax_foreground() {
    let base = GraphicRendition {
        foreground: Some(TerminalColor::Indexed(2)),
        bold: true,
        ..GraphicRendition::default()
    };
    let syntax = GraphicRendition {
        foreground: Some(TerminalColor::Indexed(6)),
        ..GraphicRendition::default()
    };
    let spans = [
        TerminalStyleSpan {
            start: 0,
            length: 20,
            rendition: base,
        },
        TerminalStyleSpan {
            start: 9,
            length: 4,
            rendition: syntax,
        },
    ];

    let rendition = rendered_line_rendition_at(&spans, 10);

    assert_eq!(rendition.foreground, syntax.foreground);
    assert!(rendition.bold);
}

/// Shell preview limits count newest display rows after whitespace or hard
/// wrapping rather than counting the newline-delimited source rows.
#[cfg(test)]
#[test]
pub(super) fn shell_output_preview_tail_counts_wrapped_visual_rows() {
    assert_eq!(
        shell_output_preview_visual_rows(&["alpha beta gamma".to_string()], 6, 2),
        vec!["beta".to_string(), "gamma".to_string()]
    );
    assert_eq!(
        shell_output_preview_visual_rows(&["abcdefghijkl".to_string()], 5, 2),
        vec!["fghij".to_string(), "kl".to_string()]
    );
    assert_eq!(
        shell_output_preview_visual_rows(
            &["one".to_string(), "two".to_string(), "three".to_string()],
            80,
            2,
        ),
        vec!["two".to_string(), "three".to_string()]
    );
}

/// Shell preview wrapping preserves grapheme clusters and uses their terminal
/// display width before selecting the newest configured visual rows.
#[cfg(test)]
#[test]
pub(super) fn shell_output_preview_tail_uses_unicode_display_width() {
    assert_eq!(
        shell_output_preview_visual_rows(&["界界界".to_string()], 4, 1),
        vec!["界".to_string()]
    );
}

#[cfg(test)]
mod hierarchy_tests {
    use super::*;

    /// Plain and rich adapters retain the pinned baseline category foreground
    /// and emphasis on gutters and labels. Authored body emphasis remains
    /// independent, and transcript renditions never paint a background.
    #[test]
    fn transcript_renditions_match_baseline_categories_and_rich_emphasis() {
        for name in ["acid_lime", "gruvbox_light"] {
            let definition = mez_mux::theme::builtin_ui_theme_definition(name).unwrap();
            let theme = mez_mux::theme::resolve_ui_theme(name, definition).unwrap();
            for style in [
                AgentTerminalPresentationStyle::UserPrompt,
                AgentTerminalPresentationStyle::Assistant,
                AgentTerminalPresentationStyle::Error,
                AgentTerminalPresentationStyle::Command,
                AgentTerminalPresentationStyle::Status,
                AgentTerminalPresentationStyle::DiffContext,
            ] {
                let text = format!("{}body 雪", style.speaker_indicator().unwrap_or("agent: "));
                for rich in [false, true] {
                    let mut bytes = String::new();
                    if rich {
                        append_styled_agent_terminal_rendered_line(
                            &mut bytes,
                            style,
                            &RichTextLine {
                                display: text.clone(),
                                style_spans: Vec::new(),
                                copy_text: None,
                                kind: RichTextLineKind::Normal,
                            },
                            &theme,
                        );
                    } else {
                        append_styled_agent_terminal_line(&mut bytes, style, &text, &theme);
                    }
                    let mut screen = mez_terminal::TerminalScreen::new(
                        mez_mux::layout::Size::new(80, 4).unwrap(),
                        10,
                    )
                    .unwrap();
                    screen.feed(bytes.as_bytes());
                    let row = &screen.normal_styled_content_lines()[0];
                    assert!(row.text.starts_with(AGENT_TERMINAL_MESSAGE_PREFIX));
                    assert!(row.text.starts_with("│ "));
                    assert_eq!(agent_terminal_text_width("│ "), 2);
                    let rail = rendered_line_rendition_at(&row.style_spans, 0);
                    let shadow = matches!(
                        style,
                        AgentTerminalPresentationStyle::Status
                            | AgentTerminalPresentationStyle::DiffContext
                    );
                    assert_eq!(rail.foreground, Some(style.color_pair(&theme).foreground));
                    assert_eq!(rail.dim, shadow);
                    assert_eq!(rail.bold, !shadow);
                    assert!(rail.background.is_none());
                }
            }
            let line = RichTextLine {
                display: "mez> Heading".into(),
                style_spans: vec![TerminalStyleSpan {
                    start: 5,
                    length: 7,
                    rendition: GraphicRendition {
                        bold: true,
                        ..Default::default()
                    },
                }],
                copy_text: None,
                kind: RichTextLineKind::Normal,
            };
            let mut bytes = String::new();
            append_styled_agent_terminal_rendered_line(
                &mut bytes,
                AgentTerminalPresentationStyle::Assistant,
                &line,
                &theme,
            );
            let mut screen =
                mez_terminal::TerminalScreen::new(mez_mux::layout::Size::new(80, 4).unwrap(), 10)
                    .unwrap();
            screen.feed(bytes.as_bytes());
            let row = &screen.normal_styled_content_lines()[0];
            assert!(rendered_line_rendition_at(&row.style_spans, 2).bold);
            assert!(rendered_line_rendition_at(&row.style_spans, 7).bold);
        }
    }
}
