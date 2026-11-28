//! Tests for visible frame rendering retained in product.

use super::{FrameContext, FrameOverflow, render_frame_template};

/// Verifies that visible frame templates substitute known fields and render
/// missing fields as empty text.
#[test]
fn frame_template_renders_named_fields_and_empty_missing_values() {
    let context = FrameContext::new()
        .with("window.index", "1")
        .with("window.name", "work");

    let rendered = render_frame_template(
        "#{window.index}:#{window.name}:#{pane.id}",
        &context,
        80,
        FrameOverflow::Truncate,
    );

    assert_eq!(rendered, "1:work:");
}

/// Verifies that control characters are stripped from visible frame text.
#[test]
fn frame_template_sanitizes_control_characters() {
    let context = FrameContext::new().with("window.name", "bad\u{1b}[31m");

    let rendered = render_frame_template("#{window.name}", &context, 80, FrameOverflow::Truncate);

    assert_eq!(rendered, "bad [31m");
}

/// Verifies that elision preserves the requested width for long visible frame
/// fields.
#[test]
fn frame_template_elides_to_width() {
    let context = FrameContext::new().with("window.name", "0123456789");

    let rendered = render_frame_template("#{window.name}", &context, 6, FrameOverflow::Elide);

    assert_eq!(rendered, "01234\u{2026}");
}
