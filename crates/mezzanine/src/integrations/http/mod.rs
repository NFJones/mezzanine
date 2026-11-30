//! Product HTTP boundary.
//!
//! The bounded pooled transport and its witnesses live in `mez-http`. This
//! module keeps the adapter-owned endpoint and credential selection.

pub use mez_http::*;

/// Adapter-owned search authentication and fixed endpoint execution.
pub(crate) mod search;
