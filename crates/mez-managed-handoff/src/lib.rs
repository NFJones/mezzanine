//! Pure managed interactive shell handoff lifecycle.
//!
//! The reducer is deliberately free of runtime I/O: callers provide
//! correlated events and interpret declarative effects. Native proof capture,
//! PTY writes, process registry ownership, lease retirement and settlement stay
//! with the product.

pub mod handoff;

pub use handoff::*;

/// Stable identity for one adapter-owned pane process instance.
///
/// Pane ids may be reused while an older async worker is still shutting down.
/// The generation distinguishes those overlapping ownership lifetimes.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct PaneProcessInstance {
    /// Pane whose process is owned by the adapter.
    pub pane_id: String,
    /// Monotonic runtime-assigned process generation.
    pub generation: u64,
}
