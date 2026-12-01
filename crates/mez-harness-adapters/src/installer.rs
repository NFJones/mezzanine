//! Catalog-registering installer entry points.
//!
//! The leaf owns transactions; this module installs the compiled vendor catalog
//! once and then delegates to the leaf so every planning call sees exact bytes.

use std::path::Path;

use mez_harness_install::error::Result;
pub use mez_harness_install::installer::{Manifest, Operation, Plan};

use crate::catalog::CompiledVendorArtifacts;

/// Registers the compiled catalog once; later calls are inert.
pub fn install() -> Result<()> {
    static CATALOG: CompiledVendorArtifacts = CompiledVendorArtifacts;
    mez_harness_install::installer::install_compiled_catalog("mezzanine", &CATALOG)
}

/// Plans one compiled artifact operation after installing the catalog.
pub fn plan(root: &Path, manifest: &Manifest, operation: Operation) -> Result<Plan> {
    install()?;
    mez_harness_install::installer::plan(root, manifest, operation)
}

/// Plans one private-root compiled artifact operation after installing the catalog.
pub fn plan_private(
    root: &Path,
    home: &Path,
    manifest: &Manifest,
    operation: Operation,
) -> Result<Plan> {
    install()?;
    mez_harness_install::installer::plan_private(root, home, manifest, operation)
}
