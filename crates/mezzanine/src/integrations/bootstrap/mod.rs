//! Common owned-artifact reconciliation, independent of vendor certification.
//!
//! Adapters supply compiled best-effort manifests, never user-provided executable
//! templates. JSON ownership is one exact entry, not its surrounding document;
//! whole-file ownership requires exact equality. Inspection is read-only and publication
//! uses held no-follow directory descriptors, preimage checks and a private journal.
//! No vendor binary, credential, hook trust or daemon authority is installed here.
//! An external writer can still race final check and rename: this is not atomic CAS.

/// Exact private-bundle recognition, never user-document or filename ownership.
/// Owns the documented ordinary Claude user-root mod bundle, not vendor settings.
/// Fixed request-loss reasons, independent of expense and lifecycle authority.
pub(crate) mod claude_usage_gap;
#[allow(dead_code)]
pub(crate) mod codex;
#[allow(dead_code)]
pub(crate) mod curated_client;
/// Explicit secure creation for generated positive-test HOME and state nodes.
#[cfg(test)]
pub(crate) mod fixtures;
#[allow(dead_code)]
pub(crate) mod installer;
#[allow(dead_code)]
pub(crate) mod opencode;
#[allow(dead_code)]
pub(crate) mod opencode_stream;
#[allow(dead_code)]
pub(crate) mod pi;
#[allow(dead_code)]
pub(crate) mod pi_binding;
#[allow(dead_code)]
pub(crate) mod pi_ipc;
/// Test-only descriptor qualification, not a public or hidden vendor launcher.
#[cfg(test)]
pub(crate) mod pi_launch;
#[allow(dead_code)]
pub(crate) mod pi_owner;
#[allow(dead_code)]
pub(crate) mod pi_renewal;
#[allow(dead_code)]
pub(crate) mod pi_session;
#[allow(dead_code)]
pub(crate) mod pi_transport;

/// Compiled vendor artifact surface now owned by mez-harness-adapters.
#[allow(unused_imports)]
pub(crate) use mez_harness_adapters::{
    claude_artifact, codex_artifact, copilot_artifact, cursor_artifact, history, opencode_artifact,
    persistent_client, pi_artifact,
};

pub(crate) use mez_harness_adapters::catalog::{
    compiled_history, compiled_manifest, compiled_variant_matches,
};
/// Holds exact root/ancestor absence witnesses for read-only native planning.
#[cfg(test)]
pub(crate) use mez_harness_install::root_directory;
/// Selects documented vendor user roots without I/O or authority inference.
pub(crate) mod roots;
/// Rejects ambiguous shared JSON before exact array-member reconciliation.
/// Bounded JSONC token editing, never comment-stripping publication.
pub(crate) use mez_harness_install::jsonc;
pub(crate) use mez_harness_install::publication;
#[allow(
    dead_code,
    reason = "release-qualified vendor adapters consume the common installer"
)]
pub(crate) use mez_harness_install::reconciliation;

#[cfg(test)]
mod publication_tests;
/// Bounded multi-array planning reuses exact-member ownership, not whole files.
/// Private native storage used by every compiled bootstrap CLI intent.
#[cfg(test)]
pub(crate) use mez_harness_install::state_directory;
