//! Control framing adapter.
//!
//! Frame bytes, content-type verification, and consumed-offset semantics are
//! owned by the `mez-control-wire` leaf. This boundary keeps the dispatch-backed
//! test helpers that exercise the full product request path.

pub use mez_control_wire::encode_control_body;

use crate::error::{MezError, Result};

/// Decodes one framed control message through the wire leaf, preserving the
/// product error boundary and exact diagnostics.
pub fn decode_control_frame(input: &[u8], max_content_length: usize) -> Result<(String, usize)> {
    mez_control_wire::decode_control_frame(input, max_content_length).map_err(MezError::from)
}

#[cfg(test)]
use super::dispatch::{ControlConnectionState, dispatch_control_request_for_connection};
#[cfg(test)]
use super::{ControlIdempotencyCache, Session};

/// Runs the handle control frame operation for this subsystem.
///
/// The function keeps parsing, state changes, and error propagation in
/// the owning module so callers receive typed results instead of relying
/// on duplicated control-flow logic.
#[cfg(test)]
pub fn handle_control_frame(
    input: &[u8],
    max_content_length: usize,
    session: &mut Session,
    connection: &mut ControlConnectionState,
    idempotency: &mut ControlIdempotencyCache,
) -> Result<(Vec<u8>, usize)> {
    let (body, consumed) = decode_control_frame(input, max_content_length)?;
    let response = dispatch_control_request_for_connection(&body, session, connection, idempotency);
    Ok((encode_control_body(&response), consumed))
}

/// Runs the handle control frames operation for this subsystem.
///
/// The function keeps parsing, state changes, and error propagation in
/// the owning module so callers receive typed results instead of relying
/// on duplicated control-flow logic.
#[cfg(test)]
pub fn handle_control_frames(
    input: &[u8],
    max_content_length: usize,
    session: &mut Session,
    connection: &mut ControlConnectionState,
    idempotency: &mut ControlIdempotencyCache,
) -> Result<(Vec<u8>, usize)> {
    let mut offset = 0usize;
    let mut output = Vec::new();
    while offset < input.len() {
        let (body, consumed) = decode_control_frame(&input[offset..], max_content_length)?;
        let response =
            dispatch_control_request_for_connection(&body, session, connection, idempotency);
        output.extend_from_slice(&encode_control_body(&response));
        offset += consumed;
    }
    Ok((output, offset))
}

#[cfg(test)]
mod wire_parity {
    /// The leaf advertises the same primary capacity the mux enforces.
    #[test]
    fn attached_primary_capacity_matches_mux_limit() {
        assert_eq!(
            mez_control_wire::MAX_ATTACHED_PRIMARY_CLIENTS,
            mez_mux::session::MAX_ATTACHED_PRIMARY_CLIENTS
        );
    }
}
