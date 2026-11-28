//! Tokio codec adapter over the `mez-wire` leaf.
//!
//! The byte framing, incremental decoding, and codec policy live in the
//! dependency-free leaf. This product adapter preserves the historical
//! `MezError` boundary for constructor, encoder, and decoder failures so all
//! framed-transport callers keep their exact error kinds, `io_kind()` access,
//! and conversion paths.

use tokio_util::bytes::BytesMut;
use tokio_util::codec::{Decoder, Encoder};

use crate::error::MezError;

use mez_wire::ProtocolFrame;

/// Tokio codec for bounded content-length protocol frames.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProtocolFrameCodec {
    /// Retained leaf codec performing all length enforcement and framing I/O.
    inner: mez_wire::ProtocolFrameCodec,
}

impl ProtocolFrameCodec {
    /// Creates a frame codec with a maximum allowed body length.
    ///
    /// Returns an invalid-arguments error when the limit is zero.
    pub fn new(max_content_length: usize) -> crate::Result<Self> {
        mez_wire::ProtocolFrameCodec::new(max_content_length)
            .map_err(crate::MezError::from)
            .map(|inner| Self { inner })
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
    type Error = MezError;

    /// Runs the decode operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    fn decode(
        &mut self,
        src: &mut BytesMut,
    ) -> std::result::Result<Option<Self::Item>, Self::Error> {
        self.inner.decode(src).map_err(crate::MezError::from)
    }
}

impl Encoder<ProtocolFrame> for ProtocolFrameCodec {
    /// Defines the Error type used by this subsystem.
    ///
    /// Keeping this value documented makes the contract explicit at the module
    /// boundary and avoids relying on call-site inference.
    type Error = MezError;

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
        self.inner.encode(item, dst).map_err(crate::MezError::from)
    }
}
