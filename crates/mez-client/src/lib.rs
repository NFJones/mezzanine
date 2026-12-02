//! Client-consumable control transport mechanics. Callers supply selected,
//! authenticated streams and retain connection and route authority.

pub mod attach_negotiation;
pub mod compression;
pub mod connect;
pub mod control_exchange;
mod error;
pub mod event_stream;

#[cfg(test)]
use mez_control_wire as control;

pub use error::{ClientError, ClientErrorKind, Result};

/// ALPN identity for the original uncompressed transport contract.
pub const MEZZANINE_IROH_ALPN: &[u8] = b"mezzanine/transport/1";

/// Preface for the original Iroh event stream.
pub const MEZZANINE_IROH_EVENT_STREAM_PREFACE: &[u8] = b"mezzanine/events/1\n";
/// Preface for Iroh event stream version 2.
pub const MEZZANINE_IROH_EVENT_STREAM_V2_PREFACE: &[u8] = b"mezzanine/events/2\n";
/// Preface for Iroh event stream version 3.
pub const MEZZANINE_IROH_EVENT_STREAM_V3_PREFACE: &[u8] = b"mezzanine/events/3\n";
/// Preface for Iroh event stream version 4.
pub const MEZZANINE_IROH_EVENT_STREAM_V4_PREFACE: &[u8] = b"mezzanine/events/4\n";
/// Preface for Iroh event stream version 5.
pub const MEZZANINE_IROH_EVENT_STREAM_V5_PREFACE: &[u8] = b"mezzanine/events/5\n";

/// Compression algorithms supported by the versioned Iroh application framing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IrohCompressionCodec {
    /// Stateful Zstandard compression on the version 3 Iroh ALPN.
    ZstdStream,
    /// Stateful linked-history LZ4 compression on the version 3 Iroh ALPN.
    Lz4Stream,
    /// Zstandard compression on the version 2 Iroh ALPN.
    Zstd,
    /// LZ4 block compression on the version 2 Iroh ALPN.
    Lz4,
    /// The unchanged version 1 Iroh framing contract.
    None,
}

impl IrohCompressionCodec {
    /// Returns the stable configuration name for this codec.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ZstdStream => "zstd-stream",
            Self::Lz4Stream => "lz4-stream",
            Self::Zstd => "zstd",
            Self::Lz4 => "lz4",
            Self::None => "none",
        }
    }
}
