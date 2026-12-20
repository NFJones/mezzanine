//! Opt-in offline fixture installer. Not an activation mode of the `mez` binary.

use mez_harness_adapters::{copilot_artifact, installer};
use mez_harness_install::{installer::plan_with_publisher, publication::Publisher};
use std::os::unix::fs::DirBuilderExt;
use std::path::Path;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    // The compiled graph pins this executable as its helper. Dispatch in this
    // process so the resolver continues to observe the actual extension parent.
    if let Some(code) = mezzanine::internal_process_exit_code() {
        std::process::exit(i32::from(code));
    }

    let args: Vec<_> = std::env::args_os().skip(1).collect();
    let [mode, home] = args.as_slice() else {
        return Err("usage: copilot_managed_fixture install <new-absolute-fixture-home>".into());
    };
    let home = Path::new(home);
    if mode != "install" || !home.is_absolute() {
        return Err("fixture installation requires a new absolute home".into());
    }
    // Do not reuse or edit any existing home or vendor installation.
    std::fs::DirBuilder::new().mode(0o700).create(home)?;
    let vendor = home.join(".copilot");
    std::fs::DirBuilder::new().mode(0o700).create(&vendor)?;
    let manifest = copilot_artifact::managed_activation_manifest(true)
        .ok_or("compiled managed fixture unavailable")?;
    // A fresh fixture deliberately chooses the owned-default variant. The
    // product planner separately tests selection and recovery over real settings.
    installer::install()?;
    let publisher = Publisher::inspect_private(&vendor, home)?;
    plan_with_publisher(publisher, &manifest, installer::Operation::Install, &[])?.apply()?;
    Ok(())
}
