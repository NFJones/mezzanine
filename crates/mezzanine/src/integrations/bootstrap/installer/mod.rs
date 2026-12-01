//! Installer module: the leaf owns transactions, product owns compiled policy.

#[allow(unused_imports)]
pub(crate) use mez_harness_install::error::Result;
pub use mez_harness_install::installer::*;
#[allow(unused_imports)]
pub use mez_harness_install::publication::Change;
#[allow(unused_imports)]
pub use mez_harness_install::publication::Publisher;
#[allow(unused_imports)]
pub use mez_harness_install::publication::private_receipt_path;
#[allow(unused_imports)]
pub(crate) use mez_harness_install::reconciliation::{Artifact, Entry};
#[allow(unused_imports)]
use std::path::Path;

mod copilot;

/// Registers the compiled catalog once; later calls are inert.
///
/// The catalog owner holds the single process-wide registration so product and
/// catalog entry points cannot install competing instances.
pub fn install_product_catalog() -> Result<()> {
    mez_harness_adapters::installer::install()
}

pub fn plan(root: &Path, manifest: &Manifest, operation: Operation) -> Result<Plan> {
    install_product_catalog()?;
    mez_harness_install::installer::plan(root, manifest, operation)
}

pub fn plan_private(
    root: &Path,
    home: &Path,
    manifest: &Manifest,
    operation: Operation,
) -> Result<Plan> {
    install_product_catalog()?;
    if manifest.harness == "copilot" && super::compiled_variant_matches(manifest, manifest) {
        let publisher = Publisher::inspect_private(root, home)?;
        return copilot::plan(
            publisher,
            manifest,
            operation,
            &super::compiled_history(manifest),
        )
        .map_err(Into::into);
    }
    mez_harness_install::installer::plan_private(root, home, manifest, operation)
}

pub fn preview_recovery_private(
    root: &Path,
    home: &Path,
    manifest: &Manifest,
) -> Result<Option<RecoveryReport>> {
    install_product_catalog()?;
    mez_harness_install::installer::preview_recovery_private(root, home, manifest)
}

pub fn recover_private_report(
    root: &Path,
    home: &Path,
    manifest: &Manifest,
) -> Result<Option<RecoveryReport>> {
    install_product_catalog()?;
    mez_harness_install::installer::recover_private_report(root, home, manifest)
}

#[cfg(test)]
pub fn fixture_private_receipt(root: &Path, home: &Path, harness: &str) -> Result<Option<Vec<u8>>> {
    install_product_catalog()?;
    mez_harness_install::installer::fixture_private_receipt(root, home, harness)
}

#[cfg(test)]
/// Seeds the authored nested parent required by historical-layout fixtures.
/// Production must reject an unavailable array parent; this test-only setup
/// supplies precisely that parent at the compiled path, never relaxes planning.
pub(crate) fn fixture_seed_nested_layout(root: &Path, manifest: &Manifest) {
    install_product_catalog().expect("product catalog");
    for entry in &manifest.entries {
        if matches!(&entry.artifact,
            super::reconciliation::Artifact::JsoncArrayEntry { pointer, .. }
                if pointer == "/tui/plugin")
        {
            std::fs::write(root.join(&entry.path), br#"{"tui":{"plugin":[]}}"#).unwrap();
        }
    }
}

#[cfg(test)]
mod tests;
