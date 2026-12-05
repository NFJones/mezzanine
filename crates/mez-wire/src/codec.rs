//! Tokio codec implementation for protocol frames.
//!
//! The codec performs incremental decoding without consuming partial input and
//! enforces independent finite header and configured body limits before waiting
//! for oversized peer input. Each header scan examines at most 8 KiB.
//!
//! This module is additive and off by default; enable the `tokio-codec`
//! feature to expose `ProtocolFrameCodec`.

use tokio_util::bytes::{BufMut, BytesMut};
use tokio_util::codec::{Decoder, Encoder};

use crate::error::MezWireError;
use crate::wire::{ProtocolFrame, decode_frame_incremental, encode_frame};

/// Tokio codec for bounded content-length protocol frames.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProtocolFrameCodec {
    /// Stores the max content length value for this data structure.
    ///
    /// The field is part of the structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    max_content_length: usize,
}

impl ProtocolFrameCodec {
    /// Creates a frame codec with a maximum allowed body length.
    ///
    /// Returns an invalid-arguments error when the limit is zero.
    pub fn new(max_content_length: usize) -> crate::Result<Self> {
        if max_content_length == 0 {
            return Err(MezWireError::invalid_args(
                "protocol frame codec max content length must be greater than zero",
            ));
        }
        Ok(Self { max_content_length })
    }

    /// Returns the maximum configured body length for this codec.
    #[cfg(any(test, feature = "tokio-codec"))]
    #[allow(
        dead_code,
        reason = "test-only adapter retained for focused boundary coverage"
    )]
    pub fn max_content_length(self) -> usize {
        self.max_content_length
    }
}

impl Decoder for ProtocolFrameCodec {
    /// Defines the Item type used by this subsystem.
    ///
    /// Keeping this value documented makes the contract explicit at the module
    /// boundary and avoids relying on call-site inference.
    type Item = ProtocolFrame;
    /// Defines the Error type used by this subsystem.
    ///
    /// Keeping this value documented makes the contract explicit at the module
    /// boundary and avoids relying on call-site inference.
    type Error = MezWireError;

    /// Runs the decode operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    fn decode(
        &mut self,
        src: &mut BytesMut,
    ) -> std::result::Result<Option<Self::Item>, Self::Error> {
        let Some((frame, consumed)) = decode_frame_incremental(src, self.max_content_length)?
        else {
            return Ok(None);
        };
        let _ = src.split_to(consumed);
        Ok(Some(frame))
    }
}

impl Encoder<ProtocolFrame> for ProtocolFrameCodec {
    /// Defines the Error type used by this subsystem.
    ///
    /// Keeping this value documented makes the contract explicit at the module
    /// boundary and avoids relying on call-site inference.
    type Error = MezWireError;

    /// Runs the encode operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    fn encode(
        &mut self,
        item: ProtocolFrame,
        dst: &mut BytesMut,
    ) -> std::result::Result<(), Self::Error> {
        if item.body.len() > self.max_content_length {
            return Err(MezWireError::invalid_args(
                "protocol frame body exceeds configured limit",
            ));
        }
        dst.put_slice(&encode_frame(&item));
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wire::{MAX_PROTOCOL_HEADER_BYTES, decode_frame};

    /// Unterminated headers must fail within a finite header budget independently
    /// of the body limit, before an Iroh bridge can retain arbitrary peer bytes.
    #[test]
    fn codec_rejects_unterminated_header_over_budget() {
        let mut codec = ProtocolFrameCodec::new(1024 * 1024).unwrap();
        let mut input = BytesMut::from(vec![b'x'; 8193].as_slice());
        let error = codec.decode(&mut input).unwrap_err();
        assert_eq!(error.kind(), crate::error::MezWireErrorKind::InvalidArgs);
        assert!(error.to_string().contains("header"));
        assert_eq!(input.len(), 8193, "rejection must not consume peer input");
    }

    /// Verifies that streaming decode leaves partial input untouched and consumes a
    /// complete frame only after the remaining bytes arrive.
    #[test]
    fn codec_decodes_split_frames_without_consuming_partial_input() {
        let frame = ProtocolFrame::new("application/json", r#"{"ok":true}"#);
        let encoded = encode_frame(&frame);
        let split_at = encoded.len() - 3;
        let mut codec = ProtocolFrameCodec::new(1024).unwrap();
        let mut input = BytesMut::from(&encoded[..split_at]);

        assert_eq!(codec.decode(&mut input).unwrap(), None);
        assert_eq!(input.len(), split_at);

        input.extend_from_slice(&encoded[split_at..]);
        assert_eq!(codec.decode(&mut input).unwrap(), Some(frame));
        assert!(input.is_empty());
    }

    /// Exact-budget headers remain valid across split terminators, but a terminator
    /// beyond the budget fails even when the configured body budget is much larger.
    /// Large bodies and later buffered frames must not count toward the first header.
    #[test]
    fn header_budget_preserves_boundaries_fragmentation_and_frame_independence() {
        fn frame(header_bytes: usize, body: &str) -> String {
            let prefix = format!("Content-Length: {}\r\nX-Padding: ", body.len());
            let header = format!(
                "{prefix}{}\r\n\r\n",
                "x".repeat(header_bytes - prefix.len() - 4)
            );
            assert_eq!(header.len(), header_bytes);
            format!("{header}{body}")
        }

        let limit = MAX_PROTOCOL_HEADER_BYTES;
        let short_body = "bb";
        for header_bytes in [limit - 1, limit, limit + 1] {
            let first = if header_bytes == limit {
                frame(header_bytes, &"b".repeat(9000))
            } else {
                frame(header_bytes, short_body)
            };
            let next = encode_frame(&ProtocolFrame::new("application/json", "{}"));
            let mut complete = first.as_bytes().to_vec();
            complete.extend_from_slice(&next);
            let mut codec = ProtocolFrameCodec::new(16384).unwrap();
            let mut input = BytesMut::from(complete.as_slice());
            if header_bytes > limit {
                assert!(
                    codec
                        .decode(&mut input)
                        .unwrap_err()
                        .to_string()
                        .contains("header")
                );
                assert!(
                    decode_frame(&complete, 16384)
                        .unwrap_err()
                        .to_string()
                        .contains("header")
                );
                continue;
            }
            let (decoded, consumed) = decode_frame(&complete, 16384).unwrap();
            assert_eq!(consumed, first.len());
            assert_eq!(codec.decode(&mut input).unwrap(), Some(decoded));
            assert_eq!(
                codec.decode(&mut input).unwrap(),
                Some(ProtocolFrame::new("application/json", "{}"))
            );
            assert!(input.is_empty());
            // Fragmentation only needs two bytes to distinguish the partial-
            // header, header-only, and partial-body splits.
            let first = if header_bytes == limit {
                frame(header_bytes, short_body)
            } else {
                first
            };
            for split in [
                header_bytes - 3,
                header_bytes - 2,
                header_bytes - 1,
                header_bytes,
                first.len() - 1,
            ] {
                let mut codec = ProtocolFrameCodec::new(16384).unwrap();
                let mut partial = BytesMut::from(&first.as_bytes()[..split]);
                assert_eq!(codec.decode(&mut partial).unwrap(), None);
                assert_eq!(partial.len(), split);
                partial.extend_from_slice(&first.as_bytes()[split..]);
                assert_eq!(
                    codec.decode(&mut partial).unwrap().unwrap().body,
                    short_body
                );
                assert!(partial.is_empty());
            }
        }
        let mut codec = ProtocolFrameCodec::new(16384).unwrap();
        let mut pending = BytesMut::new();
        for _ in 0..31 {
            pending.extend_from_slice(&[b'x'; 256]);
            assert_eq!(codec.decode(&mut pending).unwrap(), None);
        }
        pending.extend_from_slice(&[b'x'; 256]);
        assert!(
            codec
                .decode(&mut pending)
                .unwrap_err()
                .to_string()
                .contains("header")
        );
    }

    /// Verifies streaming decode rejects duplicate content-length headers.
    ///
    /// The incremental codec decides whether to wait for more bytes from the header
    /// alone. This regression keeps that decision aligned with full-frame decoding
    /// by rejecting duplicate size declarations before consuming input.
    #[test]
    fn codec_rejects_duplicate_content_length_headers() {
        let mut codec = ProtocolFrameCodec::new(1024).unwrap();
        let frame = &b"Content-Length: 2\r\nContent-Length: 3\r\n\r\n{}!"[..];
        let mut input = BytesMut::from(frame);

        let error = codec.decode(&mut input).unwrap_err();

        assert_eq!(error.kind(), crate::error::MezWireErrorKind::InvalidArgs);
        assert_eq!(&input[..], frame, "rejection must not consume peer input");
    }

    /// Verifies that streaming encode writes valid frames and rejects bodies over
    /// the configured limit.
    #[test]
    fn codec_encodes_and_rejects_oversized_bodies() {
        let mut codec = ProtocolFrameCodec::new(4).unwrap();
        let mut output = BytesMut::new();

        codec
            .encode(ProtocolFrame::new("application/json", "ok"), &mut output)
            .unwrap();
        assert!(output.starts_with(b"Content-Length: 2\r\n"));

        let error = codec
            .encode(
                ProtocolFrame::new("application/json", "too-long"),
                &mut output,
            )
            .unwrap_err();
        assert_eq!(error.kind(), crate::error::MezWireErrorKind::InvalidArgs);
    }
}
