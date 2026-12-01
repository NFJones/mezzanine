//! Compiled harness catalog: vendor artifacts, frozen predecessor history and owned bytes.
//!
//! Product crates keep trusted roots, variant selection, consent and orchestration;
//! this crate owns only immutable compiled artifacts and the bytes they install.
//! It depends on `mez-harness-install` and never on a product crate.

pub mod assets;
pub mod catalog;
pub mod claude_artifact;
pub mod codex_artifact;
pub mod copilot_artifact;
pub mod cursor_artifact;
pub mod history;
pub mod installer;
pub mod opencode_artifact;
pub mod persistent_client;
pub mod pi_artifact;
pub mod pi_release;

#[cfg(test)]
pub(crate) mod fixtures;

pub(crate) use mez_harness_install::error::HarnessInstallError;
pub(crate) use mez_harness_install::error::Result;
pub(crate) use mez_harness_install::reconciliation;
pub(crate) use mez_harness_install::strict_json;

pub(crate) use crate::pi_release as pi;
pub use catalog::{
    CompiledVendorArtifacts, compiled_history, compiled_manifest, compiled_predecessor_matches,
    compiled_variant_matches,
};
