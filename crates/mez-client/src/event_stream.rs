//! Negotiated event-stream admission and frame consumption. The caller owns
//! the connection, selects the negotiated version, and interprets event bodies.

use mez_control_wire::{CONTROL_CONTENT_TYPE, decode_control_frame};

use crate::compression::{IrohCompressionPolicy, IrohStreamDecoder};
use crate::{
    ClientError, IrohCompressionCodec, MEZZANINE_IROH_EVENT_STREAM_PREFACE,
    MEZZANINE_IROH_EVENT_STREAM_V2_PREFACE, MEZZANINE_IROH_EVENT_STREAM_V3_PREFACE,
    MEZZANINE_IROH_EVENT_STREAM_V4_PREFACE, MEZZANINE_IROH_EVENT_STREAM_V5_PREFACE, Result,
};

/// Accepts the next unidirectional stream and verifies its exact negotiated
/// preface. Callers supply the deadline and retain connection-close policy.
pub async fn accept_negotiated_stream(
    connection: &iroh::endpoint::Connection,
    version: u32,
) -> Result<iroh::endpoint::RecvStream> {
    let expected = match version {
        1 => MEZZANINE_IROH_EVENT_STREAM_PREFACE,
        2 => MEZZANINE_IROH_EVENT_STREAM_V2_PREFACE,
        3 => MEZZANINE_IROH_EVENT_STREAM_V3_PREFACE,
        4 => MEZZANINE_IROH_EVENT_STREAM_V4_PREFACE,
        5 => MEZZANINE_IROH_EVENT_STREAM_V5_PREFACE,
        _ => {
            return Err(ClientError::invalid_args(
                "unsupported negotiated Iroh event stream version",
            ));
        }
    };
    let mut stream = tokio::select! {
        accepted = connection.accept_uni() => accepted.map_err(|_| {
            ClientError::invalid_state("failed to accept negotiated Iroh event stream")
        })?,
        _ = connection.closed() => {
            return Err(ClientError::invalid_state(
                "Iroh connection closed before the negotiated event stream arrived",
            ));
        }
    };
    let mut preface = vec![0; expected.len()];
    stream
        .read_exact(&mut preface)
        .await
        .map_err(|_| ClientError::invalid_state("Iroh event stream preface was truncated"))?;
    if preface != expected {
        return Err(ClientError::invalid_state(
            "Iroh event stream used an unsupported preface or version",
        ));
    }
    Ok(stream)
}

/// Decodes one control event and reports its exact wire length. Incomplete
/// input does not advance the streaming decoder. After a decoding or body
/// acceptance failure the caller must retire this stream, not replay a record.
pub fn decode_event_frame(
    pending: &[u8],
    compression: IrohCompressionPolicy,
    decoder: Option<&mut IrohStreamDecoder>,
    max_content_length: usize,
) -> Result<Option<(String, usize)>> {
    if compression.codec() == IrohCompressionCodec::None {
        let Some((frame, consumed)) =
            mez_wire::decode_frame_incremental(pending, max_content_length)
                .map_err(|_| ClientError::invalid_args("invalid plaintext Iroh event frame"))?
        else {
            return Ok(None);
        };
        if frame.content_type != CONTROL_CONTENT_TYPE {
            return Err(ClientError::invalid_args(
                "unexpected plaintext Iroh event content type",
            ));
        }
        return Ok(Some((frame.body, consumed)));
    }

    if compression.is_streaming() {
        let decoder = decoder.ok_or_else(|| {
            ClientError::invalid_state("stateful Iroh event stream omitted its decoder")
        })?;
        if decoder.policy() != compression {
            return Err(ClientError::invalid_state(
                "Iroh event stream decoder does not match the negotiated compression policy",
            ));
        }
        return decoder
            .decode_record(pending)?
            .map(|record| {
                decode_exact_body(record.as_bytes(), max_content_length)
                    .map(|body| (body, record.consumed()))
            })
            .transpose();
    }

    if pending.len() < IrohCompressionPolicy::envelope_header_length() {
        return Ok(None);
    }
    let consumed = compression.declared_envelope_length(pending)?;
    if pending.len() < consumed {
        return Ok(None);
    }
    let decoded = compression.decode_frame(&pending[..consumed])?;
    Ok(Some((
        decode_exact_body(&decoded, max_content_length)?,
        consumed,
    )))
}

fn decode_exact_body(bytes: &[u8], max_content_length: usize) -> Result<String> {
    let (body, consumed) = decode_control_frame(bytes, max_content_length)
        .map_err(|error| ClientError::invalid_args(error.message()))?;
    if consumed != bytes.len() {
        return Err(ClientError::invalid_args(
            "negotiated Iroh event envelope must contain exactly one frame",
        ));
    }
    Ok(body)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::compression::{IrohFrameCompressionMode, IrohStreamEncoder};

    /// Identity records are readable by either codec, so a successful decode
    /// alone cannot establish that the negotiated codec and cap were used.
    #[test]
    fn streaming_event_decoder_requires_the_exact_negotiated_policy() {
        let policy =
            IrohCompressionPolicy::new(IrohCompressionCodec::Lz4Stream, 0, 1, 1024).unwrap();
        let body = r#"{"jsonrpc":"2.0","method":"runtime/event"}"#;
        let frame = mez_control_wire::encode_control_body(body);
        let record = IrohStreamEncoder::new(policy)
            .unwrap()
            .encode_frame(&frame, IrohFrameCompressionMode::IdentityOnly)
            .unwrap();
        for mismatched in [
            IrohCompressionPolicy::new(IrohCompressionCodec::ZstdStream, 0, 1, 1024).unwrap(),
            IrohCompressionPolicy::new(IrohCompressionCodec::Lz4Stream, 0, 1, 2048).unwrap(),
        ] {
            let mut decoder = IrohStreamDecoder::new(mismatched).unwrap();
            let error = decode_event_frame(record.as_bytes(), policy, Some(&mut decoder), 1024)
                .unwrap_err();
            assert_eq!(
                error.message(),
                "Iroh event stream decoder does not match the negotiated compression policy"
            );
        }
        let mut decoder = IrohStreamDecoder::new(policy).unwrap();
        assert_eq!(
            decode_event_frame(record.as_bytes(), policy, Some(&mut decoder), 1024).unwrap(),
            Some((body.to_owned(), record.as_bytes().len()))
        );
    }
}
