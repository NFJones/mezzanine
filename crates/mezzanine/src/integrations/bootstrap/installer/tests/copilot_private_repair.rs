//! Copilot private-journal repair and historical upgrade witnesses.
//!
//! These exercise the product-private planning branch, not catalog bytes.

use crate::integrations::bootstrap::copilot_artifact::{
    historical_attachment_manifest, historical_idle_manifest, historical_lifecycle_manifest,
    historical_manifest, historical_startup_manifest, historical_terminal_manifest, manifest,
};
use crate::integrations::bootstrap::fixtures::create_private_directory;
use crate::integrations::bootstrap::installer::{Operation, plan_private};
use crate::storage::token_usage::new_token_usage_event_id;

/// Receipt-qualified edits to the generated private hook file are preserved
/// outside vendor load paths before repair. Foreign collisions never become
/// ownership, and authored settings/hooks/credentials are not this artifact.
#[test]
fn bootstrap_copilot_private_repair_preserves_edits_and_foreign_collision() {
    let home =
        std::env::temp_dir().join(format!("mez-copilot-owned-{}", new_token_usage_event_id()));
    create_private_directory(&home).unwrap();
    let root = home.join("vendor");
    std::fs::create_dir(&root).unwrap();
    let manifest = manifest().unwrap();
    let plan = |operation| plan_private(&root, &home, &manifest, operation);
    plan(Operation::Install).unwrap().apply().unwrap();
    let file = root.join("hooks/mezzanine.json");
    let extension = root.join("extensions/mezzanine/copilot_extension.mjs");
    std::fs::write(&file, b"PRIVATE USER EDIT").unwrap();
    std::fs::write(&extension, b"PRIVATE EXTENSION EDIT").unwrap();
    let preview = plan(Operation::Install).unwrap();
    assert_eq!(std::fs::read(&file).unwrap(), b"PRIVATE USER EDIT");
    assert_eq!(
        std::fs::read(&extension).unwrap(),
        b"PRIVATE EXTENSION EDIT"
    );
    assert_eq!(preview.preserved_paths().len(), 2);
    preview.apply().unwrap();
    assert!(plan(Operation::Install).unwrap().changed_paths().is_empty());
    plan(Operation::Uninstall).unwrap().apply().unwrap();
    std::fs::write(&extension, b"FOREIGN EXTENSION").unwrap();
    assert!(plan(Operation::Install).is_err());
    assert!(!file.exists());
    assert_eq!(std::fs::read(&extension).unwrap(), b"FOREIGN EXTENSION");
    std::fs::remove_file(extension).unwrap();
    std::fs::write(&file, b"FOREIGN USER HOOK").unwrap();
    assert!(plan(Operation::Install).is_err());
    assert_eq!(std::fs::read(&file).unwrap(), b"FOREIGN USER HOOK");
    std::fs::remove_dir_all(home).unwrap();
}

/// Current hooks and extension automatically upgrade independent revisions 1-6
/// deployment bytes and receipt. Authored siblings/settings remain untouched;
/// repeat and uninstall use the current manifest without adopting a foreign file.
#[test]
fn bootstrap_copilot_revision1_upgrades_and_repeats() {
    let home = std::env::temp_dir().join(format!(
        "mez-copilot-upgrade-{}",
        new_token_usage_event_id()
    ));
    create_private_directory(&home).unwrap();
    for old in [
        historical_manifest().unwrap(),
        historical_lifecycle_manifest().unwrap(),
        historical_attachment_manifest().unwrap(),
        historical_idle_manifest().unwrap(),
        historical_startup_manifest().unwrap(),
        historical_terminal_manifest().unwrap(),
    ] {
        let root = home.join(format!("vendor-{}", old.revision));
        std::fs::create_dir(&root).unwrap();
        let current = manifest().unwrap();
        plan_private(&root, &home, &old, Operation::Install)
            .unwrap()
            .apply()
            .unwrap();
        std::fs::write(root.join("settings.json"), b"AUTHORED EXPORTER").unwrap();
        plan_private(&root, &home, &current, Operation::Install)
            .unwrap()
            .apply()
            .unwrap();
        assert!(
            plan_private(&root, &home, &current, Operation::Install)
                .unwrap()
                .changed_paths()
                .is_empty()
        );
        assert!(root.join("extensions/mezzanine/peer_helper.mjs").exists());
        let document: serde_json::Value =
            serde_json::from_slice(&std::fs::read(root.join("hooks/mezzanine.json")).unwrap())
                .unwrap();
        assert_eq!(document["hooks"].as_object().unwrap().len(), 8);
        assert_eq!(
            std::fs::read(root.join("settings.json")).unwrap(),
            b"AUTHORED EXPORTER"
        );
        plan_private(&root, &home, &current, Operation::Uninstall)
            .unwrap()
            .apply()
            .unwrap();
        assert!(!root.join("hooks/mezzanine.json").exists());
        assert!(!root.join("extensions/mezzanine/extension.mjs").exists());
        assert!(
            !root
                .join("extensions/mezzanine/copilot_lifetime.mjs")
                .exists()
        );
        assert!(!root.join("extensions/mezzanine/peer_helper.mjs").exists());
        assert!(!root.join("extensions/mezzanine/copilot_usage.mjs").exists());
        assert!(
            !root
                .join("extensions/mezzanine/copilot_extension.mjs")
                .exists()
        );
    }
    std::fs::remove_dir_all(home).unwrap();
}
