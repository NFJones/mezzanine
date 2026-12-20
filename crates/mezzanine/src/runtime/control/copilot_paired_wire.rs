//! Bounded managed Copilot callback decoding, independent of native admission.
//! Neither a pairing generation nor a syntactically valid witness authorizes
//! storage, registration, renewal, or use of the ordinary pane-scoped path.

use crate::control::JsonRpcRequest;
use crate::error::{MezError, MezErrorKind, Result};
use crate::integrations::copilot_paired_hook::{HookEvent, METHOD};
use crate::storage::token_usage::ExternalCounters;
use serde_json::{Map, Value};

const MAX_PARAMS_BYTES: usize = 4096;
const MAX_SAFE_INTEGER: u64 = 9_007_199_254_740_991;

#[derive(Clone, Copy)]
enum Method {
    Hook,
    Attach,
    Pulse,
    Terminal,
    Gap,
}

impl Method {
    fn parse(method: &str) -> Option<Self> {
        Some(match method {
            METHOD => Self::Hook,
            "agent/external/copilot-paired-attach" => Self::Attach,
            "agent/external/copilot-paired-pulse" => Self::Pulse,
            "agent/external/copilot-paired-terminal" => Self::Terminal,
            "agent/external/copilot-paired-usage-gap" => Self::Gap,
            _ => return None,
        })
    }
}

/// Valid metadata is currently refused rather than routed to a synchronous
/// handler. Replace this refusal only when the async native owner is wired.
pub(super) fn reject_without_admission(request: &JsonRpcRequest) -> Option<String> {
    let method = Method::parse(&request.method)?;
    let error = validate(method, request.params.as_deref())
        .err()
        .unwrap_or_else(|| {
            MezError::new(
                MezErrorKind::NotImplemented,
                "paired Copilot callback requires bounded async native admission",
            )
        });
    Some(super::runtime_json_rpc_error(
        &request.id,
        error.kind(),
        error.message(),
    ))
}

fn invalid() -> MezError {
    MezError::invalid_args("invalid paired Copilot callback metadata")
}

fn validate(method: Method, raw: Option<&str>) -> Result<()> {
    let raw = raw
        .filter(|raw| raw.len() <= MAX_PARAMS_BYTES)
        .ok_or_else(invalid)?;
    let Value::Object(mut object) =
        crate::protocol::strict_json::decode(raw.as_bytes()).map_err(|_| invalid())?
    else {
        return Err(invalid());
    };
    if !object
        .remove("pairing_generation")
        .as_ref()
        .is_some_and(positive)
    {
        return Err(invalid());
    }
    if let Method::Hook = method {
        let server = object.remove("server_instance").ok_or_else(invalid)?;
        super::external_agents::text(
            &serde_json::json!({"server_instance": server}),
            "server_instance",
            512,
        )
        .map_err(|_| invalid())?;
        let event: HookEvent =
            serde_json::from_value(Value::Object(object)).map_err(|_| invalid())?;
        return if event.valid() {
            Ok(())
        } else {
            Err(invalid())
        };
    }

    if !object
        .remove("external_session_id")
        .as_ref()
        .is_some_and(session_id)
    {
        return Err(invalid());
    }
    if !matches!(method, Method::Attach) {
        for field in ["generation", "observer_epoch"] {
            take(&mut object, field, positive)?;
        }
        for field in ["observer_id", "observer_witness"] {
            take(&mut object, field, digest)?;
        }
    }
    match method {
        Method::Attach | Method::Hook => {}
        Method::Pulse => take(&mut object, "sequence", positive)?,
        Method::Terminal => {
            take(&mut object, "call_id", digest)?;
            validate_counters(object.remove("counters").ok_or_else(invalid)?)?;
            super::external_agents::text(&Value::Object(object.clone()), "model", 128)
                .map_err(|_| invalid())?;
            object.remove("model");
        }
        Method::Gap => take(&mut object, "reason", |value| {
            matches!(
                value.as_str(),
                Some(
                    "missing-identity"
                        | "counters-unavailable"
                        | "invalid-counters"
                        | "queue-pressure"
                        | "delivery-unavailable"
                        | "observer-lost"
                )
            )
        })?,
    }
    if object.is_empty() {
        Ok(())
    } else {
        Err(invalid())
    }
}

fn take(
    object: &mut Map<String, Value>,
    key: &str,
    check: impl FnOnce(&Value) -> bool,
) -> Result<()> {
    if object.remove(key).as_ref().is_some_and(check) {
        Ok(())
    } else {
        Err(invalid())
    }
}

fn positive(value: &Value) -> bool {
    value
        .as_u64()
        .is_some_and(|n| (1..=MAX_SAFE_INTEGER).contains(&n))
}

fn session_id(value: &Value) -> bool {
    value.as_str().is_some_and(|id| {
        (1..=128).contains(&id.len())
            && id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"._:-".contains(&b))
    })
}

fn digest(value: &Value) -> bool {
    value.as_str().is_some_and(|id| {
        id.len() == 64 && id.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    })
}

fn validate_counters(value: Value) -> Result<()> {
    if !value.as_object().is_some_and(|fields| {
        fields
            .values()
            .all(|value| value.as_u64().is_some_and(|n| n <= MAX_SAFE_INTEGER))
    }) {
        return Err(invalid());
    }
    let counters: ExternalCounters = serde_json::from_value(value).map_err(|_| invalid())?;
    counters.validate().map_err(|_| invalid())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn check(method: Method, value: &Value) -> Result<()> {
        validate(method, Some(&value.to_string()))
    }

    /// Exercise all five client projections without granting writer authority.
    #[test]
    fn paired_copilot_wire_accepts_only_exact_method_metadata() {
        let mut params = json!({"external_session_id":"session:1", "pairing_generation":2});
        check(Method::Attach, &params).unwrap();
        params["pane_id"] = json!("%1");
        assert!(check(Method::Attach, &params).is_err());
        params.as_object_mut().unwrap().remove("pane_id");
        params["generation"] = json!(1);
        params["observer_epoch"] = json!(3);
        params["observer_witness"] = json!("a".repeat(64));
        params["observer_id"] = json!("b".repeat(64));
        let mut pulse = params.clone();
        pulse["sequence"] = json!(1);
        check(Method::Pulse, &pulse).unwrap();
        pulse["sequence"] = json!(MAX_SAFE_INTEGER + 1);
        assert!(check(Method::Pulse, &pulse).is_err());
        let mut terminal = params.clone();
        terminal["call_id"] = json!("c".repeat(64));
        terminal["model"] = json!("test-model");
        terminal["counters"] = json!({"input_tokens":10,"output_tokens":5,"cached_input_tokens":7});
        check(Method::Terminal, &terminal).unwrap();
        terminal["counters"]["cache_write_input_tokens"] = json!(4);
        assert!(check(Method::Terminal, &terminal).is_err());
        terminal["counters"]["cache_write_input_tokens"] = Value::Null;
        assert!(check(Method::Terminal, &terminal).is_err());
        params["reason"] = json!("delivery-unavailable");
        check(Method::Gap, &params).unwrap();
        params["observer_epoch"] = json!(0);
        assert!(check(Method::Gap, &params).is_err());

        let mut hook = json!({"event_id":"d".repeat(32),"external_session_id":"session:1",
            "pairing_generation":2,"server_instance":"42:3:session:1","timestamp":123,
            "event":"sessionStart","session_boundary":"startup"});
        check(Method::Hook, &hook).unwrap();
        hook["event"] = json!("sessionEnd");
        assert!(check(Method::Hook, &hook).is_err());
        hook.as_object_mut().unwrap().remove("session_boundary");
        check(Method::Hook, &hook).unwrap();
    }

    #[test]
    fn paired_copilot_wire_refuses_duplicates_and_oversize_without_echoing_payload() {
        let duplicate = r#"{"pairing_generation":1,"external_session_id":"safe","external_sessio\u006e_id":"private-sentinel"}"#;
        let result = validate(Method::Attach, Some(duplicate)).unwrap_err();
        assert_eq!(result.message(), "invalid paired Copilot callback metadata");
        let oversized = format!(
            "{}{{\"pairing_generation\":1,\"external_session_id\":\"safe\"}}",
            " ".repeat(MAX_PARAMS_BYTES)
        );
        assert!(validate(Method::Attach, Some(&oversized)).is_err());
    }
}
