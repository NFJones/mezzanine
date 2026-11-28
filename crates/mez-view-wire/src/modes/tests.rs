//! Shared presentation-mode decoding without activating terminal or input modes.
use super::*;

/// Local elapsed time replaces only the copied blink phase, never server mode
/// evidence. Wire serialization deliberately excludes the local epoch/phase.
#[test]
fn wire_modes_blink_phase_is_local_and_preserves_base() {
    let base = AttachedTerminalOutputModes {
        cursor_blink_elapsed_ms: 9,
        ..Default::default()
    };
    let epoch = std::time::Instant::now() - std::time::Duration::from_secs(2);
    let phased = with_cursor_blink_epoch(base, epoch);
    assert!(phased.cursor_blink_elapsed_ms >= 2000);
    assert_eq!(
        AttachedTerminalOutputModes {
            cursor_blink_elapsed_ms: 9,
            ..phased
        },
        base
    );
    assert_eq!(base.cursor_blink_elapsed_ms, 9);
    assert!(
        !output_modes_view_value(phased)
            .to_string()
            .contains("elapsed")
    );
}

/// Snapshot cursor coordinates must lie inside the requested viewport, even
/// when hidden. Canonical projection preserves decoded presentation semantics
/// without forwarding unknown fields or activating local keyboard modes.
#[test]
fn wire_modes_snapshot_bounds_and_projection_preserve_presentation() {
    let view = serde_json::json!({
        "cursor":{"row":1,"column":7,"visible":false,"style":"bar",
            "blink":false,"blink_interval_ms":123,"private":"discard"},
        "output_modes":{"bracketed_paste":true,"focus_events":true,
            "animation_refresh_interval_ms":42,"private":"discard"}
    });
    let modes = bounded_view_output_modes(&view, 8, 2).unwrap();
    let projection = output_modes_view_value(modes);
    assert!(!projection.to_string().contains("discard"));
    assert_eq!(bounded_view_output_modes(&projection, 8, 2).unwrap(), modes);
    assert!(!modes.enhanced_keyboard_reporting);
    for (columns, rows) in [(7, 2), (8, 1), (0, 2), (8, 0), (4097, 2)] {
        assert!(bounded_view_output_modes(&view, columns, rows).is_err());
    }
    assert!(bounded_view_output_modes(&serde_json::json!({}), 8, 2).is_err());
}

/// Extraction preserves defaults, cursor shapes and each output-mode flag.
/// Presentation values alone cannot change input authority or host state.
#[test]
fn wire_modes_preserve_attach_defaults_and_explicit_fields() {
    assert!(
        parse_view_output_modes(&serde_json::json!({}))
            .unwrap()
            .is_none()
    );
    let defaults = parse_view_output_modes(&serde_json::json!({
        "cursor":{"row":1,"column":2,"visible":false}
    }))
    .unwrap()
    .unwrap();
    assert!(defaults.cursor_blink && defaults.host_mouse_reporting);
    assert_eq!(defaults.cursor_blink_interval_ms, 500);
    assert_eq!((defaults.cursor_row, defaults.cursor_column), (1, 2));
    for (style, expected) in [
        ("block", TerminalCursorStyle::Block),
        ("underline", TerminalCursorStyle::Underline),
        ("bar", TerminalCursorStyle::Bar),
    ] {
        let modes = parse_view_output_modes(&serde_json::json!({
            "cursor":{"row":0,"column":0,"visible":true,"style":style,
                "blink":false,"blink_interval_ms":123},
            "output_modes":{"application_keypad":true,"bracketed_paste":true,
                "focus_events":true,"alternate_screen":true,"host_mouse_reporting":false,
                "animation_refresh_interval_ms":42}
        }))
        .unwrap()
        .unwrap();
        assert_eq!(modes.cursor_style, expected);
        assert!(
            modes.application_keypad
                && modes.bracketed_paste
                && modes.focus_events
                && modes.alternate_screen
        );
        assert!(!modes.host_mouse_reporting);
        assert!(!modes.cursor_blink);
        assert_eq!(modes.cursor_blink_interval_ms, 123);
        assert_eq!(modes.animation_refresh_interval_ms, 42);
        assert!(!modes.enhanced_keyboard_reporting);
    }
}

/// Required malformed cursor values and unsupported shapes reject; optional
/// nonboolean flags keep the legacy defaults instead of acquiring new semantics.
#[test]
fn wire_modes_reject_malformed_required_cursor_evidence() {
    for cursor in [
        serde_json::json!({"row":-1,"column":0,"visible":true}),
        serde_json::json!({"row":0,"column":0}),
        serde_json::json!({"row":0,"column":0,"visible":true,"style":"unknown"}),
    ] {
        assert!(parse_view_output_modes(&serde_json::json!({"cursor":cursor})).is_err());
    }
}

/// Caller-owned elapsed time changes only local phase evidence. Zero preserves
/// the first phase and oversized durations saturate instead of wrapping; server
/// cursor coordinates, visibility, style and blink configuration stay intact.
#[test]
fn wire_modes_elapsed_phase_preserves_modes_and_saturates() {
    let original = AttachedTerminalOutputModes {
        cursor_row: 2,
        cursor_column: 3,
        cursor_visible: true,
        cursor_blink_interval_ms: 2000,
        ..Default::default()
    };
    for (elapsed, expected) in [
        (std::time::Duration::ZERO, 0),
        (std::time::Duration::from_millis(1100), 1100),
        (std::time::Duration::MAX, u64::MAX),
    ] {
        let mut actual = with_cursor_blink_elapsed(original, elapsed);
        assert_eq!(actual.cursor_blink_elapsed_ms, expected);
        actual.cursor_blink_elapsed_ms = original.cursor_blink_elapsed_ms;
        assert_eq!(actual, original);
    }
}

/// The shared parity fixture pins exact mode bytes across boundaries.
const PARITY_VIEW: &str = r#"{"lines":["plain"],"line_style_spans":[[]],"cursor":{"row":1,"column":7,"visible":false,"style":"bar","blink":false,"blink_interval_ms":123,"private":"discard"},"output_modes":{"bracketed_paste":true,"focus_events":true,"alternate_screen":true,"application_keypad":false,"host_mouse_reporting":true,"animation_refresh_interval_ms":42,"private":"discard"}}"#;

const PARITY_MODES_BYTES: &str = r#"{"cursor":{"row":1,"column":7,"visible":false,"style":"bar","blink":false,"blink_interval_ms":123},"output_modes":{"application_keypad":false,"bracketed_paste":true,"focus_events":true,"alternate_screen":true,"host_mouse_reporting":true,"animation_refresh_interval_ms":42}}"#;

#[test]
fn wire_modes_serialization_bytes_are_pinned() {
    let view: serde_json::Value = serde_json::from_str(PARITY_VIEW).unwrap();
    let modes = parse_view_output_modes(&view).unwrap().unwrap();
    assert_eq!(
        output_modes_view_value(modes).to_string(),
        PARITY_MODES_BYTES
    );
}
