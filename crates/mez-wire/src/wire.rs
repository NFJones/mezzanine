//! Wire encoding and decoding for content-length protocol frames.
//!
//! The wire layer is deliberately strict: headers must be UTF-8, body bytes
//! must match the advertised content length, and configured maximum lengths are
//! enforced before body allocation by the streaming codec.

use std::str;

use crate::error::{MezWireError, Result};

/// Decoded content-length protocol frame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProtocolFrame {
    /// MIME-style content type advertised in the frame header.
    pub content_type: String,
    /// UTF-8 body carried by the frame.
    pub body: String,
}

impl ProtocolFrame {
    /// Creates a frame from a content type and UTF-8 body.
    pub fn new(content_type: impl Into<String>, body: impl Into<String>) -> Self {
        Self {
            content_type: content_type.into(),
            body: body.into(),
        }
    }
}

/// Maximum physical header bytes, including the four-byte CRLF terminator.
/// Body budgets are independent and cannot authorize larger header scans.
pub(crate) const MAX_PROTOCOL_HEADER_BYTES: usize = 8192;

/// Encodes a protocol frame with content-length and content-type headers.
pub fn encode_frame(frame: &ProtocolFrame) -> Vec<u8> {
    let body = frame.body.as_bytes();
    let header = format!(
        "Content-Length: {}\r\nContent-Type: {}\r\n\r\n",
        body.len(),
        frame.content_type
    );
    let mut encoded = header.into_bytes();
    encoded.extend_from_slice(body);
    encoded
}

/// Decodes one complete protocol frame from a byte slice.
///
/// Returns the decoded frame and the number of consumed bytes, or an error when
/// headers are malformed, the body is incomplete, UTF-8 decoding fails, or the
/// declared content length exceeds the supplied limit.
pub fn decode_frame(input: &[u8], max_content_length: usize) -> Result<(ProtocolFrame, usize)> {
    let header_end = find_header_end(input)?
        .ok_or_else(|| MezWireError::invalid_args("protocol frame is missing header terminator"))?;
    let header = str::from_utf8(&input[..header_end])
        .map_err(|_| MezWireError::invalid_args("protocol frame headers must be UTF-8"))?;

    let mut content_length = None;
    let mut content_type = "application/json".to_string();

    for line in header.split("\r\n") {
        let Some((name, value)) = line.split_once(':') else {
            return Err(MezWireError::invalid_args(
                "malformed protocol frame header",
            ));
        };
        let name = name.trim().to_ascii_lowercase();
        let value = value.trim();
        match name.as_str() {
            "content-length" => {
                if content_length.is_some() {
                    return Err(MezWireError::invalid_args(
                        "duplicate Content-Length header",
                    ));
                }
                let parsed = value
                    .parse::<usize>()
                    .map_err(|_| MezWireError::invalid_args("invalid Content-Length header"))?;
                content_length = Some(parsed);
            }
            "content-type" => {
                content_type = value.to_string();
            }
            _ => {}
        }
    }

    let content_length = content_length
        .ok_or_else(|| MezWireError::invalid_args("missing Content-Length header"))?;
    if content_length > max_content_length {
        return Err(MezWireError::invalid_args(
            "Content-Length exceeds configured limit",
        ));
    }

    let body_start = header_end + 4;
    let body_end = body_start
        .checked_add(content_length)
        .ok_or_else(|| MezWireError::invalid_args("Content-Length overflow"))?;
    if input.len() < body_end {
        return Err(MezWireError::invalid_args("incomplete protocol frame body"));
    }

    let body = str::from_utf8(&input[body_start..body_end])
        .map_err(|_| MezWireError::invalid_args("protocol frame body must be UTF-8"))?
        .to_string();

    Ok((ProtocolFrame { content_type, body }, body_end))
}

/// Decodes available input without treating permanent framing errors as pending.
/// Partial headers and bodies return `None`; complete malformed frames fail.
pub fn decode_frame_incremental(
    input: &[u8],
    max_content_length: usize,
) -> Result<Option<(ProtocolFrame, usize)>> {
    let Some(header_end) = find_header_end(input)? else {
        return Ok(None);
    };
    let content_length = frame_content_length_from_header(&input[..header_end])?;
    if content_length > max_content_length {
        return Err(MezWireError::invalid_args(
            "Content-Length exceeds configured limit",
        ));
    }
    let body_end = (header_end + 4)
        .checked_add(content_length)
        .ok_or_else(|| MezWireError::invalid_args("Content-Length overflow"))?;
    if input.len() < body_end {
        return Ok(None);
    }
    decode_frame(input, max_content_length).map(Some)
}

/// Finds a complete header within the independent physical header budget.
/// Returns pending only while a terminator can still fit; rejects over-budget
/// headers without scanning bodies or subsequent buffered frames.
fn find_header_end(input: &[u8]) -> Result<Option<usize>> {
    let bounded = &input[..input.len().min(MAX_PROTOCOL_HEADER_BYTES)];
    if let Some(end) = bounded.windows(4).position(|window| window == b"\r\n\r\n") {
        return Ok(Some(end));
    }
    if input.len() >= MAX_PROTOCOL_HEADER_BYTES {
        return Err(MezWireError::invalid_args(
            "protocol frame header exceeds 8192-byte limit",
        ));
    }
    Ok(None)
}

/// Runs the frame content length from header operation for this subsystem.
///
/// The function keeps parsing, state changes, and error propagation in
/// the owning module so callers receive typed results instead of relying
/// on duplicated control-flow logic.
fn frame_content_length_from_header(header: &[u8]) -> Result<usize> {
    let header = str::from_utf8(header)
        .map_err(|_| MezWireError::invalid_args("protocol frame headers must be UTF-8"))?;
    let mut content_length = None;
    for line in header.split("\r\n") {
        let Some((name, value)) = line.split_once(':') else {
            return Err(MezWireError::invalid_args(
                "malformed protocol frame header",
            ));
        };
        if name.trim().eq_ignore_ascii_case("content-length") {
            if content_length.is_some() {
                return Err(MezWireError::invalid_args(
                    "duplicate Content-Length header",
                ));
            }
            content_length = Some(
                value
                    .trim()
                    .parse::<usize>()
                    .map_err(|_| MezWireError::invalid_args("invalid Content-Length header"))?,
            );
        }
    }
    content_length.ok_or_else(|| MezWireError::invalid_args("missing Content-Length header"))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Verifies that a content-length frame round-trips through direct wire helpers.
    #[test]
    fn encodes_and_decodes_content_length_frame() {
        let frame = ProtocolFrame::new("application/vnd.mezzanine.test+json", "{\"ok\":true}");

        let encoded = encode_frame(&frame);
        let (decoded, consumed) = decode_frame(&encoded, 1024).unwrap();

        assert_eq!(decoded, frame);
        assert_eq!(consumed, encoded.len());
    }

    /// Verifies that malformed frames without a content-length header are rejected.
    #[test]
    fn rejects_missing_content_length() {
        let input = b"Content-Type: application/json\r\n\r\n{}";

        let error = decode_frame(input, 1024).unwrap_err();

        assert_eq!(error.kind(), crate::error::MezWireErrorKind::InvalidArgs);
    }

    /// Verifies duplicate content-length headers are rejected consistently.
    ///
    /// Streaming and direct frame decoding both depend on the advertised body size.
    /// Duplicate length headers would otherwise let the two paths choose different
    /// body boundaries, so both same-value and conflicting duplicates must fail
    /// before any frame body is accepted.
    #[test]
    fn rejects_duplicate_content_length_headers() {
        let same_value = b"Content-Length: 2\r\nContent-Length: 2\r\n\r\n{}";
        let conflicting = b"Content-Length: 2\r\nContent-Length: 3\r\n\r\n{}!";

        let same_error = decode_frame(same_value, 1024).unwrap_err();
        let conflicting_error = decode_frame(conflicting, 1024).unwrap_err();

        assert_eq!(
            same_error.kind(),
            crate::error::MezWireErrorKind::InvalidArgs
        );
        assert_eq!(
            conflicting_error.kind(),
            crate::error::MezWireErrorKind::InvalidArgs
        );
    }

    /// Verifies that the configured maximum body size is enforced by direct decode.
    #[test]
    fn rejects_oversized_body() {
        let input = b"Content-Length: 10\r\n\r\n0123456789";

        let error = decode_frame(input, 4).unwrap_err();

        assert_eq!(error.kind(), crate::error::MezWireErrorKind::InvalidArgs);
    }
}
