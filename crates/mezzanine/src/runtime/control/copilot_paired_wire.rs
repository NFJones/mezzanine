//! Bounded managed Copilot callback decoding, independent of native admission.
//! Neither a pairing generation nor a syntactically valid witness authorizes
//! storage, registration, renewal, or use of the ordinary pane-scoped path.

use crate::control::JsonRpcRequest;
use crate::error::{MezError, MezErrorKind, Result};
use crate::integrations::copilot_paired_hook::{HookEvent, METHOD};
use crate::storage::token_usage::ExternalCounters;
use serde_json::{Map, Value};

#[cfg(target_os = "linux")]
mod classic;
#[cfg(target_os = "linux")]
pub(crate) use classic::{ClassicCommit, ClassicObservation, ClassicObservationWork};
#[cfg(target_os = "linux")]
mod lifecycle;
#[cfg(target_os = "linux")]
mod managed;
#[cfg(target_os = "linux")]
mod observer;
#[cfg(target_os = "linux")]
mod status;
#[cfg(target_os = "linux")]
pub(super) use status::ManagedStatus;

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

/// An inert wire projection. Neither this value nor an observer selector is
/// evidence about the connected writer or the destination's current route.
#[derive(PartialEq, Eq)]
struct Callback {
    pairing_generation: u64,
    external_session_id: String,
    event: Event,
}

#[derive(PartialEq, Eq)]
enum Event {
    Hook {
        server_instance: String,
        event: HookEvent,
    },
    Attach,
    Pulse {
        observer: Observer,
        sequence: u64,
    },
    Terminal {
        observer: Observer,
        call_id: String,
        model: String,
        counters: ExternalCounters,
    },
    Gap {
        observer: Observer,
        reason: GapReason,
    },
}

#[derive(PartialEq, Eq)]
struct Observer {
    generation: u64,
    epoch: u64,
    id: String,
    witness: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "kebab-case")]
enum GapReason {
    MissingIdentity,
    CountersUnavailable,
    InvalidCounters,
    QueuePressure,
    DeliveryUnavailable,
    ObserverLost,
}

/// Valid metadata is currently refused rather than routed to a synchronous
/// handler. Replace this refusal only when the async native owner is wired.
pub(super) fn reject_without_admission(request: &JsonRpcRequest) -> Option<String> {
    let method = Method::parse(&request.method)?;
    let error = decode(method, request.params.as_deref())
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

fn decode(method: Method, raw: Option<&str>) -> Result<Callback> {
    let raw = raw
        .filter(|raw| raw.len() <= MAX_PARAMS_BYTES)
        .ok_or_else(invalid)?;
    let Value::Object(mut object) =
        crate::protocol::strict_json::decode(raw.as_bytes()).map_err(|_| invalid())?
    else {
        return Err(invalid());
    };
    let pairing_generation = take(&mut object, "pairing_generation", positive)?;
    if let Method::Hook = method {
        let server_instance = take_text(&mut object, "server_instance", 512)?;
        if object.get("session_boundary").is_some_and(Value::is_null) {
            return Err(invalid());
        }
        let event: HookEvent =
            serde_json::from_value(Value::Object(object)).map_err(|_| invalid())?;
        if !event.valid() {
            return Err(invalid());
        }
        return Ok(Callback {
            pairing_generation,
            external_session_id: event.external_session_id.clone(),
            event: Event::Hook {
                server_instance,
                event,
            },
        });
    }

    let external_session_id = take_string(&mut object, "external_session_id", session_id)?;
    let event = match method {
        Method::Hook => return Err(invalid()),
        Method::Attach => Event::Attach,
        Method::Pulse => Event::Pulse {
            observer: Observer::decode(&mut object)?,
            sequence: take(&mut object, "sequence", positive)?,
        },
        Method::Terminal => Event::Terminal {
            observer: Observer::decode(&mut object)?,
            call_id: take_string(&mut object, "call_id", digest)?,
            model: take_text(&mut object, "model", 128)?,
            counters: decode_counters(object.remove("counters").ok_or_else(invalid)?)?,
        },
        Method::Gap => Event::Gap {
            observer: Observer::decode(&mut object)?,
            reason: serde_json::from_value(object.remove("reason").ok_or_else(invalid)?)
                .map_err(|_| invalid())?,
        },
    };
    if !object.is_empty() {
        return Err(invalid());
    }
    Ok(Callback {
        pairing_generation,
        external_session_id,
        event,
    })
}

impl Observer {
    fn decode(object: &mut Map<String, Value>) -> Result<Self> {
        Ok(Self {
            generation: take(object, "generation", positive)?,
            epoch: take(object, "observer_epoch", positive)?,
            id: take_string(object, "observer_id", digest)?,
            witness: take_string(object, "observer_witness", digest)?,
        })
    }
}

fn take<T>(
    object: &mut Map<String, Value>,
    key: &str,
    project: impl FnOnce(Value) -> Option<T>,
) -> Result<T> {
    object.remove(key).and_then(project).ok_or_else(invalid)
}

fn take_string(
    object: &mut Map<String, Value>,
    key: &str,
    check: impl FnOnce(&str) -> bool,
) -> Result<String> {
    take(object, key, |value| match value {
        Value::String(value) if check(&value) => Some(value),
        _ => None,
    })
}

fn take_text(object: &mut Map<String, Value>, key: &str, max: usize) -> Result<String> {
    take_string(object, key, |value| {
        !value.trim().is_empty()
            && value.len() <= max
            && !value.chars().any(|ch| {
                ch.is_control() || matches!(ch, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
            })
    })
}

fn positive(value: Value) -> Option<u64> {
    value
        .as_u64()
        .filter(|n| (1..=MAX_SAFE_INTEGER).contains(n))
}

fn session_id(id: &str) -> bool {
    (1..=128).contains(&id.len())
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._:-".contains(&b))
}

fn digest(id: &str) -> bool {
    id.len() == 64 && id.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn decode_counters(value: Value) -> Result<ExternalCounters> {
    if !value.as_object().is_some_and(|fields| {
        fields
            .values()
            .all(|value| value.as_u64().is_some_and(|n| n <= MAX_SAFE_INTEGER))
    }) {
        return Err(invalid());
    }
    let counters: ExternalCounters = serde_json::from_value(value).map_err(|_| invalid())?;
    counters.validate().map_err(|_| invalid())?;
    Ok(counters)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn check(method: Method, value: &Value) -> Result<()> {
        decode(method, Some(&value.to_string())).map(|_| ())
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
        let decoded = decode(Method::Pulse, Some(&pulse.to_string())).unwrap();
        assert!(
            decoded
                == Callback {
                    pairing_generation: 2,
                    external_session_id: "session:1".into(),
                    event: Event::Pulse {
                        observer: Observer {
                            generation: 1,
                            epoch: 3,
                            id: "b".repeat(64),
                            witness: "a".repeat(64)
                        },
                        sequence: 1,
                    },
                }
        );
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
        hook["session_boundary"] = Value::Null;
        assert!(check(Method::Hook, &hook).is_err());
    }

    #[test]
    fn paired_copilot_wire_refuses_duplicates_and_oversize_without_echoing_payload() {
        let duplicate = r#"{"pairing_generation":1,"external_session_id":"safe","external_sessio\u006e_id":"private-sentinel"}"#;
        let result = decode(Method::Attach, Some(duplicate)).err().unwrap();
        assert_eq!(result.message(), "invalid paired Copilot callback metadata");
        let oversized = format!(
            "{}{{\"pairing_generation\":1,\"external_session_id\":\"safe\"}}",
            " ".repeat(MAX_PARAMS_BYTES)
        );
        assert!(decode(Method::Attach, Some(&oversized)).is_err());
    }
}
