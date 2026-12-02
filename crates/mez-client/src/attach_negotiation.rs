//! Event-version negotiation on an already selected control stream. The
//! caller constructs the request and validates the resulting attach grant.

use std::time::Duration;

use mez_control_wire::{decode_control_frame, encode_control_body};
use serde_json::Value;
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt};

use crate::control_exchange::read_async_control_response_frames;
use crate::{ClientError, Result};

/// Returns the ordered event-version candidates for the requested attach role.
pub fn event_stream_version_candidates(role: &str) -> Result<&'static [u32]> {
    match role {
        "primary" => Ok(&[5, 4, 3, 2, 1]),
        "observer" => Ok(&[5, 4, 3, 1]),
        _ => Err(ClientError::invalid_args("unsupported Iroh requested role")),
    }
}

/// Recognizes only explicit JSON-RPC refusals for the outstanding initialize ID.
pub fn initialize_rejected_event_stream_version(body: &str, request_id: &Value) -> bool {
    let Ok(value) = mez_wire::strict_json::decode(body.as_bytes()) else {
        return false;
    };
    if value.get("jsonrpc").and_then(Value::as_str) != Some("2.0")
        || value.get("id") != Some(request_id)
        || value.get("result").is_some()
    {
        return false;
    }
    let Some(error) = value.get("error") else {
        return false;
    };
    let code = error.get("code").and_then(Value::as_i64);
    let message = error.get("message").and_then(Value::as_str);
    let mezzanine_code = error
        .get("data")
        .and_then(|data| data.get("mezzanine_code"))
        .and_then(Value::as_str);
    matches!(
        (code, message, mezzanine_code),
        (
            Some(-32003),
            Some("unsupported event stream version"),
            Some("unsupported_event_stream_version")
        ) | (
            Some(-32602),
            Some("unsupported event stream version"),
            Some("invalid_params")
        )
    )
}

/// Writes a control frame with the existing Iroh write deadline. This does
/// not flush independently: the negotiated stream bridge pumps complete frames.
pub async fn write_control_frame<S: AsyncWrite + Unpin>(
    stream: &mut S,
    body: &str,
    timeout: Duration,
) -> Result<()> {
    tokio::time::timeout(timeout, stream.write_all(&encode_control_body(body)))
        .await
        .map_err(|_| ClientError::invalid_state("Iroh control write timed out"))?
        .map_err(|_| ClientError::invalid_state("Iroh control write failed"))
}

/// Tries the supplied versions in order, changing only the version field of
/// the caller's initialize request. Only a single, correlated version refusal
/// advances the iterator. An ambiguous reply or I/O failure cannot cause replay.
/// The caller must validate the final response, even if all versions were rejected.
pub async fn initialize_with_event_versions<S: AsyncRead + AsyncWrite + Unpin>(
    stream: &mut S,
    mut request: Value,
    versions: &[u32],
    timeout: Duration,
    limit: usize,
) -> Result<(String, u32)> {
    let request_id = request
        .get("id")
        .filter(|id| id.is_string() || id.is_i64() || id.is_u64());
    let Some(request_id) = request_id.cloned().filter(|_| {
        request.get("jsonrpc").and_then(Value::as_str) == Some("2.0")
            && request.get("method").and_then(Value::as_str) == Some("control/initialize")
    }) else {
        return Err(ClientError::invalid_state(
            "invalid local Iroh initialize request",
        ));
    };
    let mut candidates = versions.iter().copied().peekable();
    while let Some(version) = candidates.next() {
        let params = request
            .get_mut("params")
            .and_then(Value::as_object_mut)
            .ok_or_else(|| ClientError::invalid_state("invalid local Iroh initialize request"))?;
        params.insert("event_stream_version".into(), Value::from(version));
        write_control_frame(stream, &request.to_string(), timeout).await?;
        let response = tokio::time::timeout(
            timeout,
            read_async_control_response_frames(stream, limit, 1),
        )
        .await
        .map_err(|_| ClientError::invalid_state("Iroh attach response timed out"))??;
        let (body, consumed) = decode_control_frame(&response, limit)
            .map_err(|error| ClientError::invalid_args(error.message()))?;
        if consumed != response.len() {
            return Err(ClientError::invalid_state(
                "Iroh server sent more than one response frame at once",
            ));
        }
        if candidates.peek().is_none()
            || !initialize_rejected_event_stream_version(&body, &request_id)
        {
            return Ok((body, version));
        }
    }
    Err(ClientError::invalid_args(
        "Iroh attach requires at least one event stream version",
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use tokio::io::AsyncReadExt;

    const REFUSAL: &str = r#"{"jsonrpc":"2.0","id":"cli-init","error":{"code":-32003,"message":"unsupported event stream version","data":{"mezzanine_code":"unsupported_event_stream_version"}}}"#;
    const GRANT: &str = r#"{"jsonrpc":"2.0","id":"cli-init","result":{}}"#;

    /// Exercise the actual framed exchange: only an exact refusal can produce
    /// a second write, and that write must retain all other request fields.
    #[tokio::test]
    async fn initialize_retries_only_explicit_refusals_in_order_on_the_same_stream() {
        let legacy = r#"{"jsonrpc":"2.0","id":"cli-init","error":{"code":-32602,"message":"unsupported event stream version","data":{"mezzanine_code":"invalid_params"}}}"#;
        let unrelated = REFUSAL.replace("unsupported event stream version", "unauthorized");
        let wrong_id = REFUSAL.replace("cli-init", "other");
        let missing_id = REFUSAL.replace(r#""id":"cli-init","#, "");
        let duplicate_id = REFUSAL.replace(r#""id":"cli-init""#, r#""id":"other","id":"cli-init""#);
        let mixed_reply = REFUSAL.replace(r#""error":"#, r#""result":{},"error":"#);
        let original = json!({"jsonrpc":"2.0", "id":"cli-init", "method":"control/initialize", "params":{"requested_role":"observer", "authentication":{"mechanism":"fixture"}}});
        for (replies, expected_version) in [
            (&[REFUSAL, legacy, GRANT][..], 3),
            (&[REFUSAL, legacy, legacy][..], 3),
            (&[unrelated.as_str()][..], 5),
            (&[wrong_id.as_str()][..], 5),
            (&[missing_id.as_str()][..], 5),
            (&[duplicate_id.as_str()][..], 5),
            (&[mixed_reply.as_str()][..], 5),
            (&["not JSON"][..], 5),
        ] {
            let (mut client, mut server) = tokio::io::duplex(8192);
            let exchange = async {
                let result = initialize_with_event_versions(
                    &mut client,
                    original.clone(),
                    &[5, 4, 3],
                    Duration::from_secs(2),
                    8192,
                )
                .await
                .unwrap();
                client.shutdown().await.unwrap();
                result
            };
            let peer = async {
                for (version, reply) in [5, 4, 3].into_iter().zip(replies) {
                    let bytes = read_async_control_response_frames(&mut server, 8192, 1)
                        .await
                        .unwrap();
                    let mut expected = original.clone();
                    expected["params"]["event_stream_version"] = json!(version);
                    assert_eq!(bytes, encode_control_body(&expected.to_string()));
                    server.write_all(&encode_control_body(reply)).await.unwrap();
                }
                assert_eq!(server.read(&mut [0]).await.unwrap(), 0, "unexpected retry");
            };
            let ((body, version), ()) = tokio::join!(exchange, peer);
            assert_eq!(body, *replies.last().unwrap());
            assert_eq!(version, expected_version);
        }
    }

    #[tokio::test]
    async fn initialize_refuses_surplus_and_never_writes_non_initialize_requests() {
        let (mut client, mut server) = tokio::io::duplex(8192);
        let timeout = Duration::from_secs(2);
        let mut request =
            json!({"jsonrpc":"2.0", "id":"cli-init", "method":"session/get", "params":{}});
        let error =
            initialize_with_event_versions(&mut client, request.clone(), &[5, 4], timeout, 8192)
                .await
                .unwrap_err();
        assert_eq!(error.message(), "invalid local Iroh initialize request");

        request["method"] = json!("control/initialize");
        let exchange = async {
            let error =
                initialize_with_event_versions(&mut client, request, &[5, 4], timeout, 8192)
                    .await
                    .unwrap_err();
            client.shutdown().await.unwrap();
            assert_eq!(
                error.message(),
                "Iroh server sent more than one response frame at once"
            );
        };
        let peer = async {
            let bytes = read_async_control_response_frames(&mut server, 8192, 1)
                .await
                .unwrap();
            let (body, _) = decode_control_frame(&bytes, 8192).unwrap();
            assert_eq!(
                serde_json::from_str::<Value>(&body).unwrap(),
                json!({"jsonrpc":"2.0", "id":"cli-init", "method":"control/initialize", "params":{"event_stream_version":5}})
            );
            let mut replies = encode_control_body(REFUSAL);
            replies.extend(encode_control_body(GRANT));
            server.write_all(&replies).await.unwrap();
            assert_eq!(server.read(&mut [0]).await.unwrap(), 0, "unexpected retry");
        };
        tokio::join!(exchange, peer);
    }
}
