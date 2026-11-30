//! Strict JSON-RPC request parsing for the control endpoint.

use crate::error::{MezControlWireError, Result};
use crate::helpers::json_escape;

/// Parsed JSON-RPC request retained as raw parameter bytes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JsonRpcRequest {
    /// Original reply identity, frozen as JSON text.
    pub id: String,
    /// Exact inert method spelling.
    pub method: String,
    /// Original nested params bytes, when the request carried an object.
    pub params: Option<String>,
}

/// Parses one strict JSON-RPC request, preserving raw params bytes.
pub fn parse_json_rpc_request(body: &str) -> Result<JsonRpcRequest> {
    let value = mez_wire::strict_json::decode(body.as_bytes()).map_err(|_| {
        MezControlWireError::invalid_args(
            "JSON-RPC request body must be valid JSON with unique object fields",
        )
    })?;
    let object = value
        .as_object()
        .ok_or_else(|| MezControlWireError::invalid_args("JSON-RPC request must be an object"))?;
    let version = object
        .get("jsonrpc")
        .and_then(serde_json::Value::as_str)
        .ok_or_else(|| {
            MezControlWireError::invalid_args("JSON-RPC request must include jsonrpc")
        })?;
    if version != "2.0" {
        return Err(MezControlWireError::invalid_args(
            "JSON-RPC request must use jsonrpc version 2.0",
        ));
    }
    let method = object
        .get("method")
        .and_then(serde_json::Value::as_str)
        .filter(|method| !method.is_empty())
        .ok_or_else(|| MezControlWireError::invalid_args("JSON-RPC request must include method"))?
        .to_string();
    let id = json_rpc_id_json(object.get("id").ok_or_else(|| {
        MezControlWireError::invalid_args("JSON-RPC request must include a non-null id")
    })?)?;
    let params = match object.get("params") {
        Some(params) if params.is_object() => {
            Some(serde_json::to_string(params).map_err(|_| {
                MezControlWireError::invalid_args("JSON-RPC params must be serializable")
            })?)
        }
        Some(_) => {
            return Err(MezControlWireError::invalid_args(
                "JSON-RPC request params must be an object when present",
            ));
        }
        None => None,
    };

    let params = if method == "agent/external/pi-observation" {
        #[derive(serde::Deserialize)]
        #[serde(deny_unknown_fields)]
        struct PiWire {
            /// Version and method are validated above; deriving catches duplicates.
            #[serde(rename = "jsonrpc")]
            _version: String,
            /// Exact inert method spelling, already validated.
            #[serde(rename = "method")]
            _method: String,
            /// Original reply identity, already validated.
            #[serde(rename = "id")]
            _id: serde_json::Value,
            /// Original nested bytes retain duplicate keys for typed Pi validation.
            params: Option<Box<serde_json::value::RawValue>>,
        }
        let wire: PiWire = serde_json::from_str(body).map_err(|_| {
            MezControlWireError::invalid_args("Pi observation wire envelope is ambiguous")
        })?;
        wire.params.map(|params| params.get().to_string())
    } else {
        params
    };
    Ok(JsonRpcRequest { id, method, params })
}

/// Encodes one JSON-RPC reply identity back to wire bytes.
pub fn json_rpc_id_json(value: &serde_json::Value) -> Result<String> {
    match value {
        serde_json::Value::String(id) if !id.is_empty() => Ok(format!("\"{}\"", json_escape(id))),
        serde_json::Value::Number(number) if number.is_i64() || number.is_u64() => {
            Ok(number.to_string())
        }
        _ => Err(MezControlWireError::invalid_args(
            "JSON-RPC request id must be a non-null string or integer",
        )),
    }
}
