//! Strict initialize parameter parsing and inert initialize-result encoding.
//!
//! Wire bytes are frozen exactly as the retained control endpoint produced
//! them: field order, omitted-versus-null members, error text, and the
//! default session summary stay byte-for-byte stable.

use base64::Engine as _;
use zeroize::Zeroizing;

use crate::error::{MezControlWireError, Result};
use crate::helpers::{json_escape, optional_string_json};
use crate::init_types::{
    AuthenticationMaterial, AuthenticationMechanism, Capabilities, ClientDescriptor,
    ClientStdioDescriptor, GrantedRole, InitializeParams, InitializeResult, RequestedRole,
    ServerIdentity, SessionIntent, TerminalDescriptor,
};
use crate::x11_seam::{X11WireMode, X11WireOffer, X11WireResult};

/// Parses one strict initialize params object.
pub fn initialize_params_from_json(params: &str) -> Result<InitializeParams> {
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
fn parse_x11_forwarding_offer(body: &str) -> Result<X11WireOffer> {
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
    .map_err(|_| MezControlWireError::invalid_args("X11 forwarding offer version is invalid"))?;
    let mode = match required_string_member(&object, "mode", "X11 forwarding offer")?.as_str() {
        "untrusted" => X11WireMode::Untrusted,
        "trusted" => X11WireMode::Trusted,
        _ => {
            return Err(MezControlWireError::invalid_args(
                "X11 forwarding offer mode must be untrusted or trusted",
            ));
        }
    };
    if required_string_member(&object, "auth_protocol", "X11 forwarding offer")?
        != "MIT-MAGIC-COOKIE-1"
    {
        return Err(MezControlWireError::invalid_args(
            "X11 forwarding offer requires MIT-MAGIC-COOKIE-1",
        ));
    }
    let encoded_cookie =
        required_string_member(&object, "fake_cookie_base64", "X11 forwarding offer")?;
    let decoded_cookie = Zeroizing::new(
        base64::engine::general_purpose::STANDARD
            .decode(encoded_cookie)
            .map_err(|_| {
                MezControlWireError::invalid_args("X11 forwarding fake cookie is invalid")
            })?,
    );
    let fake_cookie: Zeroizing<[u8; 16]> =
        Zeroizing::new(decoded_cookie.as_slice().try_into().map_err(|_| {
            MezControlWireError::invalid_args("X11 forwarding fake cookie must be 16 bytes")
        })?);
    Ok(X11WireOffer {
        version,
        mode,
        fake_cookie: *fake_cookie,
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
        _ => Err(MezControlWireError::invalid_args(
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
            return Err(MezControlWireError::invalid_args(
                "session_intent requires control protocol version 3",
            ));
        }
        return Ok(());
    }

    let session_intent = session_intent.ok_or_else(|| {
        MezControlWireError::invalid_args("control protocol version 3 requires session_intent")
    })?;
    match session_intent {
        SessionIntent::Create => {
            if session_target_json.is_some() {
                return Err(MezControlWireError::invalid_args(
                    "create intent must omit session_target",
                ));
            }
            if idempotency_key.is_none() {
                return Err(MezControlWireError::invalid_args(
                    "create intent requires idempotency_key",
                ));
            }
        }
        SessionIntent::ResolveOrCreate => {
            if session_target_json.is_some() {
                return Err(MezControlWireError::invalid_args(
                    "resolve_or_create intent must omit session_target",
                ));
            }
            if idempotency_key.is_none() {
                return Err(MezControlWireError::invalid_args(
                    "resolve_or_create intent requires idempotency_key",
                ));
            }
        }
        SessionIntent::Attach => {
            if session_target_json.is_none() {
                return Err(MezControlWireError::invalid_args(
                    "attach intent requires session_target",
                ));
            }
            if idempotency_key.is_some() {
                return Err(MezControlWireError::invalid_args(
                    "attach intent must omit idempotency_key",
                ));
            }
        }
        SessionIntent::Default => {
            if session_target_json.is_some() {
                return Err(MezControlWireError::invalid_args(
                    "default intent must omit session_target",
                ));
            }
            if idempotency_key.is_some() {
                return Err(MezControlWireError::invalid_args(
                    "default intent must omit idempotency_key",
                ));
            }
        }
        SessionIntent::HostOnly => {
            if session_target_json.is_some() {
                return Err(MezControlWireError::invalid_args(
                    "host_only intent must omit session_target",
                ));
            }
            if idempotency_key.is_some() {
                return Err(MezControlWireError::invalid_args(
                    "host_only intent must omit idempotency_key",
                ));
            }
        }
    }
    Ok(())
}

/// Reads the raw session_target member after validating its object shape.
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

/// Validates one session_target selector object.
fn validate_session_target_value(value: &serde_json::Value) -> Result<()> {
    let object = value.as_object().ok_or_else(|| {
        MezControlWireError::invalid_args(
            "control/initialize session_target must be an object or null",
        )
    })?;
    for (key, value) in object {
        if key == "extensions" {
            if !value.is_object() {
                return Err(MezControlWireError::invalid_args(
                    "control/initialize session_target extensions must be an object",
                ));
            }
            continue;
        }
        if !matches!(key.as_str(), "lease_id" | "session_id" | "name" | "default") {
            return Err(MezControlWireError::invalid_args(format!(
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
        return Err(MezControlWireError::invalid_args(
            "SessionTarget must use exactly one of lease_id, session_id, name, or default=true",
        ));
    }
    Ok(())
}

/// Parses one requested role from its wire spelling.
fn parse_requested_role(value: &str) -> Result<RequestedRole> {
    match value {
        "primary" => Ok(RequestedRole::Primary),
        "observer" => Ok(RequestedRole::Observer),
        "agent" => Ok(RequestedRole::Agent),
        "automation" => Ok(RequestedRole::Automation),
        _ => Err(MezControlWireError::invalid_args(
            "unsupported requested_role",
        )),
    }
}

/// Parses one strict client descriptor object.
fn client_descriptor_from_json(body: &str) -> Result<ClientDescriptor> {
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

/// Parses one strict terminal descriptor object.
fn terminal_descriptor_from_json(body: &str) -> Result<TerminalDescriptor> {
    reject_unknown_json_fields(
        body,
        "terminal descriptor",
        &["columns", "rows", "term", "features"],
    )?;
    let object = parse_object(body, "terminal descriptor")?;
    let columns = required_u16_member(&object, "columns", "terminal descriptor")?;
    let rows = required_u16_member(&object, "rows", "terminal descriptor")?;
    if columns == 0 || rows == 0 {
        return Err(MezControlWireError::invalid_args(
            "terminal descriptor dimensions must be non-zero",
        ));
    }
    // Retained mez_terminal::TerminalSize resource bounds, validated inline so
    // the leaf carries no terminal-crate dependency.
    const MAX_AXIS_CELLS: u16 = 4096;
    const MAX_SURFACE_CELLS: u32 = 262_144;
    if columns > MAX_AXIS_CELLS
        || rows > MAX_AXIS_CELLS
        || u32::from(columns) * u32::from(rows) > MAX_SURFACE_CELLS
    {
        return Err(MezControlWireError::invalid_args(
            "terminal dimensions exceed 4096 cells per axis or 262144 surface cells",
        ));
    }
    Ok(TerminalDescriptor {
        columns,
        rows,
        term: required_string_member(&object, "term", "terminal descriptor")?,
        features: optional_string_array_member(&object, "features", "terminal descriptor")?
            .unwrap_or_default(),
    })
}

/// Rejects client descriptors whose role contradicts the enclosing request.
fn ensure_client_descriptor_role_matches(
    client: &ClientDescriptor,
    requested_role: RequestedRole,
    context: &str,
) -> Result<()> {
    if client
        .requested_role
        .is_some_and(|descriptor_role| descriptor_role != requested_role)
    {
        return Err(MezControlWireError::invalid_args(format!(
            "{context} requested_role must match enclosing role"
        )));
    }
    Ok(())
}

/// Parses one strict JSON object body.
fn parse_object(body: &str, context: &str) -> Result<serde_json::Map<String, serde_json::Value>> {
    let value = serde_json::from_str::<serde_json::Value>(body).map_err(|_| {
        MezControlWireError::invalid_args(format!("{context} must be a JSON object"))
    })?;
    value.as_object().cloned().ok_or_else(|| {
        MezControlWireError::invalid_args(format!("{context} must be a JSON object"))
    })
}

/// Reads one required non-empty string member.
fn required_string_member(
    object: &serde_json::Map<String, serde_json::Value>,
    field: &str,
    context: &str,
) -> Result<String> {
    match object.get(field) {
        Some(serde_json::Value::String(value)) if !value.trim().is_empty() => Ok(value.clone()),
        Some(_) => Err(MezControlWireError::invalid_args(format!(
            "{context} requires non-empty string {field}"
        ))),
        None => Err(MezControlWireError::invalid_args(format!(
            "{context} requires {field}"
        ))),
    }
}

/// Reads one optional non-empty string member.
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
        Some(_) => Err(MezControlWireError::invalid_args(format!(
            "{context} {field} must be a non-empty string"
        ))),
    }
}

/// Reads one optional boolean member.
fn optional_bool_member(
    object: &serde_json::Map<String, serde_json::Value>,
    field: &str,
    context: &str,
) -> Result<Option<bool>> {
    match object.get(field) {
        None | Some(serde_json::Value::Null) => Ok(None),
        Some(serde_json::Value::Bool(value)) => Ok(Some(*value)),
        Some(_) => Err(MezControlWireError::invalid_args(format!(
            "{context} {field} must be a boolean"
        ))),
    }
}

/// Reads one optional non-negative integer member.
fn optional_u32_member(
    object: &serde_json::Map<String, serde_json::Value>,
    field: &str,
    context: &str,
) -> Result<Option<u32>> {
    match object.get(field) {
        None | Some(serde_json::Value::Null) => Ok(None),
        Some(serde_json::Value::Number(number)) => {
            let value = number.as_u64().ok_or_else(|| {
                MezControlWireError::invalid_args(format!(
                    "{context} {field} must be a non-negative integer"
                ))
            })?;
            u32::try_from(value).map(Some).map_err(|_| {
                MezControlWireError::invalid_args(format!("{context} {field} is too large"))
            })
        }
        Some(_) => Err(MezControlWireError::invalid_args(format!(
            "{context} {field} must be a non-negative integer"
        ))),
    }
}

/// Reads one required non-negative integer member.
fn required_u32_member(
    object: &serde_json::Map<String, serde_json::Value>,
    field: &str,
    context: &str,
) -> Result<u32> {
    match optional_u32_member(object, field, context)? {
        Some(value) => Ok(value),
        None => Err(MezControlWireError::invalid_args(format!(
            "{context} requires {field}"
        ))),
    }
}

/// Reads one required 16-bit integer member.
fn required_u16_member(
    object: &serde_json::Map<String, serde_json::Value>,
    field: &str,
    context: &str,
) -> Result<u16> {
    let value = object
        .get(field)
        .ok_or_else(|| MezControlWireError::invalid_args(format!("{context} requires {field}")))?;
    let Some(value) = value.as_u64() else {
        return Err(MezControlWireError::invalid_args(format!(
            "{context} {field} must be a non-negative integer"
        )));
    };
    u16::try_from(value)
        .map_err(|_| MezControlWireError::invalid_args(format!("{context} {field} is invalid")))
}

/// Reads one optional object member as raw JSON text.
fn optional_object_member_json(
    object: &serde_json::Map<String, serde_json::Value>,
    field: &str,
    context: &str,
) -> Result<Option<String>> {
    match object.get(field) {
        None | Some(serde_json::Value::Null) => Ok(None),
        Some(serde_json::Value::Object(_)) => serde_json::to_string(&object[field])
            .map(Some)
            .map_err(|_| {
                MezControlWireError::invalid_args(format!("{context} {field} is invalid"))
            }),
        Some(_) => Err(MezControlWireError::invalid_args(format!(
            "{context} {field} must be an object or null"
        ))),
    }
}

/// Reads one optional array-of-strings member.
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
                _ => Err(MezControlWireError::invalid_args(format!(
                    "{context} {field} must contain only non-empty strings"
                ))),
            })
            .collect::<Result<Vec<_>>>()
            .map(Some),
        Some(_) => Err(MezControlWireError::invalid_args(format!(
            "{context} {field} must be an array of strings"
        ))),
    }
}

/// Reads one optional object member as raw JSON text, rejecting non-objects.
fn optional_object_json_member(
    object: &serde_json::Map<String, serde_json::Value>,
    field: &str,
    context: &str,
) -> Result<Option<String>> {
    match object.get(field) {
        None | Some(serde_json::Value::Null) => Ok(None),
        Some(serde_json::Value::Object(_)) => serde_json::to_string(&object[field])
            .map(Some)
            .map_err(|_| {
                MezControlWireError::invalid_args(format!("{context} {field} is invalid"))
            }),
        Some(_) => Err(MezControlWireError::invalid_args(format!(
            "{context} {field} must be an object"
        ))),
    }
}

/// Parses one client stdio descriptor value.
fn stdio_descriptor_from_value(value: &serde_json::Value) -> Result<ClientStdioDescriptor> {
    let Some(object) = value.as_object() else {
        return Err(MezControlWireError::invalid_args(
            "client descriptor stdio must be an object",
        ));
    };
    for (field, value) in object {
        if field == "extensions" {
            if !value.is_object() {
                return Err(MezControlWireError::invalid_args(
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
            return Err(MezControlWireError::invalid_args(format!(
                "client descriptor stdio contains unknown field `{field}`"
            )));
        }
    }
    Ok(ClientStdioDescriptor {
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

/// Parses one authentication material object.
fn authentication_from_json(body: &str) -> Result<AuthenticationMaterial> {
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
            return Err(MezControlWireError::invalid_args(
                "unsupported authentication mechanism",
            ));
        }
    };
    let token = json_string_field(body, "token");
    if mechanism == AuthenticationMechanism::BearerToken
        && token.as_ref().is_none_or(|token| token.trim().is_empty())
    {
        return Err(MezControlWireError::invalid_args(
            "bearer_token authentication requires token",
        ));
    }
    Ok(AuthenticationMaterial { mechanism, token })
}

/// Rejects objects carrying fields outside the allowed set.
fn reject_unknown_json_fields(body: &str, context: &str, allowed_fields: &[&str]) -> Result<()> {
    let value = serde_json::from_str::<serde_json::Value>(body).map_err(|_| {
        MezControlWireError::invalid_args(format!("{context} must be a JSON object"))
    })?;
    let object = value.as_object().ok_or_else(|| {
        MezControlWireError::invalid_args(format!("{context} must be a JSON object"))
    })?;
    for (field, value) in object {
        if field == "extensions" {
            if !value.is_object() {
                return Err(MezControlWireError::invalid_args(format!(
                    "{context} extensions must be an object"
                )));
            }
            continue;
        }
        if !allowed_fields.contains(&field.as_str()) {
            return Err(MezControlWireError::invalid_args(format!(
                "{context} contains unknown field `{field}`"
            )));
        }
    }
    Ok(())
}

/// Locates the raw value suffix for one field via the retained lenient scan.
fn field_value<'a>(body: &'a str, field: &str) -> Option<&'a str> {
    let needle = format!(r#""{field}""#);
    let field_start = body.find(&needle)?;
    let after_field = &body[field_start + needle.len()..];
    let colon = after_field.find(':')?;
    Some(&after_field[colon + 1..])
}

/// Decodes one lenient JSON string field.
fn json_string_field(body: &str, field: &str) -> Option<String> {
    let value = field_value(body, field)?;
    let value = value.trim_start();
    if !value.starts_with('"') {
        return None;
    }
    Some(parse_json_string(value))
}

/// Decodes one JSON string literal body.
fn parse_json_string(value: &str) -> String {
    let mut output = String::new();
    let mut chars = value.chars();
    if chars.next() != Some('"') {
        return output;
    }
    let mut escaped = false;
    for ch in chars {
        if escaped {
            output.push(match ch {
                '"' => '"',
                '\\' => '\\',
                '/' => '/',
                'n' => '\n',
                'r' => '\r',
                't' => '\t',
                other => other,
            });
            escaped = false;
            continue;
        }
        match ch {
            '\\' => escaped = true,
            '"' => break,
            _ => output.push(ch),
        }
    }
    output
}

/// Encodes one initialize result with frozen field order and null handling.
pub fn initialize_result_json(result: &InitializeResult) -> String {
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
fn x11_forwarding_result_json(result: Option<&X11WireResult>) -> String {
    let Some(result) = result else {
        return "null".to_string();
    };
    format!(
        r#"{{"version":{},"mode":"{}","generation":{},"route_token_base64":"{}"}}"#,
        result.version,
        result.mode.as_str(),
        result.generation,
        base64::engine::general_purpose::STANDARD.encode(&result.route_token)
    )
}

/// Encodes one server identity object.
fn server_identity_json(server: &ServerIdentity) -> String {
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
        optional_string_json(server.host.as_deref()),
        server
            .pid
            .map(|pid| pid.to_string())
            .unwrap_or_else(|| "null".to_string())
    )
}

/// Encodes one capabilities advertisement.
fn capabilities_json(capabilities: &Capabilities) -> String {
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

/// Encodes one array of 32-bit integers.
fn u32_array_json(values: &[u32]) -> String {
    let encoded = values
        .iter()
        .map(|value| value.to_string())
        .collect::<Vec<_>>();
    format!("[{}]", encoded.join(","))
}

/// Encodes one array of static strings.
fn static_str_array_json(values: &[&'static str]) -> String {
    let encoded = values
        .iter()
        .map(|value| format!(r#""{}""#, json_escape(value)))
        .collect::<Vec<_>>();
    format!("[{}]", encoded.join(","))
}

/// Returns the stable granted-role spelling.
fn granted_role_name(role: GrantedRole) -> &'static str {
    match role {
        GrantedRole::Primary => "primary",
        GrantedRole::Observer => "observer",
        GrantedRole::Agent => "agent",
        GrantedRole::Automation => "automation",
    }
}
