//! Product content-length protocol framing and configured template rendering.
//!
//! Both the control endpoint and local message protocol use an ASCII header
//! block followed by a UTF-8 JSON body. Byte framing, the frame value, and the
//! bounded Tokio codec now live in the dependency-free `mez-wire` leaf; this
//! module re-exports them and keeps visible frame rendering in product.

/// Exposes the codec adapter module boundary.
///
/// The nested adapter keeps the historical product error boundary while the
/// leaf owns the codec implementation details.
mod codec;
/// Exposes the render module boundary.
///
/// The nested module keeps its implementation details isolated while this
/// declaration makes the boundary available to the crate.
mod render;
/// Exposes the types module boundary.
///
/// The nested module keeps its implementation details isolated while this
/// declaration makes the boundary available to the crate.
mod types;

pub use codec::ProtocolFrameCodec;
pub(crate) use mez_wire::decode_frame_incremental;
pub use mez_wire::{ProtocolFrame, decode_frame, encode_frame};
pub use render::render_frame_template;
pub use types::{FrameContext, FrameOverflow};

/// Exposes the tests module boundary.
///
/// The nested module keeps its implementation details isolated while this
/// declaration makes the boundary available to the crate.
#[cfg(test)]
mod tests;
