//! Installer test fixtures retained with the product harness.

use super::*;
use std::fs;
use std::os::unix::fs::PermissionsExt;

mod private_journals;

/// Current and recognized historical private files may be missing without
/// blocking reinstall/upgrade or uninstall. Preview does not create absent
/// parents, actual repair has recoverable intent, and forged omission of a
/// missing required file is still refused. Shared documents and authored
/// siblings are not mistaken for private-file absence or deletion authority.
#[test]
fn bootstrap_installer_repairs_missing_private_files_and_recovers() {
    use super::super::reconciliation::Artifact;
    for harness in ["pi", "opencode"] {
        let current = if harness == "opencode" {
            super::super::opencode_artifact::historical_manifest()
        } else {
            super::super::compiled_manifest(harness, None).unwrap()
        };
        let oldest = super::super::compiled_history(&current).pop().unwrap();
        for target in [&oldest, &current] {
            for operation in [Operation::Install, Operation::Uninstall] {
                let root = std::env::temp_dir().join(format!(
                    "mez-missing-private-{}",
                    crate::storage::token_usage::new_token_usage_event_id()
                ));
                fs::create_dir(&root).unwrap();
                fs::write(root.join("authored"), b"preserved").unwrap();
                plan(&root, target, Operation::Install)
                    .unwrap()
                    .apply()
                    .unwrap();
                for entry in &target.entries {
                    if matches!(entry.artifact, Artifact::File { .. }) {
                        fs::remove_file(root.join(&entry.path)).unwrap();
                    }
                }
                // Remove empty generated leaf directories, not any authored
                // sibling or shared document; preview must keep them absent.
                for entry in &target.entries {
                    let parent = root.join(&entry.path).parent().unwrap().to_path_buf();
                    if parent != root
                        && parent.is_dir()
                        && fs::read_dir(&parent).unwrap().next().is_none()
                    {
                        fs::remove_dir(parent).unwrap();
                    }
                }
                let before = tree_snapshot(&root);
                let repair = plan(&root, &current, operation).unwrap();
                assert_eq!(tree_snapshot(&root), before);
                assert!(!repair.changed_paths().is_empty());
                if matches!(operation, Operation::Install) {
                    repair.publisher().stop_after.set(Some(1));
                    assert!(repair.apply().is_err());
                    let journal_path = root.join(".mez-bootstrap-journal");
                    let journal = fs::read(&journal_path).unwrap();
                    let mut forged: serde_json::Value = serde_json::from_slice(&journal).unwrap();
                    let missing = current
                        .entries
                        .iter()
                        .find(|entry| {
                            matches!(entry.artifact, Artifact::File { .. })
                                && !root.join(&entry.path).exists()
                        })
                        .expect("repair interruption leaves a required private artifact absent");
                    let changes = forged["changes"].as_array_mut().unwrap();
                    let count = changes.len();
                    changes.retain(|change| change["path"] != missing.path);
                    assert_eq!(changes.len(), count - 1);
                    fs::write(&journal_path, serde_json::to_vec(&forged).unwrap()).unwrap();
                    let unchanged = tree_snapshot(&root);
                    assert!(preview_recovery(&root, &current).is_err());
                    assert!(plan(&root, &current, operation).is_err());
                    assert_eq!(tree_snapshot(&root), unchanged);
                    fs::write(&journal_path, &journal).unwrap();
                    plan(&root, &current, operation).unwrap().apply().unwrap();
                    for entry in &current.entries {
                        if let Artifact::File { bytes } = &entry.artifact {
                            assert_eq!(fs::read(root.join(&entry.path)).unwrap(), *bytes);
                        }
                    }
                } else {
                    repair.apply().unwrap();
                    assert!(
                        !root
                            .join(format!("mez-bootstrap-ownership-{harness}.json"))
                            .exists()
                    );
                }
                assert_eq!(fs::read(root.join("authored")).unwrap(), b"preserved");
                assert!(!root.join(".mez-bootstrap-journal").exists());
                assert!(
                    plan(&root, &current, operation)
                        .unwrap()
                        .changed_paths()
                        .is_empty()
                );
                fs::remove_dir_all(root).unwrap();
            }
        }
    }
}

/// Captures temporary fixture tree bytes and modes without following links.
/// Sorted relative entries qualify preview nonmutation, including absent
/// lock/stage files and parent creation, not merely journal byte equality.
fn tree_snapshot(root: &Path) -> Vec<(String, u32, Option<Vec<u8>>)> {
    fn visit(root: &Path, path: &Path, entries: &mut Vec<(String, u32, Option<Vec<u8>>)>) {
        let metadata = fs::symlink_metadata(path).unwrap();
        entries.push((
            path.strip_prefix(root).unwrap().to_str().unwrap().into(),
            metadata.permissions().mode(),
            metadata.is_file().then(|| fs::read(path).unwrap()),
        ));
        if metadata.is_dir() {
            for entry in fs::read_dir(path).unwrap() {
                visit(root, &entry.unwrap().path(), entries);
            }
        }
    }
    let mut entries = Vec::new();
    visit(root, root, &mut entries);
    entries.sort_by(|left, right| left.0.cmp(&right.0));
    entries
}

/// Current Pi19 and every exact frozen Pi18..2 target, plus the existing
/// historical OpenCode basis and its five predecessors, can be interrupted
/// at every artifact/receipt boundary, then normally installed or uninstalled.
/// Preview is tree-identical without even recreating the removed fixture lock;
/// settlement preserves authored files, reaches requested current state once,
/// and a second normal plan has neither recovery nor publication work.
#[test]
fn bootstrap_normal_recovery_all_targets_boundaries_and_requested_operations() {
    for harness in ["pi", "opencode"] {
        let current = if harness == "opencode" {
            super::super::opencode_artifact::historical_manifest()
        } else {
            super::super::compiled_manifest(harness, None).unwrap()
        };
        let mut targets = super::super::compiled_history(&current);
        assert_eq!(targets.len(), if harness == "pi" { 17 } else { 5 });
        if harness == "pi" {
            assert_eq!(current.revision, 19);
            assert!(
                (2..=18).all(|revision| targets.iter().any(|target| target.revision == revision))
            );
        }
        targets.push(current.clone());
        for target in targets {
            for original in [Operation::Install, Operation::Uninstall] {
                for requested in [Operation::Install, Operation::Uninstall] {
                    for boundary in 1..=target.entries.len() + 1 {
                        let root = std::env::temp_dir().join(format!(
                            "mez-auto-recovery-matrix-{}",
                            crate::storage::token_usage::new_token_usage_event_id()
                        ));
                        fs::create_dir(&root).unwrap();
                        fs::write(root.join("authored"), b"preserved").unwrap();
                        if matches!(original, Operation::Uninstall) {
                            plan(&root, &target, Operation::Install)
                                .unwrap()
                                .apply()
                                .unwrap();
                        }
                        let accepted = plan(&root, &target, original).unwrap();
                        assert_eq!(accepted.changes().len(), target.entries.len() + 1);
                        accepted.publisher().stop_after.set(Some(boundary));
                        assert!(accepted.apply().is_err());
                        fs::remove_file(root.join(".mez-bootstrap-lock")).unwrap();
                        let before = tree_snapshot(&root);
                        let refresh = plan(&root, &current, requested).unwrap();
                        assert!(refresh.recovery_pending());
                        assert!(!refresh.changed_paths().is_empty());
                        assert_eq!(tree_snapshot(&root), before);
                        refresh.apply().unwrap();
                        let receipt_path =
                            root.join(format!("mez-bootstrap-ownership-{harness}.json"));
                        if matches!(requested, Operation::Install) {
                            let receipt: Receipt =
                                serde_json::from_slice(&fs::read(receipt_path).unwrap()).unwrap();
                            assert_eq!(receipt.manifest, current);
                        } else {
                            assert!(!receipt_path.exists());
                        }
                        assert_eq!(fs::read(root.join("authored")).unwrap(), b"preserved");
                        assert!(!root.join(".mez-bootstrap-journal").exists());
                        let repeat = plan(&root, &current, requested).unwrap();
                        assert!(!repeat.recovery_pending());
                        assert!(repeat.changed_paths().is_empty());
                        repeat.apply().unwrap();
                        fs::remove_dir_all(root).unwrap();
                    }
                }
            }
        }
    }
}

/// An inspected pending journal is fenced by exact serialized identity,
/// compiled authorization and the root/preimage/lock boundary. Changing even
/// valid formatting, removing intent, forging effects, drifting an omitted
/// path, replacing the root or acquiring a competing lock must prevent any
/// recovery publication; a new legitimate preview can be retried separately.
#[test]
fn bootstrap_normal_recovery_rejects_stale_and_unauthorized_plans() {
    let current = super::super::compiled_manifest("pi", None).unwrap();
    let target = super::super::compiled_history(&current).pop().unwrap();
    for alteration in [
        "bytes",
        "removed",
        "forged",
        "preimage",
        "requested-path",
        "root",
        "lock",
    ] {
        let root = std::env::temp_dir().join(format!(
            "mez-auto-recovery-stale-{}",
            crate::storage::token_usage::new_token_usage_event_id()
        ));
        fs::create_dir(&root).unwrap();
        let accepted = plan(&root, &target, Operation::Install).unwrap();
        accepted.publisher().stop_after.set(Some(1));
        assert!(accepted.apply().is_err());
        let refresh = plan(&root, &current, Operation::Install).unwrap();
        let journal_path = root.join(".mez-bootstrap-journal");
        let journal = fs::read(&journal_path).unwrap();
        let moved = root.with_extension("moved");
        let mut holder = None;
        match alteration {
            "bytes" => {
                let value: serde_json::Value = serde_json::from_slice(&journal).unwrap();
                fs::write(&journal_path, serde_json::to_vec_pretty(&value).unwrap()).unwrap();
            }
            "removed" => fs::remove_file(&journal_path).unwrap(),
            "forged" => {
                let mut value: serde_json::Value = serde_json::from_slice(&journal).unwrap();
                value["intent"]["manifest"]["revision"] = 999.into();
                fs::write(&journal_path, serde_json::to_vec(&value).unwrap()).unwrap();
                assert!(plan(&root, &current, Operation::Install).is_err());
            }
            "preimage" => {
                fs::write(root.join(&target.entries[0].path), b"foreign edit").unwrap();
                assert!(plan(&root, &current, Operation::Install).is_err());
            }
            "requested-path" => {
                let entry = current
                    .entries
                    .iter()
                    .find(|entry| !target.entries.iter().any(|old| old.path == entry.path))
                    .expect("current adapter adds a request-only destination");
                assert!(
                    !refresh
                        .pending()
                        .unwrap()
                        .changes
                        .iter()
                        .any(|change| change.path == entry.path)
                );
                fs::write(root.join(&entry.path), b"foreign requested path").unwrap();
            }
            "root" => {
                fs::rename(&root, &moved).unwrap();
                fs::create_dir(&root).unwrap();
                fs::write(root.join("authored"), b"replacement root").unwrap();
            }
            "lock" => holder = Some(Publisher::open(&root).unwrap()),
            _ => unreachable!(),
        }
        let before = tree_snapshot(&root);
        let error = refresh.apply().expect_err("stale plan must reject");
        if alteration == "requested-path" {
            assert!(
                error
                    .to_string()
                    .contains("bootstrap inspected preimage changed; no publication")
            );
        }
        assert_eq!(tree_snapshot(&root), before, "{alteration}");
        drop(holder);
        if moved.exists() {
            assert_eq!(
                fs::read(moved.join(".mez-bootstrap-journal")).unwrap(),
                journal
            );
            fs::remove_dir_all(moved).unwrap();
        }
        fs::remove_dir_all(root).unwrap();
    }
}

/// Failure inside combined recovery preserves original intent; failure in
/// the subsequent current refresh preserves requested intent instead. Both
/// original install and uninstall are exercised through the same retained
/// publisher, then ordinary retry reaches current state without duplicate
/// effects or authored-file loss. Receipt identity proves phase ordering.
#[test]
fn bootstrap_normal_recovery_and_refresh_interruptions_keep_exact_phase() {
    let current = super::super::compiled_manifest("pi", None).unwrap();
    let target = super::super::compiled_history(&current).remove(0);
    for original in [Operation::Install, Operation::Uninstall] {
        for phase in ["recovery", "refresh"] {
            let root = std::env::temp_dir().join(format!(
                "mez-combined-interruption-{}",
                crate::storage::token_usage::new_token_usage_event_id()
            ));
            fs::create_dir(&root).unwrap();
            fs::write(root.join("authored"), b"preserved").unwrap();
            if matches!(original, Operation::Uninstall) {
                plan(&root, &target, Operation::Install)
                    .unwrap()
                    .apply()
                    .unwrap();
            }
            let accepted = plan(&root, &target, original).unwrap();
            let boundary = if phase == "recovery" {
                1
            } else {
                accepted.changes().len()
            };
            accepted.publisher().stop_after.set(Some(boundary));
            assert!(accepted.apply().is_err());
            let refresh = plan(&root, &current, Operation::Install).unwrap();
            refresh
                .publisher()
                .stop_after
                .set(Some(if phase == "recovery" { 2 } else { 1 }));
            assert!(refresh.apply().is_err());
            let journal: serde_json::Value =
                serde_json::from_slice(&fs::read(root.join(".mez-bootstrap-journal")).unwrap())
                    .unwrap();
            let intent: Intent = serde_json::from_value(journal["intent"].clone()).unwrap();
            if phase == "recovery" {
                assert_eq!(intent.manifest, target);
                assert_eq!(
                    serde_json::to_value(intent.operation).unwrap(),
                    serde_json::to_value(original).unwrap()
                );
            } else {
                assert_eq!(intent.manifest, current);
                assert!(matches!(intent.operation, Operation::Install));
                let receipt_path = root.join("mez-bootstrap-ownership-pi.json");
                if matches!(original, Operation::Install) {
                    let receipt: Receipt =
                        serde_json::from_slice(&fs::read(receipt_path).unwrap()).unwrap();
                    assert_eq!(receipt.manifest, target);
                } else {
                    assert!(!receipt_path.exists());
                }
            }
            plan(&root, &current, Operation::Install)
                .unwrap()
                .apply()
                .unwrap();
            let repeat = plan(&root, &current, Operation::Install).unwrap();
            assert!(!repeat.recovery_pending());
            assert!(repeat.changed_paths().is_empty());
            assert_eq!(fs::read(root.join("authored")).unwrap(), b"preserved");
            fs::remove_dir_all(root).unwrap();
        }
    }
}

/// Normal current installation previews the exact post-recovery refresh
/// without altering the pending historical journal or any artifact. Apply
/// then completes the original target and refreshes current artifacts,
/// preserving authored siblings and leaving an idempotent current receipt.
#[test]
fn bootstrap_normal_plan_recovers_historical_target_before_refresh() {
    let current = super::super::compiled_manifest("pi", None).unwrap();
    let target = super::super::compiled_history(&current).remove(0);
    let root = std::env::temp_dir().join(format!(
        "mez-auto-recovery-{}",
        crate::storage::token_usage::new_token_usage_event_id()
    ));
    fs::create_dir(&root).unwrap();
    fs::write(root.join("authored"), b"preserved").unwrap();
    let accepted = plan(&root, &target, Operation::Install).unwrap();
    accepted.publisher().stop_after.set(Some(1));
    assert!(accepted.apply().is_err());
    let journal = fs::read(root.join(".mez-bootstrap-journal")).unwrap();
    let refresh = plan(&root, &current, Operation::Install)
        .expect("normal preview must admit recognized pending recovery");
    assert!(!refresh.changed_paths().is_empty());
    assert_eq!(
        fs::read(root.join(".mez-bootstrap-journal")).unwrap(),
        journal
    );
    refresh.apply().unwrap();
    let receipt: Receipt =
        serde_json::from_slice(&fs::read(root.join("mez-bootstrap-ownership-pi.json")).unwrap())
            .unwrap();
    assert_eq!(receipt.manifest, current);
    assert_eq!(fs::read(root.join("authored")).unwrap(), b"preserved");
    assert!(!root.join(".mez-bootstrap-journal").exists());
    assert!(
        plan(&root, &current, Operation::Install)
            .unwrap()
            .changed_paths()
            .is_empty()
    );
    fs::remove_dir_all(root).unwrap();
}

/// Every frozen target remains recoverable for its original install or
/// uninstall, even when the caller selects the latest compiled adapter.
/// After settlement, normal current reconciliation remains idempotent and
/// unrelated authored siblings survive both historical operations.
#[test]
fn bootstrap_recovery_all_frozen_targets_keep_original_operation() {
    for harness in ["pi", "opencode"] {
        let current = super::super::compiled_manifest(harness, None).unwrap();
        let history = super::super::compiled_history(&current);
        assert_eq!(
            history.len(),
            if harness == "pi" { 17 } else { 38 },
            "all frozen targets must remain qualified for {harness}"
        );
        if harness == "pi" {
            assert_eq!(current.revision, 19);
            assert_eq!(history[0].revision, 18);
            assert!(
                (2..=18).all(|revision| history.iter().any(|target| target.revision == revision))
            );
        }
        assert!(history.iter().any(|target| target.revision == 9));
        for target in history {
            for operation in [Operation::Install, Operation::Uninstall] {
                let root = std::env::temp_dir().join(format!(
                    "mez-all-pending-targets-{}",
                    crate::storage::token_usage::new_token_usage_event_id()
                ));
                super::super::fixtures::create_private_directory(&root).unwrap();
                fs::write(root.join("authored"), b"preserved").unwrap();
                if target.entries.iter().any(|entry| {
                    matches!(
                        entry.artifact,
                        super::super::reconciliation::Artifact::JsoncArrayEntry { .. }
                    )
                }) {
                    fixture_seed_nested_layout(&root, &target);
                    if matches!(operation, Operation::Uninstall) {
                        plan_private(&root, &root, &target, Operation::Install)
                            .unwrap()
                            .apply()
                            .unwrap();
                    }
                    let accepted = plan_private(&root, &root, &target, operation).unwrap();
                    accepted.fixture_interrupt_after(1);
                    assert!(accepted.apply().is_err());
                    assert!(
                        preview_recovery_private(&root, &root, &current)
                            .unwrap()
                            .is_some()
                    );
                    assert!(recover_private(&root, &root, &current).unwrap());
                    let inspected = Publisher::inspect_private(&root, &root).unwrap();
                    let receipt = inspected
                        .read(&super::super::publication::private_receipt_path(harness).unwrap())
                        .unwrap();
                    if matches!(operation, Operation::Install) {
                        let receipt: Receipt =
                            serde_json::from_slice(receipt.as_deref().unwrap()).unwrap();
                        assert_eq!(receipt.manifest, target);
                    } else {
                        assert!(receipt.is_none());
                    }
                    assert_eq!(fs::read(root.join("authored")).unwrap(), b"preserved");
                    plan_private(&root, &root, &current, Operation::Install)
                        .unwrap()
                        .apply()
                        .unwrap();
                    assert!(
                        plan_private(&root, &root, &current, Operation::Install)
                            .unwrap()
                            .changed_paths()
                            .is_empty()
                    );
                    assert!(!recover_private(&root, &root, &current).unwrap());
                    fs::remove_dir_all(root).unwrap();
                    continue;
                }
                if matches!(operation, Operation::Uninstall) {
                    plan(&root, &target, Operation::Install)
                        .unwrap()
                        .apply()
                        .unwrap();
                }
                let accepted = plan(&root, &target, operation).unwrap();
                accepted.publisher().stop_after.set(Some(1));
                assert!(accepted.apply().is_err());
                let journal = fs::read(root.join(".mez-bootstrap-journal")).unwrap();
                assert!(preview_recovery(&root, &current).unwrap().is_some());
                assert_eq!(
                    fs::read(root.join(".mez-bootstrap-journal")).unwrap(),
                    journal
                );
                assert!(recover(&root, &current).unwrap());
                let receipt_path = root.join(format!("mez-bootstrap-ownership-{harness}.json"));
                if matches!(operation, Operation::Install) {
                    let receipt: Receipt =
                        serde_json::from_slice(&fs::read(&receipt_path).unwrap()).unwrap();
                    assert_eq!(receipt.manifest, target);
                } else {
                    assert!(!receipt_path.exists());
                }
                assert_eq!(fs::read(root.join("authored")).unwrap(), b"preserved");
                plan_private(&root, &root, &current, Operation::Install)
                    .unwrap()
                    .apply()
                    .unwrap();
                assert!(
                    plan_private(&root, &root, &current, Operation::Install)
                        .unwrap()
                        .changed_paths()
                        .is_empty()
                );
                assert!(!recover(&root, &current).unwrap());
                fs::remove_dir_all(root).unwrap();
            }
        }
    }
}

/// A selected current adapter must recognize a genuinely accepted pending
/// historical target, finish its original immutable bytes/receipt, then
/// permit a separate current reconciliation. Substituting current bytes
/// while interpreting the old journal would corrupt forward recovery.
#[test]
fn bootstrap_recovery_current_selection_finishes_historical_pending_target() {
    let current = super::super::compiled_manifest("pi", None).unwrap();
    let historical = super::super::compiled_history(&current).remove(0);
    let root = std::env::temp_dir().join(format!(
        "mez-historical-pending-{}",
        crate::storage::token_usage::new_token_usage_event_id()
    ));
    fs::create_dir(&root).unwrap();
    let accepted = plan(&root, &historical, Operation::Install).unwrap();
    accepted.publisher().stop_after.set(Some(1));
    assert!(accepted.apply().is_err());
    let journal = fs::read(root.join(".mez-bootstrap-journal")).unwrap();
    let original_value: serde_json::Value = serde_json::from_slice(&journal).unwrap();
    for kind in ["harness", "revision", "artifact", "receipt"] {
        let mut forged = original_value.clone();
        match kind {
            "harness" => forged["intent"]["manifest"]["harness"] = "opencode".into(),
            "revision" => forged["intent"]["manifest"]["revision"] = 999.into(),
            "artifact" => {
                forged["changes"][0]["after"] = serde_json::json!(b"forged artifact".to_vec())
            }
            "receipt" => {
                let changes = forged["changes"].as_array_mut().unwrap();
                let receipt = changes
                    .iter_mut()
                    .find(|change| change["path"] == "mez-bootstrap-ownership-pi.json")
                    .unwrap();
                receipt["after"] = serde_json::json!(receipt_bytes(&current).unwrap());
            }
            _ => unreachable!(),
        }
        let bytes = serde_json::to_vec(&forged).unwrap();
        fs::write(root.join(".mez-bootstrap-journal"), &bytes).unwrap();
        assert!(preview_recovery(&root, &current).is_err());
        assert!(recover(&root, &current).is_err());
        assert_eq!(
            fs::read(root.join(".mez-bootstrap-journal")).unwrap(),
            bytes
        );
        assert!(!root.join("mez-bootstrap-ownership-pi.json").exists());
    }
    fs::write(root.join(".mez-bootstrap-journal"), &journal).unwrap();
    assert!(
        preview_recovery(&root, &current)
            .expect("known historical target remains recoverable")
            .is_some()
    );
    assert_eq!(
        fs::read(root.join(".mez-bootstrap-journal")).unwrap(),
        journal
    );
    assert!(recover(&root, &current).unwrap());
    let receipt: Receipt =
        serde_json::from_slice(&fs::read(root.join("mez-bootstrap-ownership-pi.json")).unwrap())
            .unwrap();
    assert_eq!(receipt.manifest, historical);
    plan(&root, &current, Operation::Install)
        .unwrap()
        .apply()
        .unwrap();
    assert!(
        plan(&root, &current, Operation::Install)
            .unwrap()
            .changed_paths()
            .is_empty()
    );
    fs::remove_dir_all(root).unwrap();
}

/// Public preview and recovery use the same frozen compiled predecessor
/// history after a genuine interrupted upgrade. Neither a preview nor the
/// later settlement requires a caller-supplied historical authority list.
#[test]
fn bootstrap_recovery_preview_and_apply_share_compiled_upgrade_history() {
    let current = super::super::compiled_manifest("pi", None).unwrap();
    let previous = super::super::compiled_history(&current).remove(0);
    let root = std::env::temp_dir().join(format!(
        "mez-preview-upgrade-{}",
        crate::storage::token_usage::new_token_usage_event_id()
    ));
    fs::create_dir(&root).unwrap();
    plan(&root, &previous, Operation::Install)
        .unwrap()
        .apply()
        .unwrap();
    let accepted = plan(&root, &current, Operation::Install).unwrap();
    assert!(!accepted.changed_paths().is_empty());
    accepted.publisher().stop_after.set(Some(1));
    assert!(accepted.apply().is_err());
    let journal = fs::read(root.join(".mez-bootstrap-journal")).unwrap();
    assert!(preview_recovery(&root, &current).unwrap().is_some());
    assert_eq!(
        fs::read(root.join(".mez-bootstrap-journal")).unwrap(),
        journal
    );
    assert!(recover(&root, &current).unwrap());
    assert!(
        plan(&root, &current, Operation::Install)
            .unwrap()
            .changed_paths()
            .is_empty()
    );
    assert!(preview_recovery(&root, &current).unwrap().is_none());
    fs::remove_dir_all(root).unwrap();
}

/// Missing selected roots produce a complete read-only install preview,
/// retaining a native ancestor/absence witness. Apply may create only that
/// destination tree; noop uninstall stays absent and recovery cannot invent
/// a new root merely to discover that no accepted journal exists.
#[test]
fn bootstrap_installer_missing_root_preview_materializes_only_on_install() {
    let parent = std::env::temp_dir().join(format!(
        "mez-missing-root-{}",
        crate::storage::token_usage::new_token_usage_event_id()
    ));
    fs::create_dir(&parent).unwrap();
    let root = parent.join("config/vendor");
    let manifest = Manifest {
        harness: "fixture".into(),
        revision: 1,
        vendor_version: "test-only".into(),
        entries: vec![Entry {
            path: "nested/owned".into(),
            artifact: super::super::reconciliation::Artifact::File {
                bytes: b"owned".to_vec(),
            },
        }],
    };
    let accepted =
        plan(&root, &manifest, Operation::Install).expect("missing root must remain inspectable");
    assert_eq!(
        accepted.changed_paths(),
        ["nested/owned", "mez-bootstrap-ownership-fixture.json"]
    );
    assert_eq!(fs::read_dir(&parent).unwrap().count(), 0);
    let removed = plan(&root, &manifest, Operation::Uninstall).unwrap();
    assert!(removed.changed_paths().is_empty());
    removed.apply().unwrap();
    assert!(!parent.join("config").exists());
    assert!(recover(&root, &manifest).is_err());
    assert!(!parent.join("config").exists());
    accepted.apply().unwrap();
    assert_eq!(fs::read(root.join("nested/owned")).unwrap(), b"owned");
    assert!(root.join("mez-bootstrap-ownership-fixture.json").is_file());
    assert!(
        plan(&root, &manifest, Operation::Install)
            .unwrap()
            .changed_paths()
            .is_empty()
    );
    fs::remove_dir_all(parent).unwrap();
}

/// Inspection must create no lock, journal, receipt, stage or parent and
/// must not contend with another cooperating publisher. Publication alone
/// acquires ownership; rejection leaves every planned artifact untouched.
#[test]
fn bootstrap_installer_planning_is_read_only_and_publication_owns_lock() {
    let root = std::env::temp_dir().join(format!(
        "mez-readonly-plan-{}",
        crate::storage::token_usage::new_token_usage_event_id()
    ));
    fs::create_dir(&root).unwrap();
    fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).unwrap();
    fs::write(root.join("authored.json"), b"{\"user\":true}\n").unwrap();
    let manifest = Manifest {
        harness: "fixture".into(),
        revision: 1,
        vendor_version: "test-only".into(),
        entries: vec![Entry {
            path: "nested/owned".into(),
            artifact: super::super::reconciliation::Artifact::File {
                bytes: b"owned".to_vec(),
            },
        }],
    };
    let first = plan(&root, &manifest, Operation::Install).unwrap();
    assert_eq!(
        fs::read_dir(&root).unwrap().count(),
        1,
        "inspection mutated vendor root"
    );
    let second = plan(&root, &manifest, Operation::Install).unwrap();
    let holder = Publisher::open(&root).unwrap();
    assert!(
        plan(&root, &manifest, Operation::Install).is_ok(),
        "inspection acquired a cooperating writer lock"
    );
    assert!(first.apply().is_err());
    assert!(!root.join("nested").exists());
    assert!(!root.join(".mez-bootstrap-journal").exists());
    assert!(!root.join("mez-bootstrap-ownership-fixture.json").exists());
    drop(holder);
    second.apply().unwrap();
    assert_eq!(fs::read(root.join("nested/owned")).unwrap(), b"owned");
    assert_eq!(
        fs::read(root.join("authored.json")).unwrap(),
        b"{\"user\":true}\n"
    );
    fs::remove_dir_all(root).unwrap();
}

/// Apply revalidates all inspected bytes, even artifacts unchanged by an
/// upgrade and no-op receipt plans. A newly pending journal or replaced root
/// must reject before artifact publication, not retarget a held descriptor.
#[test]
fn bootstrap_installer_inspected_plan_revalidates_unchanged_noop_and_root() {
    let root = std::env::temp_dir().join(format!(
        "mez-plan-preimages-{}",
        crate::storage::token_usage::new_token_usage_event_id()
    ));
    fs::create_dir(&root).unwrap();
    fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).unwrap();
    let manifest = Manifest {
        harness: "fixture".into(),
        revision: 1,
        vendor_version: "test-only".into(),
        entries: vec![Entry {
            path: "owned".into(),
            artifact: super::super::reconciliation::Artifact::File {
                bytes: b"owned".to_vec(),
            },
        }],
    };
    plan(&root, &manifest, Operation::Install)
        .unwrap()
        .apply()
        .unwrap();
    let noop = plan(&root, &manifest, Operation::Install).unwrap();
    assert!(noop.changed_paths().is_empty());
    fs::write(root.join("owned"), b"edited").unwrap();
    assert!(noop.apply().is_err());
    fs::write(root.join("owned"), b"owned").unwrap();
    let mut upgraded = manifest.clone();
    upgraded.revision = 2;
    let receipt = fs::read(root.join("mez-bootstrap-ownership-fixture.json")).unwrap();
    let upgrade = plan_with_history(
        &root,
        &upgraded,
        Operation::Install,
        std::slice::from_ref(&manifest),
    )
    .unwrap();
    fs::write(root.join("owned"), b"foreign").unwrap();
    assert!(upgrade.apply().is_err());
    assert_eq!(
        fs::read(root.join("mez-bootstrap-ownership-fixture.json")).unwrap(),
        receipt
    );
    assert!(!root.join(".mez-bootstrap-journal").exists());
    fs::write(root.join("owned"), b"owned").unwrap();
    let pending = plan(&root, &manifest, Operation::Install).unwrap();
    fs::write(root.join(".mez-bootstrap-journal"), b"pending").unwrap();
    assert!(pending.apply().is_err());
    assert_eq!(fs::read(root.join("owned")).unwrap(), b"owned");
    fs::remove_file(root.join(".mez-bootstrap-journal")).unwrap();
    let stale_root = plan(&root, &manifest, Operation::Install).unwrap();
    let moved = root.with_extension("moved");
    fs::rename(&root, &moved).unwrap();
    fs::create_dir(&root).unwrap();
    assert!(stale_root.apply().is_err());
    assert_eq!(fs::read_dir(&root).unwrap().count(), 0);
    fs::remove_dir_all(root).unwrap();
    fs::remove_dir_all(moved).unwrap();
}

/// Recovery must bind the selected compiled release and original directory
/// object, and recompute every change rather than trusting journal payloads.
#[test]
fn bootstrap_installer_recovery_rejects_wrong_authority_and_extra_changes() {
    let root = std::env::temp_dir().join(format!(
        "mez-recovery-authority-{}",
        crate::storage::token_usage::new_token_usage_event_id()
    ));
    let copy = root.with_extension("copy");
    for path in [&root, &copy] {
        fs::create_dir(path).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
    }
    let manifest = Manifest {
        harness: "fixture".into(),
        revision: 1,
        vendor_version: "test-only".into(),
        entries: vec![Entry {
            path: "owned".into(),
            artifact: super::super::reconciliation::Artifact::File {
                bytes: b"owned".to_vec(),
            },
        }],
    };
    let accepted = plan(&root, &manifest, Operation::Install).unwrap();
    accepted.publisher().stop_after.set(Some(1));
    assert!(accepted.apply().is_err());
    let journal_path = root.join(".mez-bootstrap-journal");
    let original = fs::read(&journal_path).unwrap();
    fs::remove_file(root.join(".mez-bootstrap-lock")).unwrap();
    let preview = preview_recovery(&root, &manifest).unwrap().unwrap();
    assert!(preview.contains(&"owned".to_string()));
    assert_eq!(fs::read(&journal_path).unwrap(), original);
    assert!(!root.join(".mez-bootstrap-lock").exists());
    let holder = Publisher::open(&root).unwrap();
    assert_eq!(
        preview_recovery(&root, &manifest).unwrap().unwrap(),
        preview
    );
    drop(holder);
    let mut wrong = manifest.clone();
    wrong.harness = "other".into();
    assert!(preview_recovery(&root, &wrong).is_err());
    assert!(recover(&root, &wrong).is_err());
    wrong = manifest.clone();
    wrong.vendor_version = "different-release".into();
    assert!(preview_recovery(&root, &wrong).is_err());
    assert!(recover(&root, &wrong).is_err());
    fs::write(copy.join(".mez-bootstrap-journal"), &original).unwrap();
    fs::write(copy.join("owned"), b"owned").unwrap();
    assert!(preview_recovery(&copy, &manifest).is_err());
    assert!(recover(&copy, &manifest).is_err());
    let mut wrong_version: serde_json::Value = serde_json::from_slice(&original).unwrap();
    wrong_version["version"] = 999.into();
    fs::write(&journal_path, serde_json::to_vec(&wrong_version).unwrap()).unwrap();
    assert!(preview_recovery(&root, &manifest).is_err());
    fs::write(&journal_path, &original).unwrap();
    fs::write(root.join("owned"), b"foreign preimage").unwrap();
    assert!(preview_recovery(&root, &manifest).is_err());
    assert_eq!(fs::read(root.join("owned")).unwrap(), b"foreign preimage");
    assert_eq!(fs::read(&journal_path).unwrap(), original);
    fs::write(root.join("owned"), b"owned").unwrap();
    let mut forged: serde_json::Value = serde_json::from_slice(&original).unwrap();
    forged["changes"]
        .as_array_mut()
        .unwrap()
        .push(serde_json::json!({
            "path":"unrelated", "before":b"authored".to_vec(), "after":null,
        }));
    fs::write(root.join("unrelated"), b"authored").unwrap();
    fs::write(&journal_path, serde_json::to_vec(&forged).unwrap()).unwrap();
    assert!(preview_recovery(&root, &manifest).is_err());
    assert!(recover(&root, &manifest).is_err());
    assert_eq!(fs::read(root.join("unrelated")).unwrap(), b"authored");
    assert!(!root.join("mez-bootstrap-ownership-fixture.json").exists());
    fs::write(&journal_path, original).unwrap();
    assert!(recover(&root, &manifest).unwrap());
    assert!(!recover(&root, &manifest).unwrap());
    assert!(
        plan(&root, &manifest, Operation::Install)
            .unwrap()
            .changed_paths()
            .is_empty()
    );
    fs::remove_dir_all(root).unwrap();
    fs::remove_dir_all(copy).unwrap();
}

/// Serialized receipts count against admission bounds: a large byte-array
/// payload is rejected during planning, while admitted payloads remain valid
/// through apply, repeat and uninstall, not just the artifact-write phase.
#[test]
fn bootstrap_installer_receipt_bounds_are_checked_before_publication() {
    let root = std::env::temp_dir().join(format!(
        "mez-receipt-bounds-{}",
        crate::storage::token_usage::new_token_usage_event_id()
    ));
    fs::create_dir(&root).unwrap();
    fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).unwrap();
    let mut manifest = Manifest {
        harness: "fixture".into(),
        revision: 1,
        vendor_version: "test-only".into(),
        entries: vec![Entry {
            path: "owned".into(),
            artifact: super::super::reconciliation::Artifact::File {
                bytes: vec![b'x'; 300 * 1024],
            },
        }],
    };
    assert!(plan(&root, &manifest, Operation::Install).is_err());
    assert!(!root.join("owned").exists());
    assert!(!root.join(".mez-bootstrap-journal").exists());
    manifest.entries[0].artifact = super::super::reconciliation::Artifact::File {
        bytes: vec![b'x'; 200 * 1024],
    };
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
    plan(&root, &manifest, Operation::Uninstall)
        .unwrap()
        .apply()
        .unwrap();
    assert!(!root.join("owned").exists());
    fs::remove_dir_all(root).unwrap();
}

/// A shaped receipt must never manufacture ownership of an unrelated file,
/// even if its asserted preimage matches current bytes exactly.
#[test]
fn bootstrap_installer_forged_receipt_cannot_delete_unrelated_file() {
    let root = std::env::temp_dir().join(format!(
        "mez-forged-receipt-{}",
        crate::storage::token_usage::new_token_usage_event_id()
    ));
    fs::create_dir(&root).unwrap();
    fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).unwrap();
    let manifest = Manifest {
        harness: "fixture".into(),
        revision: 1,
        vendor_version: "test-only".into(),
        entries: vec![Entry {
            path: "owned".into(),
            artifact: super::super::reconciliation::Artifact::File {
                bytes: b"owned".to_vec(),
            },
        }],
    };
    let mut forged = manifest.clone();
    forged.entries[0].path = "unrelated".into();
    fs::write(root.join("unrelated"), b"owned").unwrap();
    fs::write(
        root.join("mez-bootstrap-ownership-fixture.json"),
        serde_json::to_vec(&Receipt {
            schema: 1,
            manifest: forged,
        })
        .unwrap(),
    )
    .unwrap();
    assert!(plan(&root, &manifest, Operation::Uninstall).is_err());
    assert_eq!(fs::read(root.join("unrelated")).unwrap(), b"owned");
    fs::remove_dir_all(root).unwrap();
}

/// Receipts authorize only previously accepted entries: repeat is byte-stable,
/// upgrade preserves unrelated values, uninstall removes only owned state.
#[test]
fn bootstrap_installer_receipts_preserve_authored_state() {
    let root = std::env::temp_dir().join(format!(
        "mez-installer-{}",
        crate::storage::token_usage::new_token_usage_event_id()
    ));
    fs::create_dir(&root).unwrap();
    fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).unwrap();
    fs::write(root.join("settings.json"), br#"{"hooks":{},"user":7}"#).unwrap();
    let mut manifest = Manifest {
        harness: "fixture".into(),
        revision: 1,
        vendor_version: "test-only".into(),
        entries: vec![Entry {
            path: "settings.json".into(),
            artifact: super::super::reconciliation::Artifact::JsonEntry {
                pointer: "/hooks/mez".into(),
                value: serde_json::json!({"fixed_argv":["mez","harness-event"]}),
            },
        }],
    };
    plan(&root, &manifest, Operation::Install)
        .unwrap()
        .apply()
        .unwrap();
    let bytes = fs::read(root.join("settings.json")).unwrap();
    let repeated = plan(&root, &manifest, Operation::Install).unwrap();
    assert!(repeated.changed_paths().is_empty());
    repeated.apply().unwrap();
    assert_eq!(fs::read(root.join("settings.json")).unwrap(), bytes);
    let previous = manifest.clone();
    manifest.revision = 2;
    plan_with_history(&root, &manifest, Operation::Install, &[previous])
        .unwrap()
        .apply()
        .unwrap();
    plan(&root, &manifest, Operation::Uninstall)
        .unwrap()
        .apply()
        .unwrap();
    let result: serde_json::Value =
        serde_json::from_slice(&fs::read(root.join("settings.json")).unwrap()).unwrap();
    assert_eq!(result["user"], 7);
    assert!(result["hooks"].get("mez").is_none());
    assert!(
        plan(&root, &manifest, Operation::Uninstall)
            .unwrap()
            .changed_paths()
            .is_empty()
    );
    fs::remove_dir_all(root).unwrap();
}

mod copilot_private_repair;

mod registration;
