//! Product re-export of the pure configuration value types.
//!
//! Document shape, formats, layers, diagnostics and effective-config
//! materialisation now live in `mez-config`; trusted discovery, private
//! writing and reload/rollback stay with the product.

pub use mez_config::types::*;
