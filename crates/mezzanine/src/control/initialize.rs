//! Control Initialize implementation.
//!
//! This module owns the control initialize boundary for Mezzanine. It keeps related
//! state transitions and helper routines localized so neighboring modules
//! interact through typed APIs instead of duplicating subsystem details.

use super::{
    AuthenticationMaterial, AuthenticationMechanism, Capabilities, ClientDescriptor, GrantedRole,
    InitializeContext, InitializeParams, InitializeResult, MezError, RequestedRole, Result,
    ServerIdentity, SessionIntent, TerminalDescriptor, capabilities_agent, capabilities_automation,
    capabilities_observer, capabilities_primary, capabilities_unauthenticated, granted_role_name,
    identifies_interactive_terminal, json_escape, json_optional_string, json_string_field,
    payload_authenticated, reject_unknown_json_fields,
};
use zeroize::Zeroizing;

// Control initialization parsing and serialization.

/// Runs the initialize operation for this subsystem.
///
/// The function keeps parsing, state changes, and error propagation in
/// the owning module so callers receive typed results instead of relying
/// on duplicated control-flow logic.
pub fn initialize(
    params: InitializeParams,
    context: InitializeContext,
) -> Result<InitializeResult> {
    let selected_version = negotiate_protocol_version(params.requested_version)?;
    let authentication = params
        .authentication
        .as_ref()
        .unwrap_or(&AuthenticationMaterial {
            mechanism: AuthenticationMechanism::None,
            token: None,
        });
    let authenticated = context.outer_authenticated || payload_authenticated(authentication);

    if !authenticated {
        return Ok(InitializeResult {
            selected_version,
            server: ServerIdentity::current(),
            session: None,
            client: None,
            granted_role: match params.requested_role {
                RequestedRole::Observer => GrantedRole::Observer,
                RequestedRole::Primary => GrantedRole::Automation,
                RequestedRole::Agent => GrantedRole::Agent,
                RequestedRole::Automation => GrantedRole::Automation,
            },
            capabilities: capabilities_unauthenticated(),
            x11_forwarding: None,
        });
    }

    match params.requested_role {
        RequestedRole::Primary => {
            let client = params.client.as_ref().ok_or_else(|| {
                MezError::invalid_args("primary initialization requires a client descriptor")
            })?;
            if !identifies_interactive_terminal(client, context.trusted_interactive_assertion) {
                return Err(MezError::forbidden(
                    "primary initialization requires a verified interactive terminal",
                ));
            }
            Ok(InitializeResult {
                selected_version,
                server: ServerIdentity::current(),
                session: Some(default_initialize_session_summary_json()),
                client: None,
                granted_role: GrantedRole::Primary,
                capabilities: capabilities_primary(),
                x11_forwarding: None,
            })
        }
        RequestedRole::Observer => Ok(InitializeResult {
            selected_version,
            server: ServerIdentity::current(),
            session: None,
            client: None,
            granted_role: GrantedRole::Observer,
            capabilities: capabilities_observer(),
            x11_forwarding: None,
        }),
        RequestedRole::Agent => Ok(InitializeResult {
            selected_version,
            server: ServerIdentity::current(),
            session: Some(default_initialize_session_summary_json()),
            client: None,
            granted_role: GrantedRole::Agent,
            capabilities: capabilities_agent(),
            x11_forwarding: None,
        }),
        RequestedRole::Automation => Ok(InitializeResult {
            selected_version,
            server: ServerIdentity::current(),
            session: Some(default_initialize_session_summary_json()),
            client: None,
            granted_role: GrantedRole::Automation,
            capabilities: capabilities_automation(),
            x11_forwarding: None,
        }),
    }
}

/// Runs the negotiate protocol version operation for this subsystem.
///
/// The function keeps parsing, state changes, and error propagation in
/// the owning module so callers receive typed results instead of relying
/// on duplicated control-flow logic.
pub(super) fn negotiate_protocol_version(requested_version: u32) -> Result<u32> {
    if requested_version == 2 {
        Ok(2)
    } else {
        Err(MezError::invalid_args(format!(
            "unsupported control protocol version: {requested_version}"
        )))
    }
}
/// Parses one strict initialize params object through the wire leaf,
/// converting the inert X11 offer into runtime custody at this boundary.
pub(crate) fn initialize_params_from_json(params: &str) -> Result<InitializeParams> {
    let wire = mez_control_wire::initialize_params_from_json(params).map_err(MezError::from)?;
    Ok(InitializeParams {
        client_name: wire.client_name,
        requested_version: wire.requested_version,
        requested_role: wire.requested_role,
        client_version: wire.client_version,
        session_intent: wire.session_intent,
        idempotency_key: wire.idempotency_key,
        session_target_json: wire.session_target_json,
        detach_primary_on_disconnect: wire.detach_primary_on_disconnect,
        event_stream_version: wire.event_stream_version,
        x11_forwarding: wire.x11_forwarding.map(x11_offer_from_wire),
        client: wire.client,
        authentication: wire.authentication,
    })
}

/// Converts a validated wire X11 offer into runtime route custody.
fn x11_offer_from_wire(
    offer: mez_control_wire::X11WireOffer,
) -> crate::runtime::x11::X11ForwardingOffer {
    crate::runtime::x11::X11ForwardingOffer {
        version: offer.version,
        mode: match offer.mode {
            mez_control_wire::X11WireMode::Untrusted => {
                crate::runtime::x11::X11ForwardingMode::Untrusted
            }
            mez_control_wire::X11WireMode::Trusted => {
                crate::runtime::x11::X11ForwardingMode::Trusted
            }
        },
        auth_protocol: crate::runtime::x11::X11AuthProtocol::MitMagicCookie1,
        fake_cookie: crate::runtime::x11::X11Cookie::new(offer.fake_cookie),
        takeover: offer.takeover,
    }
}

/// Retained local parse implementation kept for byte-parity reference until
/// the follow-up cleanup pass removes the duplicated helpers.
#[allow(dead_code)]
fn initialize_params_from_json_local(params: &str) -> Result<InitializeParams> {
    reject_unknown_json_fields(
        params,
        "control/initialize params",
        &[
            "client_name",
            "requested_version",
            "requested_role",
            "client_version",
            "session_intent",
            "idempotency_key",
            "session_target",
            "detach_primary_on_disconnect",
            "event_stream_version",
            "x11_forwarding",
            "client",
            "authentication",
        ],
    )?;
    let object = parse_object(params, "control/initialize params")?;
    let requested_role = parse_requested_role(&required_string_member(
        &object,
        "requested_role",
        "control/initialize",
    )?)?;
    let client = optional_object_member_json(&object, "client", "control/initialize")?
        .as_deref()
        .map(client_descriptor_from_json)
        .transpose()?;
    if let Some(client) = client.as_ref() {
        ensure_client_descriptor_role_matches(
            client,
            requested_role,
            "control/initialize client descriptor",
        )?;
    }
    let requested_version =
        required_u32_member(&object, "requested_version", "control/initialize")?;
    let session_intent = optional_string_member(&object, "session_intent", "control/initialize")?
        .as_deref()
        .map(parse_session_intent)
        .transpose()?;
    let idempotency_key = optional_string_member(&object, "idempotency_key", "control/initialize")?;
    let session_target_json = optional_session_target_member_json(&object)?;
    validate_host_routing_fields(
        requested_version,
        session_intent,
        idempotency_key.as_deref(),
        session_target_json.as_deref(),
    )?;
    Ok(InitializeParams {
        client_name: required_string_member(&object, "client_name", "control/initialize")?,
        requested_version,
        requested_role,
        client_version: optional_string_member(&object, "client_version", "control/initialize")?,
        session_intent,
        idempotency_key,
        session_target_json,
        detach_primary_on_disconnect: optional_bool_member(
            &object,
            "detach_primary_on_disconnect",
            "control/initialize",
        )?
        .unwrap_or(false),
        event_stream_version: optional_u32_member(
            &object,
            "event_stream_version",
            "control/initialize",
        )?,
        x11_forwarding: optional_object_member_json(
            &object,
            "x11_forwarding",
            "control/initialize",
        )?
        .as_deref()
        .map(parse_x11_forwarding_offer)
        .transpose()?,
        client,
        authentication: optional_object_member_json(
            &object,
            "authentication",
            "control/initialize",
        )?
        .as_deref()
        .map(authentication_from_json)
        .transpose()?,
    })
}

/// Parses one strict versioned X11 forwarding offer.
fn parse_x11_forwarding_offer(body: &str) -> Result<crate::runtime::x11::X11ForwardingOffer> {
    use base64::Engine as _;

    reject_unknown_json_fields(
        body,
        "X11 forwarding offer",
        &[
            "version",
            "mode",
            "auth_protocol",
            "fake_cookie_base64",
            "takeover",
        ],
    )?;
    let object = parse_object(body, "X11 forwarding offer")?;
    let version = u8::try_from(required_u16_member(
        &object,
        "version",
        "X11 forwarding offer",
    )?)
    .map_err(|_| MezError::invalid_args("X11 forwarding offer version is invalid"))?;
    let mode = match required_string_member(&object, "mode", "X11 forwarding offer")?.as_str() {
        "untrusted" => crate::runtime::x11::X11ForwardingMode::Untrusted,
        "trusted" => crate::runtime::x11::X11ForwardingMode::Trusted,
        _ => {
            return Err(MezError::invalid_args(
                "X11 forwarding offer mode must be untrusted or trusted",
            ));
        }
    };
    if required_string_member(&object, "auth_protocol", "X11 forwarding offer")?
        != crate::runtime::x11::X11_AUTH_PROTOCOL_NAME
    {
        return Err(MezError::invalid_args(
            "X11 forwarding offer requires MIT-MAGIC-COOKIE-1",
        ));
    }
    let encoded_cookie =
        required_string_member(&object, "fake_cookie_base64", "X11 forwarding offer")?;
    let decoded_cookie = Zeroizing::new(
        base64::engine::general_purpose::STANDARD
            .decode(encoded_cookie)
            .map_err(|_| MezError::invalid_args("X11 forwarding fake cookie is invalid"))?,
    );
    let fake_cookie: Zeroizing<[u8; crate::runtime::x11::X11_COOKIE_BYTES]> = Zeroizing::new(
        decoded_cookie
            .as_slice()
            .try_into()
            .map_err(|_| MezError::invalid_args("X11 forwarding fake cookie must be 16 bytes"))?,
    );
    Ok(crate::runtime::x11::X11ForwardingOffer {
        version,
        mode,
        auth_protocol: crate::runtime::x11::X11AuthProtocol::MitMagicCookie1,
        fake_cookie: crate::runtime::x11::X11Cookie::new(*fake_cookie),
        takeover: optional_bool_member(&object, "takeover", "X11 forwarding offer")?
            .unwrap_or(false),
    })
}

/// Parses one protocol-v3 host-routing intent.
fn parse_session_intent(value: &str) -> Result<SessionIntent> {
    match value {
        "create" => Ok(SessionIntent::Create),
        "resolve_or_create" => Ok(SessionIntent::ResolveOrCreate),
        "attach" => Ok(SessionIntent::Attach),
        "default" => Ok(SessionIntent::Default),
        "host_only" => Ok(SessionIntent::HostOnly),
        _ => Err(MezError::invalid_args(
            "control/initialize session_intent must be create, resolve_or_create, attach, default, or host_only",
        )),
    }
}

/// Validates protocol-version and cross-field invariants before host routing.
fn validate_host_routing_fields(
    requested_version: u32,
    session_intent: Option<SessionIntent>,
    idempotency_key: Option<&str>,
    session_target_json: Option<&str>,
) -> Result<()> {
    if requested_version != 3 {
        if session_intent.is_some() || idempotency_key.is_some() {
            return Err(MezError::invalid_args(
                "session_intent requires control protocol version 3",
            ));
        }
        return Ok(());
    }

    let session_intent = session_intent.ok_or_else(|| {
        MezError::invalid_args("control protocol version 3 requires session_intent")
    })?;
    match session_intent {
        SessionIntent::Create => {
            if session_target_json.is_some() {
                return Err(MezError::invalid_args(
                    "create intent must omit session_target",
                ));
            }
            if idempotency_key.is_none() {
                return Err(MezError::invalid_args(
                    "create intent requires idempotency_key",
                ));
            }
        }
        SessionIntent::ResolveOrCreate => {
            if session_target_json.is_some() {
                return Err(MezError::invalid_args(
                    "resolve_or_create intent must omit session_target",
                ));
            }
            if idempotency_key.is_none() {
                return Err(MezError::invalid_args(
                    "resolve_or_create intent requires idempotency_key",
                ));
            }
        }
        SessionIntent::Attach => {
            if session_target_json.is_none() {
                return Err(MezError::invalid_args(
                    "attach intent requires session_target",
                ));
            }
            if idempotency_key.is_some() {
                return Err(MezError::invalid_args(
                    "attach intent must omit idempotency_key",
                ));
            }
        }
        SessionIntent::Default => {
            if session_target_json.is_some() {
                return Err(MezError::invalid_args(
                    "default intent must omit session_target",
                ));
            }
            if idempotency_key.is_some() {
                return Err(MezError::invalid_args(
                    "default intent must omit idempotency_key",
                ));
            }
        }
        SessionIntent::HostOnly => {
            if session_target_json.is_some() {
                return Err(MezError::invalid_args(
                    "host_only intent must omit session_target",
                ));
            }
            if idempotency_key.is_some() {
                return Err(MezError::invalid_args(
                    "host_only intent must omit idempotency_key",
                ));
            }
        }
    }
    Ok(())
}

/// Runs the optional session target member json operation for this subsystem.
///
/// The function keeps parsing, state changes, and error propagation in
/// the owning module so callers receive typed results instead of relying
/// on duplicated control-flow logic.
fn optional_session_target_member_json(
    object: &serde_json::Map<String, serde_json::Value>,
) -> Result<Option<String>> {
    match object.get("session_target") {
        None | Some(serde_json::Value::Null) => Ok(None),
        Some(value) => {
            validate_session_target_value(value)?;
            Ok(Some(value.to_string()))
        }
    }
}

/// Runs the validate session target value operation for this subsystem.
///
/// The function keeps parsing, state changes, and error propagation in
/// the owning module so callers receive typed results instead of relying
/// on duplicated control-flow logic.
fn validate_session_target_value(value: &serde_json::Value) -> Result<()> {
    let object = value.as_object().ok_or_else(|| {
        MezError::invalid_args("control/initialize session_target must be an object or null")
    })?;
    for (key, value) in object {
        if key == "extensions" {
            if !value.is_object() {
                return Err(MezError::invalid_args(
                    "control/initialize session_target extensions must be an object",
                ));
            }
            continue;
        }
        if !matches!(key.as_str(), "lease_id" | "session_id" | "name" | "default") {
            return Err(MezError::invalid_args(format!(
                "control/initialize session_target contains unknown field `{key}`"
            )));
        }
    }
    let mut selector_count = 0usize;
    if object.get("lease_id").is_some_and(|value| !value.is_null()) {
        selector_count += 1;
        required_string_member(object, "lease_id", "control/initialize session_target")?;
    }
    if object
        .get("session_id")
        .is_some_and(|value| !value.is_null())
    {
        selector_count += 1;
        required_string_member(object, "session_id", "control/initialize session_target")?;
    }
    if object.get("name").is_some_and(|value| !value.is_null()) {
        selector_count += 1;
        required_string_member(object, "name", "control/initialize session_target")?;
    }
    if object.get("default").is_some_and(|value| !value.is_null()) {
        let default = optional_bool_member(object, "default", "control/initialize session_target")?
            .unwrap_or(false);
        if default {
            selector_count += 1;
        }
    }
    if selector_count != 1 {
        return Err(MezError::invalid_args(
            "SessionTarget must use exactly one of lease_id, session_id, name, or default=true",
        ));
    }
    Ok(())
}

/// Runs the parse requested role operation for this subsystem.
///
/// The function keeps parsing, state changes, and error propagation in
/// the owning module so callers receive typed results instead of relying
/// on duplicated control-flow logic.
pub(super) fn parse_requested_role(value: &str) -> Result<RequestedRole> {
    match value {
        "primary" => Ok(RequestedRole::Primary),
        "observer" => Ok(RequestedRole::Observer),
        "agent" => Ok(RequestedRole::Agent),
        "automation" => Ok(RequestedRole::Automation),
        _ => Err(MezError::invalid_args("unsupported requested_role")),
    }
}

/// Runs the client descriptor from json operation for this subsystem.
///
/// The function keeps parsing, state changes, and error propagation in
/// the owning module so callers receive typed results instead of relying
/// on duplicated control-flow logic.
pub(super) fn client_descriptor_from_json(body: &str) -> Result<ClientDescriptor> {
    reject_unknown_json_fields(
        body,
        "client descriptor",
        &[
            "name",
            "version",
            "pid",
            "host",
            "user",
            "purpose",
            "requested_role",
            "interactive",
            "stdio",
            "metadata",
            "terminal",
        ],
    )?;
    let object = parse_object(body, "client descriptor")?;
    let terminal = optional_object_member_json(&object, "terminal", "client descriptor")?
        .as_deref()
        .map(terminal_descriptor_from_json)
        .transpose()?;
    let requested_role = optional_string_member(&object, "requested_role", "client descriptor")?
        .map(|role| parse_requested_role(&role))
        .transpose()?;
    Ok(ClientDescriptor {
        name: required_string_member(&object, "name", "client descriptor")?,
        version: optional_string_member(&object, "version", "client descriptor")?,
        pid: optional_u32_member(&object, "pid", "client descriptor")?,
        host: optional_string_member(&object, "host", "client descriptor")?,
        user: optional_string_member(&object, "user", "client descriptor")?,
        purpose: optional_string_member(&object, "purpose", "client descriptor")?,
        requested_role,
        interactive: optional_bool_member(&object, "interactive", "client descriptor")?
            .unwrap_or(false),
        stdio: match object.get("stdio") {
            None | Some(serde_json::Value::Null) => None,
            Some(value) => Some(stdio_descriptor_from_value(value)?),
        },
        metadata_json: optional_object_json_member(&object, "metadata", "client descriptor")?,
        terminal,
    })
}

/// Runs the terminal descriptor from json operation for this subsystem.
///
/// The function keeps parsing, state changes, and error propagation in
/// the owning module so callers receive typed results instead of relying
/// on duplicated control-flow logic.
pub(super) fn terminal_descriptor_from_json(body: &str) -> Result<TerminalDescriptor> {
    reject_unknown_json_fields(
        body,
        "terminal descriptor",
        &["columns", "rows", "term", "features"],
    )?;
    let object = parse_object(body, "terminal descriptor")?;
    let columns = required_u16_member(&object, "columns", "terminal descriptor")?;
    let rows = required_u16_member(&object, "rows", "terminal descriptor")?;
    if columns == 0 || rows == 0 {
        return Err(MezError::invalid_args(
            "terminal descriptor dimensions must be non-zero",
        ));
    }
    mez_terminal::TerminalSize::new(columns, rows)?;
    Ok(TerminalDescriptor {
        columns,
        rows,
        term: required_string_member(&object, "term", "terminal descriptor")?,
        features: optional_string_array_member(&object, "features", "terminal descriptor")?
            .unwrap_or_default(),
    })
}

/// Runs the ensure client descriptor role matches operation for this subsystem.
///
/// The function keeps parsing, state changes, and error propagation in
/// the owning module so callers receive typed results instead of relying
/// on duplicated control-flow logic.
pub(super) fn ensure_client_descriptor_role_matches(
    client: &ClientDescriptor,
    requested_role: RequestedRole,
    context: &str,
) -> Result<()> {
    if client
        .requested_role
        .is_some_and(|descriptor_role| descriptor_role != requested_role)
    {
        return Err(MezError::invalid_args(format!(
            "{context} requested_role must match enclosing role"
        )));
    }
    Ok(())
}

/// Runs the parse object operation for this subsystem.
///
/// The function keeps parsing, state changes, and error propagation in
/// the owning module so callers receive typed results instead of relying
/// on duplicated control-flow logic.
fn parse_object(body: &str, context: &str) -> Result<serde_json::Map<String, serde_json::Value>> {
    let value = serde_json::from_str::<serde_json::Value>(body)
        .map_err(|_| MezError::invalid_args(format!("{context} must be a JSON object")))?;
    value
        .as_object()
        .cloned()
        .ok_or_else(|| MezError::invalid_args(format!("{context} must be a JSON object")))
}

/// Runs the required string member operation for this subsystem.
///
/// The function keeps parsing, state changes, and error propagation in
/// the owning module so callers receive typed results instead of relying
/// on duplicated control-flow logic.
fn required_string_member(
    object: &serde_json::Map<String, serde_json::Value>,
    field: &str,
    context: &str,
) -> Result<String> {
    match object.get(field) {
        Some(serde_json::Value::String(value)) if !value.trim().is_empty() => Ok(value.clone()),
        Some(_) => Err(MezError::invalid_args(format!(
            "{context} requires non-empty string {field}"
        ))),
        None => Err(MezError::invalid_args(format!(
            "{context} requires {field}"
        ))),
    }
}

/// Runs the optional string member operation for this subsystem.
///
/// The function keeps parsing, state changes, and error propagation in
/// the owning module so callers receive typed results instead of relying
/// on duplicated control-flow logic.
fn optional_string_member(
    object: &serde_json::Map<String, serde_json::Value>,
    field: &str,
    context: &str,
) -> Result<Option<String>> {
    match object.get(field) {
        None | Some(serde_json::Value::Null) => Ok(None),
        Some(serde_json::Value::String(value)) if !value.trim().is_empty() => {
            Ok(Some(value.clone()))
        }
        Some(_) => Err(MezError::invalid_args(format!(
            "{context} {field} must be a non-empty string"
        ))),
    }
}

/// Runs the optional bool member operation for this subsystem.
///
/// The function keeps parsing, state changes, and error propagation in
/// the owning module so callers receive typed results instead of relying
/// on duplicated control-flow logic.
fn optional_bool_member(
    object: &serde_json::Map<String, serde_json::Value>,
    field: &str,
    context: &str,
) -> Result<Option<bool>> {
    match object.get(field) {
        None | Some(serde_json::Value::Null) => Ok(None),
        Some(serde_json::Value::Bool(value)) => Ok(Some(*value)),
        Some(_) => Err(MezError::invalid_args(format!(
            "{context} {field} must be a boolean"
        ))),
    }
}

/// Runs the optional u32 member operation for this subsystem.
///
/// The function keeps parsing, state changes, and error propagation in
/// the owning module so callers receive typed results instead of relying
/// on duplicated control-flow logic.
fn optional_u32_member(
    object: &serde_json::Map<String, serde_json::Value>,
    field: &str,
    context: &str,
) -> Result<Option<u32>> {
    match object.get(field) {
        None | Some(serde_json::Value::Null) => Ok(None),
        Some(serde_json::Value::Number(number)) => {
            let value = number.as_u64().ok_or_else(|| {
                MezError::invalid_args(format!("{context} {field} must be a non-negative integer"))
            })?;
            u32::try_from(value)
                .map(Some)
                .map_err(|_| MezError::invalid_args(format!("{context} {field} is too large")))
        }
        Some(_) => Err(MezError::invalid_args(format!(
            "{context} {field} must be a non-negative integer"
        ))),
    }
}

/// Runs the required u32 member operation for this subsystem.
///
/// The function keeps parsing, state changes, and error propagation in
/// the owning module so callers receive typed results instead of relying
/// on duplicated control-flow logic.
fn required_u32_member(
    object: &serde_json::Map<String, serde_json::Value>,
    field: &str,
    context: &str,
) -> Result<u32> {
    match optional_u32_member(object, field, context)? {
        Some(value) => Ok(value),
        None => Err(MezError::invalid_args(format!(
            "{context} requires {field}"
        ))),
    }
}

/// Runs the required u16 member operation for this subsystem.
///
/// The function keeps parsing, state changes, and error propagation in
/// the owning module so callers receive typed results instead of relying
/// on duplicated control-flow logic.
fn required_u16_member(
    object: &serde_json::Map<String, serde_json::Value>,
    field: &str,
    context: &str,
) -> Result<u16> {
    let value = object
        .get(field)
        .ok_or_else(|| MezError::invalid_args(format!("{context} requires {field}")))?;
    let Some(value) = value.as_u64() else {
        return Err(MezError::invalid_args(format!(
            "{context} {field} must be a non-negative integer"
        )));
    };
    u16::try_from(value)
        .map_err(|_| MezError::invalid_args(format!("{context} {field} is invalid")))
}

/// Runs the optional object member json operation for this subsystem.
///
/// The function keeps parsing, state changes, and error propagation in
/// the owning module so callers receive typed results instead of relying
/// on duplicated control-flow logic.
fn optional_object_member_json(
    object: &serde_json::Map<String, serde_json::Value>,
    field: &str,
    context: &str,
) -> Result<Option<String>> {
    match object.get(field) {
        None | Some(serde_json::Value::Null) => Ok(None),
        Some(serde_json::Value::Object(_)) => serde_json::to_string(&object[field])
            .map(Some)
            .map_err(|_| MezError::invalid_args(format!("{context} {field} is invalid"))),
        Some(_) => Err(MezError::invalid_args(format!(
            "{context} {field} must be an object or null"
        ))),
    }
}

/// Runs the optional string array member operation for this subsystem.
///
/// The function keeps parsing, state changes, and error propagation in
/// the owning module so callers receive typed results instead of relying
/// on duplicated control-flow logic.
fn optional_string_array_member(
    object: &serde_json::Map<String, serde_json::Value>,
    field: &str,
    context: &str,
) -> Result<Option<Vec<String>>> {
    match object.get(field) {
        None | Some(serde_json::Value::Null) => Ok(None),
        Some(serde_json::Value::Array(values)) => values
            .iter()
            .map(|value| match value {
                serde_json::Value::String(value) if !value.trim().is_empty() => Ok(value.clone()),
                _ => Err(MezError::invalid_args(format!(
                    "{context} {field} must contain only non-empty strings"
                ))),
            })
            .collect::<Result<Vec<_>>>()
            .map(Some),
        Some(_) => Err(MezError::invalid_args(format!(
            "{context} {field} must be an array of strings"
        ))),
    }
}

/// Runs the optional object json member operation for this subsystem.
///
/// The function keeps parsing, state changes, and error propagation in
/// the owning module so callers receive typed results instead of relying
/// on duplicated control-flow logic.
fn optional_object_json_member(
    object: &serde_json::Map<String, serde_json::Value>,
    field: &str,
    context: &str,
) -> Result<Option<String>> {
    match object.get(field) {
        None | Some(serde_json::Value::Null) => Ok(None),
        Some(serde_json::Value::Object(_)) => serde_json::to_string(&object[field])
            .map(Some)
            .map_err(|_| MezError::invalid_args(format!("{context} {field} is invalid"))),
        Some(_) => Err(MezError::invalid_args(format!(
            "{context} {field} must be an object"
        ))),
    }
}

/// Runs the stdio descriptor from value operation for this subsystem.
///
/// The function keeps parsing, state changes, and error propagation in
/// the owning module so callers receive typed results instead of relying
/// on duplicated control-flow logic.
fn stdio_descriptor_from_value(value: &serde_json::Value) -> Result<super::ClientStdioDescriptor> {
    let Some(object) = value.as_object() else {
        return Err(MezError::invalid_args(
            "client descriptor stdio must be an object",
        ));
    };
    for (field, value) in object {
        if field == "extensions" {
            if !value.is_object() {
                return Err(MezError::invalid_args(
                    "client descriptor stdio extensions must be an object",
                ));
            }
            continue;
        }
        if ![
            "stdin_is_tty",
            "stdout_is_tty",
            "stderr_is_tty",
            "controlling_tty",
            "tty_device",
        ]
        .contains(&field.as_str())
        {
            return Err(MezError::invalid_args(format!(
                "client descriptor stdio contains unknown field `{field}`"
            )));
        }
    }
    Ok(super::ClientStdioDescriptor {
        stdin_is_tty: optional_bool_member(object, "stdin_is_tty", "client descriptor stdio")?,
        stdout_is_tty: optional_bool_member(object, "stdout_is_tty", "client descriptor stdio")?,
        stderr_is_tty: optional_bool_member(object, "stderr_is_tty", "client descriptor stdio")?,
        controlling_tty: optional_string_member(
            object,
            "controlling_tty",
            "client descriptor stdio",
        )?,
        tty_device: optional_string_member(object, "tty_device", "client descriptor stdio")?,
    })
}

/// Runs the authentication from json operation for this subsystem.
///
/// The function keeps parsing, state changes, and error propagation in
/// the owning module so callers receive typed results instead of relying
/// on duplicated control-flow logic.
pub(super) fn authentication_from_json(body: &str) -> Result<AuthenticationMaterial> {
    reject_unknown_json_fields(body, "authentication material", &["mechanism", "token"])?;
    let mechanism = match json_string_field(body, "mechanism")
        .unwrap_or_else(|| "none".to_string())
        .as_str()
    {
        "peer_credentials" => AuthenticationMechanism::PeerCredentials,
        "bearer_token" => AuthenticationMechanism::BearerToken,
        "none" => AuthenticationMechanism::None,
        other if other.starts_with("extension:") => {
            AuthenticationMechanism::Extension(other["extension:".len()..].to_string())
        }
        _ => {
            return Err(MezError::invalid_args(
                "unsupported authentication mechanism",
            ));
        }
    };
    let token = json_string_field(body, "token");
    if mechanism == AuthenticationMechanism::BearerToken
        && token.as_ref().is_none_or(|token| token.trim().is_empty())
    {
        return Err(MezError::invalid_args(
            "bearer_token authentication requires token",
        ));
    }
    Ok(AuthenticationMaterial { mechanism, token })
}

/// Runs the initialize result json operation for this subsystem.
///
/// The function keeps parsing, state changes, and error propagation in
/// the owning module so callers receive typed results instead of relying
/// on duplicated control-flow logic.
/// Encodes one initialize result through the wire leaf, converting runtime
/// X11 route metadata into inert wire bytes at this boundary.
pub(super) fn initialize_result_json(result: &InitializeResult) -> String {
    let wire = mez_control_wire::InitializeResult {
        selected_version: result.selected_version,
        server: result.server.clone(),
        session: result.session.clone(),
        client: result.client.clone(),
        granted_role: result.granted_role,
        capabilities: result.capabilities.clone(),
        x11_forwarding: result.x11_forwarding.as_ref().map(|route| {
            mez_control_wire::X11WireResult {
                version: route.version,
                mode: match route.mode {
                    crate::runtime::x11::X11ForwardingMode::Untrusted => {
                        mez_control_wire::X11WireMode::Untrusted
                    }
                    crate::runtime::x11::X11ForwardingMode::Trusted => {
                        mez_control_wire::X11WireMode::Trusted
                    }
                },
                generation: route.generation,
                route_token: route.route_token.as_bytes().to_vec(),
            }
        }),
    };
    mez_control_wire::initialize_result_json(&wire)
}

/// Retained local encoding implementation kept for byte-parity reference
/// until the follow-up cleanup pass removes the duplicated helpers.
#[allow(dead_code)]
fn initialize_result_json_local(result: &InitializeResult) -> String {
    format!(
        r#"{{"selected_version":{},"server":{},"session":{},"client":{},"granted_role":"{}","capabilities":{},"x11_forwarding":{}}}"#,
        result.selected_version,
        server_identity_json(&result.server),
        result.session.as_deref().unwrap_or("null"),
        result.client.as_deref().unwrap_or("null"),
        granted_role_name(result.granted_role),
        capabilities_json(&result.capabilities),
        x11_forwarding_result_json(result.x11_forwarding.as_ref())
    )
}

/// Encodes negotiated X11 route metadata without any client-local credential.
fn x11_forwarding_result_json(result: Option<&crate::runtime::x11::X11ForwardingResult>) -> String {
    use base64::Engine as _;

    let Some(result) = result else {
        return "null".to_string();
    };
    format!(
        r#"{{"version":{},"mode":"{}","generation":{},"route_token_base64":"{}"}}"#,
        result.version,
        result.mode.as_str(),
        result.generation,
        base64::engine::general_purpose::STANDARD.encode(result.route_token.as_bytes())
    )
}

/// Runs the default initialize session summary json operation for this subsystem.
///
/// The function keeps parsing, state changes, and error propagation in
/// the owning module so callers receive typed results instead of relying
/// on duplicated control-flow logic.
pub(super) fn default_initialize_session_summary_json() -> String {
    r#"{"id":"default","version":2,"name":"default","state":"running","created_at":null,"last_attached_at":null,"window_count":0,"attached_client_count":0,"primary_count":0,"primary_capacity":16,"accepts_primary":true,"layout_owner_client_id":null,"active_window_id":null}"#
        .to_string()
}

/// Runs the server identity json operation for this subsystem.
///
/// The function keeps parsing, state changes, and error propagation in
/// the owning module so callers receive typed results instead of relying
/// on duplicated control-flow logic.
pub(super) fn server_identity_json(server: &ServerIdentity) -> String {
    format!(
        r#"{{"id":"{}","implementation_name":"{}","version":"{}","protocol_versions":{},"started_at":"{}","user_id":{},"host":{},"pid":{}}}"#,
        json_escape(&server.id),
        json_escape(server.implementation_name),
        json_escape(server.version),
        u32_array_json(&server.protocol_versions),
        json_escape(&server.started_at),
        server
            .user_id
            .map(|user_id| user_id.to_string())
            .unwrap_or_else(|| "null".to_string()),
        json_optional_string(server.host.as_deref()),
        server
            .pid
            .map(|pid| pid.to_string())
            .unwrap_or_else(|| "null".to_string())
    )
}

/// Runs the capabilities json operation for this subsystem.
///
/// The function keeps parsing, state changes, and error propagation in
/// the owning module so callers receive typed results instead of relying
/// on duplicated control-flow logic.
pub(super) fn capabilities_json(capabilities: &Capabilities) -> String {
    format!(
        r#"{{"protocol_version":{},"methods":{},"event_types":{},"roles":{},"transports":{},"limits":{{"max_frame_size":{},"max_request_size":{},"max_event_replay_retention":{},"max_capture_payload_size":{},"max_attached_primaries":{}}},"features":{{"tcp":{},"event_replay":{},"observers":{},"mcp":{},"snapshots":{},"audit":{},"approval_bypass":{},"multiple_primaries":{},"client_local_focus":{},"layout_owner":{},"client_bound_events":{},"pushed_render_updates":{},"client_clipboard_write":{},"x11_forwarding":{}}}}}"#,
        capabilities.protocol_version,
        static_str_array_json(&capabilities.methods),
        static_str_array_json(&capabilities.event_types),
        static_str_array_json(&capabilities.roles),
        static_str_array_json(&capabilities.transports),
        capabilities.limits.max_frame_size,
        capabilities.limits.max_request_size,
        capabilities.limits.max_event_replay_retention,
        capabilities.limits.max_capture_payload_size,
        capabilities.limits.max_attached_primaries,
        capabilities.features.tcp,
        capabilities.features.event_replay,
        capabilities.features.observers,
        capabilities.features.mcp,
        capabilities.features.snapshots,
        capabilities.features.audit,
        capabilities.features.approval_bypass,
        capabilities.features.multiple_primaries,
        capabilities.features.client_local_focus,
        capabilities.features.layout_owner,
        capabilities.features.client_bound_events,
        capabilities.features.pushed_render_updates,
        capabilities.features.client_clipboard_write,
        capabilities.features.x11_forwarding
    )
}

/// Runs the u32 array json operation for this subsystem.
///
/// The function keeps parsing, state changes, and error propagation in
/// the owning module so callers receive typed results instead of relying
/// on duplicated control-flow logic.
pub(super) fn u32_array_json(values: &[u32]) -> String {
    let encoded = values
        .iter()
        .map(|value| value.to_string())
        .collect::<Vec<_>>();
    format!("[{}]", encoded.join(","))
}

/// Runs the static str array json operation for this subsystem.
///
/// The function keeps parsing, state changes, and error propagation in
/// the owning module so callers receive typed results instead of relying
/// on duplicated control-flow logic.
pub(super) fn static_str_array_json(values: &[&'static str]) -> String {
    let encoded = values
        .iter()
        .map(|value| format!(r#""{}""#, json_escape(value)))
        .collect::<Vec<_>>();
    format!("[{}]", encoded.join(","))
}

#[cfg(test)]
mod reference_parity {
    //! Pins the retained local parser/encoder to the extracted wire leaf so
    //! the byte-parity reference cannot drift silently. These local functions
    //! are the pre-extraction implementations kept for exactly this check.

    use super::*;

    const PARAM_SHAPES: &[&str] = &[
        r#"{"client_name":"c","requested_version":2,"requested_role":"observer"}"#,
        r#"{"client_name":"c","requested_version":2,"requested_role":"agent","client_version":"1.2","event_stream_version":3}"#,
        r#"{"client_name":"cli","requested_version":3,"requested_role":"observer","session_intent":"create","idempotency_key":"k"}"#,
        r#"{"client_name":"p","requested_version":2,"requested_role":"primary","client":{"name":"p","interactive":true,"terminal":{"columns":80,"rows":24,"term":"xterm"}},"authentication":{"mechanism":"peer_credentials"}}"#,
    ];

    /// The leaf parser and the retained local parser accept and reject alike.
    #[test]
    fn local_param_parser_matches_wire_leaf() {
        for shape in PARAM_SHAPES {
            let leaf = initialize_params_from_json(shape).expect(shape);
            let local = initialize_params_from_json_local(shape).expect(shape);
            assert_eq!(format!("{leaf:?}"), format!("{local:?}"), "{shape}");
        }
        for rejected in [
            r#"{"client_name":"c","requested_version":2,"requested_role":"observer","bogus":1}"#,
            r#"{"client_name":"","requested_version":2,"requested_role":"observer"}"#,
            r#"{"client_name":"c","requested_version":3,"requested_role":"observer"}"#,
        ] {
            assert!(initialize_params_from_json(rejected).is_err(), "{rejected}");
            assert!(
                initialize_params_from_json_local(rejected).is_err(),
                "{rejected}"
            );
        }
    }

    /// The leaf encoder and the retained local encoder emit identical bytes.
    #[test]
    fn local_result_encoder_matches_wire_leaf() {
        let plain = InitializeResult {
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
            capabilities: capabilities_observer(),
            x11_forwarding: None,
        };
        assert_eq!(
            initialize_result_json(&plain),
            initialize_result_json_local(&plain)
        );

        let mut routed = plain.clone();
        routed.x11_forwarding = Some(crate::runtime::x11::X11ForwardingResult {
            version: crate::runtime::x11::X11_FORWARDING_VERSION,
            mode: crate::runtime::x11::X11ForwardingMode::Trusted,
            generation: 9,
            route_token: crate::runtime::x11::X11RouteToken::new([0x5A; 32]),
        });
        let leaf = initialize_result_json(&routed);
        assert_eq!(leaf, initialize_result_json_local(&routed));
        assert!(leaf.contains(r#""mode":"trusted""#), "{leaf}");
        assert!(leaf.contains(r#""generation":9"#), "{leaf}");
    }
}
