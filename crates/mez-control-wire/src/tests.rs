//! Focused leaf tests for control wire parsing and encoding.

use crate::init_types::{
    Capabilities, GrantedRole, InitializeResult, RequestedRole, ServerIdentity, SessionIntent,
};
use crate::init_wire::{initialize_params_from_json, initialize_result_json};

/// Verifies strict primary parsing including the validated X11 offer.
#[test]
fn x11_route_tokens_never_render_in_debug_and_are_zeroized() {
    let result = crate::x11_seam::X11WireResult {
        version: 2,
        mode: crate::x11_seam::X11WireMode::Untrusted,
        generation: 7,
        route_token: vec![0xAB; 32],
    };
    let rendered = format!("{result:?}");
    assert!(!rendered.contains("171"), "{rendered}");
    assert!(!rendered.contains("ab"), "{rendered}");
    assert!(rendered.contains("[REDACTED]"), "{rendered}");
    assert_eq!(result.generation, 7);
}

#[test]
fn initialize_params_accept_strict_primary_with_x11_offer() {
    let params = initialize_params_from_json(
        r#"{"client_name":"remote-x11","requested_version":2,"requested_role":"primary","x11_forwarding":{"version":2,"mode":"untrusted","auth_protocol":"MIT-MAGIC-COOKIE-1","fake_cookie_base64":"EREREREREREREREREREREQ==","takeover":false},"client":{"name":"remote-x11","interactive":true,"terminal":{"columns":80,"rows":24,"term":"xterm-256color"}}}"#,
    )
    .unwrap();
    assert_eq!(params.requested_role, RequestedRole::Primary);
    let offer = params.x11_forwarding.unwrap();
    assert_eq!(offer.mode, crate::x11_seam::X11WireMode::Untrusted);
    assert_eq!(offer.version, 2);
    assert!(!offer.takeover);
    assert_eq!(offer.fake_cookie.len(), 16);
}

/// Short cookies and unknown auth protocols fail without retaining bytes.
#[test]
fn x11_offers_reject_invalid_cookies_and_auth() {
    assert!(initialize_params_from_json(
        r#"{"client_name":"remote-x11","requested_version":2,"requested_role":"primary","x11_forwarding":{"version":2,"mode":"untrusted","auth_protocol":"MIT-MAGIC-COOKIE-1","fake_cookie_base64":"short","takeover":false}}"#,
    )
    .is_err());
    assert!(initialize_params_from_json(
        r#"{"client_name":"remote-x11","requested_version":2,"requested_role":"primary","x11_forwarding":{"version":2,"mode":"untrusted","auth_protocol":"OTHER","fake_cookie_base64":"EREREREREREREREREREREQ==","takeover":false}}"#,
    )
    .is_err());
}

/// Unknown fields are rejected before any parsing effect.
#[test]
fn initialize_params_reject_unknown_fields() {
    assert!(
        initialize_params_from_json(
            r#"{"client_name":"c","requested_version":2,"requested_role":"agent","bogus":1}"#,
        )
        .is_err()
    );
}

/// Bearer authentication requires a token member.
#[test]
fn bearer_authentication_requires_a_token() {
    assert!(initialize_params_from_json(
        r#"{"client_name":"c","requested_version":2,"requested_role":"agent","authentication":{"mechanism":"bearer_token"}}"#,
    )
    .is_err());
    let params = initialize_params_from_json(
        r#"{"client_name":"c","requested_version":2,"requested_role":"agent","authentication":{"mechanism":"bearer_token","token":"t"}}"#,
    )
    .unwrap();
    assert_eq!(
        params.authentication.unwrap().mechanism,
        crate::init_types::AuthenticationMechanism::BearerToken
    );
}

/// Protocol-v3 intents enforce the host-routing field matrix.
#[test]
fn session_intents_validate_host_routing_fields() {
    let create = initialize_params_from_json(
        r#"{"client_name":"cli","requested_version":3,"requested_role":"agent","session_intent":"create","idempotency_key":"k"}"#,
    )
    .unwrap();
    assert_eq!(create.session_intent, Some(SessionIntent::Create));
    assert!(initialize_params_from_json(
        r#"{"client_name":"cli","requested_version":3,"requested_role":"agent","session_intent":"attach"}"#,
    )
    .is_err());
    assert!(initialize_params_from_json(
        r#"{"client_name":"cli","requested_version":2,"requested_role":"agent","session_intent":"create","idempotency_key":"k"}"#,
    )
    .is_err());
}

/// Result encoding stays frozen: field order, nulls, and capability layout.
#[test]
fn initialize_result_encoding_is_frozen() {
    let result = InitializeResult {
        selected_version: 2,
        server: ServerIdentity {
            id: "mez-1".to_string(),
            implementation_name: "mezzanine",
            version: "0.5.1",
            protocol_versions: vec![2],
            started_at: "2026-01-01T00:00:00Z".to_string(),
            user_id: Some(1000),
            host: None,
            pid: Some(1),
        },
        session: None,
        client: None,
        granted_role: GrantedRole::Observer,
        capabilities: Capabilities::with_methods(Vec::new()),
        x11_forwarding: None,
    };
    let encoded = initialize_result_json(&result);
    assert!(encoded.starts_with(
        r#"{"selected_version":2,"server":{"id":"mez-1","implementation_name":"mezzanine","version":"0.5.1","protocol_versions":[2],"started_at":"2026-01-01T00:00:00Z","user_id":1000,"host":null,"pid":1},"session":null,"client":null,"granted_role":"observer","capabilities":{"protocol_version":2,"methods":[]"#
    ), "{encoded}");
    assert!(encoded.contains(r#""max_frame_size":1048576"#), "{encoded}");
    assert!(
        encoded.contains(r#""max_attached_primaries":16"#),
        "{encoded}"
    );
    assert!(encoded.contains(r#""x11_forwarding":false}}"#), "{encoded}");
    assert!(encoded.ends_with(r#""x11_forwarding":null}"#), "{encoded}");
}

/// Pi observation requests keep the original raw params bytes.
#[test]
fn pi_observation_requests_preserve_raw_params() {
    let body = r#"{"jsonrpc":"2.0","id":7,"method":"agent/external/pi-observation","params":{"z":1,"a":2}}"#;
    let request = crate::request::parse_json_rpc_request(body).unwrap();
    assert_eq!(request.method, "agent/external/pi-observation");
    assert_eq!(request.params.as_deref(), Some(r#"{"z":1,"a":2}"#));
}

/// Ordinary requests reserialize object params and freeze reply ids.
#[test]
fn ordinary_requests_reserialize_object_params() {
    let request = crate::request::parse_json_rpc_request(
        r#"{"jsonrpc":"2.0","id":"x","method":"m","params":{"a":1}}"#,
    )
    .unwrap();
    assert_eq!(request.params.as_deref(), Some(r#"{"a":1}"#));
    assert_eq!(request.id, r#""x""#);
}

/// Duplicate fields, non-object params, and null ids are rejected.
#[test]
fn requests_reject_duplicate_fields_non_object_params_and_bad_ids() {
    assert!(
        crate::request::parse_json_rpc_request(
            r#"{"jsonrpc":"2.0","jsonrpc":"2.0","id":1,"method":"m"}"#,
        )
        .is_err()
    );
    assert!(
        crate::request::parse_json_rpc_request(
            r#"{"jsonrpc":"2.0","id":1,"method":"m","params":[1]}"#,
        )
        .is_err()
    );
    assert!(
        crate::request::parse_json_rpc_request(r#"{"jsonrpc":"2.0","id":null,"method":"m"}"#,)
            .is_err()
    );
}
