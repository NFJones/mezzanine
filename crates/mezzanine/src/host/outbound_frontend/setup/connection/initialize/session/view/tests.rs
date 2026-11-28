//! Closed display projection tests; unknown peer metadata never crosses IPC.
//!
//! These probes do not establish terminal-input, presentation-acknowledgement,
//! styles, event-stream or complete attached-renderer support.

use super::*;

/// Server revision evidence stays optional and exact. Invalid digest shapes or
/// cutoff types reject before publication; this projection does not prove that
/// a local frame committed or permit conditional baseline reuse.
#[test]
fn outbound_view_revision_evidence_is_typed_and_optional() {
    assert_eq!(
        project_revision(&serde_json::json!({})).unwrap(),
        (None, None)
    );
    let identity = "a".repeat(64);
    for cutoff in [0_u64, u64::MAX] {
        assert_eq!(
            project_revision(&serde_json::json!({"result":{
                "view_identity":identity,"event_cutoff":cutoff
            }}))
            .unwrap(),
            (Some(identity.clone()), Some(cutoff))
        );
    }
    for invalid in [
        serde_json::json!("A".repeat(64)),
        serde_json::json!("a".repeat(63)),
        serde_json::json!("g".repeat(64)),
        serde_json::Value::Null,
        serde_json::json!(7),
    ] {
        assert!(
            project_revision(&serde_json::json!({"result":{"view_identity":invalid}})).is_err()
        );
    }
    for invalid in [
        serde_json::json!(-1),
        serde_json::json!("7"),
        serde_json::Value::Null,
    ] {
        assert!(project_revision(&serde_json::json!({"result":{"event_cutoff":invalid}})).is_err());
    }
}

/// Missing cadence remains unavailable, while zero and reported rates retain
/// their exact values. Malformed explicit metadata cannot become a scheduling
/// policy or cross IPC as an invented default.
#[test]
fn outbound_view_render_rate_preserves_optional_policy() {
    assert_eq!(project_render_rate(&serde_json::json!({})).unwrap(), None);
    for fps in [0_u64, 30, u64::MAX] {
        assert_eq!(
            project_render_rate(&serde_json::json!({"result":{"render_rate_limit_fps":fps}}))
                .unwrap(),
            Some(fps)
        );
    }
    for invalid in [
        serde_json::json!(-1),
        serde_json::json!("30"),
        serde_json::json!(false),
        serde_json::Value::Null,
    ] {
        assert!(
            project_render_rate(&serde_json::json!({"result":{"render_rate_limit_fps":invalid}}))
                .is_err()
        );
    }
}

/// Broker snapshots project only decoded cursor/output modes after checking
/// viewport bounds. Unknown peer metadata cannot become local terminal policy.
#[test]
fn outbound_view_modes_are_geometry_bound_and_metadata_free() {
    let original = serde_json::json!({"result":{"view":{
        "cursor":{"row":1,"column":7,"visible":true,"style":"underline","private":"discard"},
        "output_modes":{"bracketed_paste":true,"private":"discard"}
    }}});
    let projected = project_view_modes(&original.to_string(), 8, 2).unwrap();
    assert_eq!(projected["cursor"]["style"], "underline");
    assert_eq!(projected["output_modes"]["bracketed_paste"], true);
    assert!(!projected.to_string().contains("discard"));
    assert!(project_view_modes(&original.to_string(), 7, 2).is_err());
    assert!(project_view_modes(&original.to_string(), 8, 1).is_err());
}

/// Style projection preserves layered cell coordinates and decoded colors, but
/// removes unknown metadata before forwarding. Misaligned or out-of-range rows
/// reject rather than expose unvalidated styling to a frontend renderer.
#[test]
fn outbound_view_styles_are_bounded_and_metadata_free() {
    let original = serde_json::json!({"result":{"view":{"line_style_spans":[[
        {"start":0,"length":8,"rendition":{"bold":true,"private":"discard"}},
        {"start":2,"length":2,"rendition":{"foreground":{"kind":"indexed","index":7}}}
    ]]}}});
    let projected = project_view_styles(&original.to_string(), 1, 8).unwrap();
    assert_eq!(projected[0][0]["start"], 0);
    assert_eq!(projected[0][0]["length"], 8);
    assert_eq!(projected[0][1]["start"], 2);
    assert_eq!(projected[0][1]["rendition"]["foreground"]["index"], 7);
    assert!(!projected.to_string().contains("discard"));
    assert!(project_view_styles(&original.to_string(), 2, 8).is_err());
    assert!(project_view_styles(&original.to_string(), 1, 7).is_err());
}

/// The shared parity fixture pins exact bytes through the outbound style and
/// mode projections, matching the leaf and local attach boundaries.
#[test]
fn outbound_view_projection_bytes_are_pinned() {
    let body = r#"{"result":{"view":{"lines":["x"],"line_style_spans":[[{"start":0,"length":8,"rendition":{"bold":true,"dim":false,"italic":false,"underline":false,"double_underline":false,"strikethrough":false,"inverse":true,"hidden":false,"foreground":{"kind":"indexed","index":7},"background":null}},{"start":2,"length":2,"rendition":{"bold":false,"dim":false,"italic":true,"underline":false,"double_underline":false,"strikethrough":false,"inverse":false,"hidden":false,"foreground":{"kind":"rgb","red":1,"green":2,"blue":255},"background":{"kind":"indexed","index":3}}}]],"cursor":{"row":1,"column":7,"visible":false,"style":"bar","blink":false,"blink_interval_ms":123},"output_modes":{"application_keypad":false,"bracketed_paste":true,"focus_events":true,"alternate_screen":true,"host_mouse_reporting":true,"animation_refresh_interval_ms":42}}}}"#;
    let styles = project_view_styles(body, 1, 8).unwrap();
    assert_eq!(
        styles.to_string(),
        "[[{\"start\":0,\"length\":8,\"rendition\":{\"bold\":true,\"dim\":false,\"italic\":false,\"underline\":false,\"double_underline\":false,\"strikethrough\":false,\"inverse\":true,\"hidden\":false,\"foreground\":{\"kind\":\"indexed\",\"index\":7},\"background\":null}},{\"start\":2,\"length\":2,\"rendition\":{\"bold\":false,\"dim\":false,\"italic\":true,\"underline\":false,\"double_underline\":false,\"strikethrough\":false,\"inverse\":false,\"hidden\":false,\"foreground\":{\"kind\":\"rgb\",\"red\":1,\"green\":2,\"blue\":255},\"background\":{\"kind\":\"indexed\",\"index\":3}}}]]"
    );
    let modes = project_view_modes(body, 8, 2).unwrap();
    assert_eq!(
        modes.to_string(),
        "{\"cursor\":{\"row\":1,\"column\":7,\"visible\":false,\"style\":\"bar\",\"blink\":false,\"blink_interval_ms\":123},\"output_modes\":{\"application_keypad\":false,\"bracketed_paste\":true,\"focus_events\":true,\"alternate_screen\":true,\"host_mouse_reporting\":true,\"animation_refresh_interval_ms\":42}}"
    );
}

/// Correlation, role, client geometry and row count must match the retained
/// session. Unknown fields are discarded rather than forwarded as authority.
#[test]
fn outbound_view_projection_is_closed_and_geometry_bound() {
    let request = ViewRequest {
        handle: FrontendHandle {
            owner: "fixture".into(),
            generation: 1,
        },
        columns: 80,
        rows: 2,
        if_view_identity: None,
    };
    let session = serde_json::json!({"granted_role":"primary"});
    let original = serde_json::json!({"jsonrpc":"2.0","id":VIEW_REQUEST_ID,
        "result":{"view":{"role":"primary","client_size":{"columns":80,"rows":2},
        "lines":["first 雪","second"],"private_metadata":"not forwarded"}}});
    assert_eq!(
        project_view_lines(&original.to_string(), &request, &session).unwrap(),
        vec!["first 雪", "second"]
    );
    for (pointer, value) in [
        ("/id", serde_json::json!("other")),
        ("/result/view/role", serde_json::json!("observer")),
        ("/result/view/client_size/columns", serde_json::json!(81)),
        ("/result/view/client_size/rows", serde_json::json!(3)),
        (
            "/result/view/lines",
            serde_json::json!(["one", "two", "three"]),
        ),
        ("/result/view/lines", serde_json::json!([7])),
    ] {
        let mut changed = original.clone();
        *changed.pointer_mut(pointer).unwrap() = value;
        assert!(project_view_lines(&changed.to_string(), &request, &session).is_err());
    }
}
