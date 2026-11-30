//! Product re-export of the pure external-editor settings rules.
//!
//! Parsing, argv validation and the candidate limit now live in
//! `mez-settings`; session launch, path resolution and process ownership stay
//! with the product.

pub(crate) use mez_settings::external_editor::*;
