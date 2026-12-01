//! One process-wide compiled catalog shared by both entry points.

use crate::integrations::bootstrap::compiled_manifest;
use crate::integrations::bootstrap::installer::{Operation, install_product_catalog, plan};
use crate::storage::token_usage::new_token_usage_event_id;

/// The catalog owner and the product entry point must install the same instance.
///
/// A competing second registration fails before planning, so this drives both
/// entry points in one process and then plans through the product surface.
#[test]
fn product_and_catalog_entry_points_share_one_registration() {
    mez_harness_adapters::installer::install().unwrap();
    install_product_catalog().unwrap();

    let root = std::env::temp_dir().join(format!(
        "mez-catalog-registration-{}",
        new_token_usage_event_id()
    ));
    std::fs::create_dir(&root).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o700)).unwrap();
    }

    let manifest = compiled_manifest("pi", None).unwrap();
    plan(&root, &manifest, Operation::Install)
        .unwrap()
        .apply()
        .unwrap();
    assert!(
        plan(&root, &manifest, Operation::Install)
            .unwrap()
            .changed_paths()
            .is_empty()
    );

    plan(&root, &manifest, Operation::Uninstall).unwrap();
    std::fs::remove_dir_all(root).unwrap();
}
