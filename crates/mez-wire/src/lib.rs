//! Strict bounded wire framing and duplicate-safe JSON decoding for Mezzanine.
//!
//! The leaf owns byte framing (`wire`), the additive Tokio codec adapter
//! (`codec`, off by default), and duplicate-safe JSON decoding
//! (`strict_json`). It has no workspace dependencies: product adapters
//! preserve MIME policy, error kinds, and consumed-offset semantics at their
//! existing boundaries.

pub mod error;
pub mod strict_json;
pub mod wire;

#[cfg(feature = "tokio-codec")]
pub mod codec;
#[cfg(feature = "tokio-codec")]
pub use codec::ProtocolFrameCodec;

pub use error::{MezWireError, MezWireErrorKind, Result};
pub use wire::{ProtocolFrame, decode_frame, decode_frame_incremental, encode_frame};
