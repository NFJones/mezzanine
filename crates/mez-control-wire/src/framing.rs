//! Control frame wrapping on top of the strict wire framing leaf.

use crate::error::{MezControlWireError, Result};
use mez_wire::{ProtocolFrame, decode_frame, encode_frame};

/// Content type required on every control protocol frame.
pub const CONTROL_CONTENT_TYPE: &str = "application/vnd.mezzanine.control+json; version=1";

/// Wraps one control JSON body into a framed control message.
pub fn encode_control_body(body: &str) -> Vec<u8> {
    encode_frame(&ProtocolFrame::new(CONTROL_CONTENT_TYPE, body))
}

/// Decodes one framed control message and verifies its content type.
///
/// Returns the decoded body plus the number of input bytes consumed so
/// callers can advance exactly one frame without re-parsing.
pub fn decode_control_frame(input: &[u8], max_content_length: usize) -> Result<(String, usize)> {
    let (frame, consumed) = decode_frame(input, max_content_length)?;
    if frame.content_type != CONTROL_CONTENT_TYPE {
        return Err(MezControlWireError::invalid_args(
            "unexpected control frame content type",
        ));
    }
    Ok((frame.body, consumed))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::MezControlWireErrorKind;

    #[test]
    fn control_body_round_trips_through_one_frame() {
        let body = r#"{"jsonrpc":"2.0","id":7}"#;
        let framed = encode_control_body(body);
        let (decoded, consumed) = decode_control_frame(&framed, 4096).unwrap();
        assert_eq!(decoded, body);
        assert_eq!(consumed, framed.len());
    }

    #[test]
    fn control_frames_reject_other_content_types() {
        let framed = encode_frame(&ProtocolFrame::new("application/json", "{}"));
        let error = decode_control_frame(&framed, 4096).unwrap_err();
        assert_eq!(error.kind(), MezControlWireErrorKind::InvalidArgs);
        assert_eq!(error.message(), "unexpected control frame content type");
    }

    #[test]
    fn control_frames_reject_oversized_content_lengths() {
        let framed = encode_control_body("{}");
        let error = decode_control_frame(&framed, 1).unwrap_err();
        assert_eq!(error.kind(), MezControlWireErrorKind::InvalidArgs);
        assert_eq!(error.message(), "Content-Length exceeds configured limit");
    }
}
