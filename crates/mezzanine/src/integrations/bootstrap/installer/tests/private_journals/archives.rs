//! Private generated-helper preservation and archive-before-file recovery.

use super::*;

/// Immutable preimage from one completed install. Only the vendor tree and
/// one exact receipt are reusable; each fault row binds its own private state.
struct PiArchivePreimage {
    vendor: Vec<(String, u32, Option<Vec<u8>>)>,
    receipt: Vec<u8>,
}

impl PiArchivePreimage {
    fn install(old: &Manifest) -> Self {
        let fixture = Fixture::new();
        fixture
            .plan(old, Operation::Install)
            .unwrap()
            .apply()
            .unwrap();
        assert!(!fixture.journal().exists());
        assert!(!fixture.root.join(".mez-bootstrap-journal").exists());
        let receipt = fixture_private_receipt(&fixture.root, &fixture.home, "pi")
            .unwrap()
            .unwrap();
        let decoded: Receipt = serde_json::from_slice(&receipt).unwrap();
        assert_eq!(decoded.schema, 1);
        assert_eq!(&decoded.manifest, old);
        let mut vendor = tree_snapshot(&fixture.root);
        vendor.retain(|(path, _, _)| path != ".mez-bootstrap-lock");
        for (path, _, bytes) in &vendor {
            let kind = fs::symlink_metadata(fixture.root.join(path))
                .unwrap()
                .file_type();
            assert!(
                kind.is_dir() || (kind.is_file() && bytes.is_some()),
                "{path}"
            );
        }
        Self { vendor, receipt }
    }

    fn fresh_fixture(&self) -> Fixture {
        let fixture = Fixture::new();
        // Snapshot entries are in path order, so parents precede their leaves.
        for (path, mode, bytes) in &self.vendor {
            let destination = fixture.root.join(path);
            if let Some(bytes) = bytes {
                fs::write(&destination, bytes).unwrap();
            } else if !path.is_empty() {
                fs::create_dir(&destination).unwrap();
            }
            // Keep inherited setgid on directories, not just access bits.
            fs::set_permissions(&destination, fs::Permissions::from_mode(mode & 0o7777)).unwrap();
        }
        assert_eq!(tree_snapshot(&fixture.root), self.vendor);
        let mut state =
            StateDirectory::inspect(&fixture.home, &File::open(&fixture.root).unwrap()).unwrap();
        state.acquire().unwrap();
        state
            .publish(
                "ownership-pi.json",
                None,
                Some(&self.receipt),
                self.receipt.len(),
            )
            .unwrap();
        drop(state);
        assert_eq!(
            fixture_private_receipt(&fixture.root, &fixture.home, "pi")
                .unwrap()
                .as_deref(),
            Some(self.receipt.as_slice())
        );
        fixture
    }
}

/// A compiled receipt qualifies exact duplicate registrations, not lookalike
/// authored values. Current private planning collapses duplicates at the first
/// owned position, or removes all exact copies on uninstall, preserving siblings.
/// Every interrupted effect must recover once; historical v3 journals must not
/// acquire this relaxed reconciliation merely by changing their version label.
#[test]
fn bootstrap_private_array_duplicates_reconcile_and_recover_without_sibling_loss() {
    let current = crate::integrations::bootstrap::compiled_manifest("opencode", None).unwrap();
    let owned = "./plugins/mezzanine/opencode_tui.mjs";
    for operation in [Operation::Install, Operation::Uninstall] {
        let probe = Fixture::new();
        probe
            .plan(&current, Operation::Install)
            .unwrap()
            .apply()
            .unwrap();
        let input = serde_json::to_vec(&serde_json::json!({
            "plugin": ["user-a", owned, ["user-b", {"enabled": true}], owned, "user-c", owned],
            "theme": "authored"
        }))
        .unwrap();
        fs::write(probe.root.join("tui.json"), &input).unwrap();
        let effects = probe.plan(&current, operation).unwrap().changes().len();
        for boundary in 1..=effects {
            let fixture = Fixture::new();
            fixture
                .plan(&current, Operation::Install)
                .unwrap()
                .apply()
                .unwrap();
            fs::write(fixture.root.join("tui.json"), &input).unwrap();
            let before = tree_snapshot(&fixture.workspace);
            let accepted = fixture.plan(&current, operation).unwrap();
            assert_eq!(tree_snapshot(&fixture.workspace), before);
            assert!(accepted.intent().archives.is_empty());
            accepted.fixture_interrupt_after(boundary);
            assert!(accepted.apply().is_err());
            let original = fs::read(fixture.journal()).unwrap();
            let mut journal: serde_json::Value = serde_json::from_slice(&original).unwrap();
            journal["version"] = 3.into();
            fs::write(fixture.journal(), serde_json::to_vec(&journal).unwrap()).unwrap();
            let before = tree_snapshot(&fixture.workspace);
            assert!(recover_private(&fixture.root, &fixture.home, &current).is_err());
            assert_eq!(tree_snapshot(&fixture.workspace), before);
            fs::write(fixture.journal(), &original).unwrap();
            assert!(recover_private(&fixture.root, &fixture.home, &current).unwrap());
            assert!(!recover_private(&fixture.root, &fixture.home, &current).unwrap());
            let document: serde_json::Value =
                serde_json::from_slice(&fs::read(fixture.root.join("tui.json")).unwrap()).unwrap();
            let expected = if matches!(operation, Operation::Install) {
                serde_json::json!(["user-a", owned, ["user-b", {"enabled": true}], "user-c"])
            } else {
                serde_json::json!(["user-a", ["user-b", {"enabled": true}], "user-c"])
            };
            assert_eq!(document["plugin"], expected);
            assert_eq!(document["theme"], "authored");
            assert!(
                fixture
                    .plan(&current, operation)
                    .unwrap()
                    .changed_paths()
                    .is_empty()
            );
        }
    }
    let fixture = Fixture::new();
    fs::write(
        fixture.root.join("tui.json"),
        serde_json::to_vec(&serde_json::json!({"plugin": [owned, owned]})).unwrap(),
    )
    .unwrap();
    let before = tree_snapshot(&fixture.workspace);
    assert!(fixture.plan(&current, Operation::Install).is_err());
    assert_eq!(tree_snapshot(&fixture.workspace), before);
}

/// Names every shipped Pi archive basis independently; a changing catalog
/// must update this list instead of silently dropping recovery coverage.
macro_rules! pi_archive_recovery_cases {
    ($($name:ident: $revision:literal),+ $(,)?) => {
        $(
            #[test]
            fn $name() {
                recover_pi_package_metadata($revision);
            }
        )+

        #[test]
        fn pi_archive_recovery_revision_census() {
            let current = crate::integrations::bootstrap::compiled_manifest("pi", None).unwrap();
            let mut revisions = crate::integrations::bootstrap::compiled_history(&current)
                .into_iter()
                .chain(std::iter::once(current))
                .map(|target| target.revision)
                .collect::<Vec<_>>();
            revisions.sort_unstable();
            assert_eq!(revisions, [$($revision),+]);
        }
    };
}

pi_archive_recovery_cases! {
    pi_archive_recovery_02: 2, pi_archive_recovery_03: 3, pi_archive_recovery_04: 4,
    pi_archive_recovery_05: 5, pi_archive_recovery_06: 6, pi_archive_recovery_07: 7,
    pi_archive_recovery_08: 8, pi_archive_recovery_09: 9, pi_archive_recovery_10: 10,
    pi_archive_recovery_11: 11, pi_archive_recovery_12: 12, pi_archive_recovery_13: 13,
    pi_archive_recovery_14: 14, pi_archive_recovery_15: 15, pi_archive_recovery_16: 16,
    pi_archive_recovery_17: 17, pi_archive_recovery_18: 18, pi_archive_recovery_19: 19,
    pi_archive_recovery_20: 20, pi_archive_recovery_21: 21,
}

/// The private Pi loader package is generated metadata, not shared vendor config.
/// Every interruption must preserve the exact edited bytes before repair or
/// removal, with a write-free preview and byte-exact, idempotent settlement.
fn recover_pi_package_metadata(revision: u32) {
    use crate::integrations::bootstrap::reconciliation::Artifact;
    let current = crate::integrations::bootstrap::compiled_manifest("pi", None).unwrap();
    let path = "extensions/mezzanine/package.json";
    let edited = b"{\n  \"private\": true, \"authored\": \"preserve exactly\"\n}\n";
    let expected = match &current
        .entries
        .iter()
        .find(|entry| entry.path == path)
        .unwrap()
        .artifact
    {
        Artifact::File { bytes } => bytes,
        _ => unreachable!(),
    };
    let history = crate::integrations::bootstrap::compiled_history(&current);
    let old = std::iter::once(&current)
        .chain(&history)
        .find(|target| target.revision == revision)
        .unwrap();
    let preimage = PiArchivePreimage::install(old);
    for operation in [Operation::Install, Operation::Uninstall] {
        let prepare = || {
            let fixture = preimage.fresh_fixture();
            fs::write(fixture.root.join(path), edited).unwrap();
            fixture
        };
        let first = prepare();
        let run = |fixture: Fixture, boundary, expected_effects| {
            let file = fixture.root.join(path);
            let before = tree_snapshot(&fixture.workspace);
            let accepted = fixture.plan(&current, operation).unwrap();
            assert_eq!(tree_snapshot(&fixture.workspace), before);
            let effects = accepted.changes().len();
            assert!(boundary <= effects);
            if let Some(expected) = expected_effects {
                assert_eq!(effects, expected);
            }
            let archive = accepted.intent().archives.get(path).unwrap().clone();
            let archive_index = accepted
                .changes()
                .iter()
                .position(|change| change.path == archive)
                .unwrap();
            let file_index = accepted
                .changes()
                .iter()
                .position(|change| change.path == path)
                .unwrap();
            assert!(archive_index < file_index);
            accepted.fixture_interrupt_after(boundary);
            assert!(accepted.apply().is_err());
            assert!(recover_private(&fixture.root, &fixture.home, &current).unwrap());
            assert!(!recover_private(&fixture.root, &fixture.home, &current).unwrap());
            let publisher = Publisher::inspect_private(&fixture.root, &fixture.home).unwrap();
            assert_eq!(
                publisher.read(&archive).unwrap().as_deref(),
                Some(edited.as_slice())
            );
            if matches!(operation, Operation::Install) {
                assert_eq!(fs::read(&file).unwrap(), *expected);
            } else {
                assert!(!file.exists());
            }
            assert!(
                fixture
                    .plan(&current, operation)
                    .unwrap()
                    .changed_paths()
                    .is_empty()
            );
            assert_eq!(
                fs::read(fixture.root.join("authored")).unwrap(),
                b"preserved"
            );
            effects
        };
        // Count edges on the first real interruption instead of installing a
        // separate preimage solely to inspect its plan. Later rows still plan
        // against independent physical copies with fresh private namespaces.
        let effects = run(first, 1, None);
        for boundary in 2..=effects {
            run(prepare(), boundary, Some(effects));
        }
    }
}

/// A private-looking filename alone is not ownership: foreign unreceipted Pi
/// metadata remains untouched. Nor can the Pi exception grant OpenCode shared
/// metadata or an edited shared registration any archive/overwrite authority.
#[test]
fn bootstrap_private_archive_package_metadata_requires_exact_ownership() {
    let current = crate::integrations::bootstrap::compiled_manifest("pi", None).unwrap();
    let fixture = Fixture::new();
    let file = fixture.root.join("extensions/mezzanine/package.json");
    fs::create_dir_all(file.parent().unwrap()).unwrap();
    fs::write(&file, b"foreign package metadata").unwrap();
    let before = tree_snapshot(&fixture.workspace);
    assert!(fixture.plan(&current, Operation::Install).is_err());
    assert_eq!(tree_snapshot(&fixture.workspace), before);

    let current = crate::integrations::bootstrap::compiled_manifest("opencode", None).unwrap();
    let fixture = Fixture::new();
    fixture
        .plan(&current, Operation::Install)
        .unwrap()
        .apply()
        .unwrap();
    fs::write(fixture.root.join("package.json"), b"authored dependencies").unwrap();
    fs::write(
        fixture.root.join("tui.json"),
        br#"{"plugin":["authored-only"]}"#,
    )
    .unwrap();
    let before = tree_snapshot(&fixture.workspace);
    assert!(fixture.plan(&current, Operation::Install).is_err());
    assert_eq!(tree_snapshot(&fixture.workspace), before);
}

/// Every shipped compiled predecessor can preserve an edited known entry helper
/// during current upgrade. Each currently generated nested helper is qualified
/// separately, not just its loader entry; exact raw bytes survive privately.
#[test]
fn bootstrap_private_archive_covers_historical_upgrades_and_nested_helpers() {
    use crate::integrations::bootstrap::reconciliation::Artifact;
    for harness in ["pi", "opencode"] {
        let current = crate::integrations::bootstrap::compiled_manifest(harness, None).unwrap();
        for old in crate::integrations::bootstrap::compiled_history(&current) {
            let fixture = Fixture::new();
            fixture_seed_nested_layout(&fixture.root, &old);
            fixture
                .plan(&old, Operation::Install)
                .unwrap()
                .apply()
                .unwrap();
            let entry = old
                .entries
                .iter()
                .find(|entry| {
                    entry.path.ends_with("index.mjs") || entry.path == "plugins/mezzanine.js"
                })
                .unwrap();
            fs::write(fixture.root.join(&entry.path), b"old helper edit").unwrap();
            let accepted = fixture.plan(&current, Operation::Install).unwrap();
            let archive = accepted.intent().archives.get(&entry.path).unwrap().clone();
            accepted.apply().unwrap();
            assert_eq!(
                Publisher::inspect_private(&fixture.root, &fixture.home)
                    .unwrap()
                    .read(&archive)
                    .unwrap()
                    .as_deref(),
                Some(b"old helper edit".as_slice())
            );
            assert!(
                fixture
                    .plan(&current, Operation::Install)
                    .unwrap()
                    .changed_paths()
                    .is_empty()
            );
        }
        for entry in current.entries.iter().filter(|entry| {
            entry.path.ends_with(".mjs") && matches!(entry.artifact, Artifact::File { .. })
        }) {
            let fixture = Fixture::new();
            fixture
                .plan(&current, Operation::Install)
                .unwrap()
                .apply()
                .unwrap();
            fs::write(fixture.root.join(&entry.path), b"nested helper edit").unwrap();
            let accepted = fixture.plan(&current, Operation::Install).unwrap();
            let archive = accepted.intent().archives.get(&entry.path).unwrap().clone();
            accepted.apply().unwrap();
            assert_eq!(
                Publisher::inspect_private(&fixture.root, &fixture.home)
                    .unwrap()
                    .read(&archive)
                    .unwrap()
                    .as_deref(),
                Some(b"nested helper edit".as_slice())
            );
        }
    }
}

/// A reused archive that disappears after planning cannot silently bypass
/// preservation. The frozen observation rejects before any replacement and
/// no legacy journal can claim a new dependency map without archive effects.
#[test]
fn bootstrap_private_archive_reused_loss_and_legacy_map_are_fenced() {
    let fixture = Fixture::new();
    let current = crate::integrations::bootstrap::compiled_manifest("pi", None).unwrap();
    fixture
        .plan(&current, Operation::Install)
        .unwrap()
        .apply()
        .unwrap();
    let file = fixture.root.join("extensions/mezzanine/index.mjs");
    fs::write(&file, b"reused edit").unwrap();
    let first = fixture.plan(&current, Operation::Install).unwrap();
    let key = first
        .intent()
        .archives
        .get("extensions/mezzanine/index.mjs")
        .unwrap()
        .clone();
    first.apply().unwrap();
    fs::write(&file, b"reused edit").unwrap();
    let second = fixture.plan(&current, Operation::Install).unwrap();
    let private = fixture
        .receipt("pi")
        .parent()
        .unwrap()
        .join(format!("archive-pi-{}", key.rsplit('/').next().unwrap()));
    fs::remove_file(private).unwrap();
    let before = tree_snapshot(&fixture.workspace);
    assert!(second.apply().is_err());
    assert_eq!(fs::read(&file).unwrap(), b"reused edit");
    assert_eq!(tree_snapshot(&fixture.workspace), before);
    let fixture = Fixture::new();
    let accepted = fixture.plan(&current, Operation::Install).unwrap();
    accepted.fixture_interrupt_after(1);
    assert!(accepted.apply().is_err());
    let mut journal: serde_json::Value =
        serde_json::from_slice(&fs::read(fixture.journal()).unwrap()).unwrap();
    journal["version"] = 3.into();
    journal["intent"]["archives"] = serde_json::json!({"extensions/mezzanine/index.mjs":key});
    fs::write(fixture.journal(), serde_json::to_vec(&journal).unwrap()).unwrap();
    let before = tree_snapshot(&fixture.workspace);
    assert!(fixture.plan(&current, Operation::Install).is_err());
    assert!(recover_private(&fixture.root, &fixture.home, &current).is_err());
    assert_eq!(tree_snapshot(&fixture.workspace), before);
}

/// Historical private v3 intent remains strict and recoverable without gaining
/// archive authority. Identical archived edits are reused byte-for-byte on a
/// later install; no duplicate archive effect or silent foreign-slot adoption.
#[test]
fn bootstrap_private_archive_reuses_exact_content_and_keeps_v3_semantics() {
    let fixture = Fixture::new();
    let current = crate::integrations::bootstrap::compiled_manifest("pi", None).unwrap();
    let accepted = fixture.plan(&current, Operation::Install).unwrap();
    accepted.fixture_interrupt_after(1);
    assert!(accepted.apply().is_err());
    let mut journal: serde_json::Value =
        serde_json::from_slice(&fs::read(fixture.journal()).unwrap()).unwrap();
    journal["version"] = 3.into();
    journal["intent"]
        .as_object_mut()
        .unwrap()
        .remove("archives");
    fs::write(fixture.journal(), serde_json::to_vec(&journal).unwrap()).unwrap();
    assert!(recover_private(&fixture.root, &fixture.home, &current).unwrap());
    let file = fixture.root.join("extensions/mezzanine/index.mjs");
    fs::write(&file, b"same preserved edit").unwrap();
    let first = fixture.plan(&current, Operation::Install).unwrap();
    let key = first.changes()[0].path.clone();
    first.apply().unwrap();
    fs::write(&file, b"same preserved edit").unwrap();
    let before = tree_snapshot(&fixture.workspace);
    let second = fixture.plan(&current, Operation::Install).unwrap();
    assert_eq!(tree_snapshot(&fixture.workspace), before);
    assert!(!second.changes().iter().any(|change| change.path == key));
    assert_eq!(
        second
            .intent()
            .archives
            .get("extensions/mezzanine/index.mjs"),
        Some(&key)
    );
    second.fixture_interrupt_after(1);
    assert!(second.apply().is_err());
    assert!(recover_private(&fixture.root, &fixture.home, &current).unwrap());
    assert!(
        fixture
            .plan(&current, Operation::Install)
            .unwrap()
            .changed_paths()
            .is_empty()
    );
}

/// Archive disappearance after confirmed file effects must retain the journal,
/// not falsely certify durable preservation or undo committed artifacts. Exact
/// original intent reconstructs its archive on fresh recovery, then settles once.
#[test]
fn bootstrap_private_archive_post_effect_loss_keeps_original_intent() {
    let fixture = Fixture::new();
    let current = crate::integrations::bootstrap::compiled_manifest("pi", None).unwrap();
    fixture
        .plan(&current, Operation::Install)
        .unwrap()
        .apply()
        .unwrap();
    let file = fixture.root.join("extensions/mezzanine/index.mjs");
    fs::write(&file, b"preserve this edit").unwrap();
    let accepted = fixture.plan(&current, Operation::Install).unwrap();
    let logical = accepted.changes()[0].path.clone();
    let physical = fixture.receipt("pi").parent().unwrap().join(format!(
        "archive-pi-{}",
        logical.rsplit('/').next().unwrap()
    ));
    *accepted.publisher().before_journal_removal.borrow_mut() = Some(Box::new(move || {
        fs::remove_file(physical).unwrap();
    }));
    let error = accepted.apply().unwrap_err();
    assert!(error.to_string().contains("preservation archive changed"));
    assert!(fixture.journal().exists());
    assert!(recover_private(&fixture.root, &fixture.home, &current).unwrap());
    let publisher = Publisher::inspect_private(&fixture.root, &fixture.home).unwrap();
    assert_eq!(
        publisher.read(&logical).unwrap().as_deref(),
        Some(b"preserve this edit".as_slice())
    );
    assert!(!fixture.journal().exists());
    assert!(
        fixture
            .plan(&current, Operation::Install)
            .unwrap()
            .changed_paths()
            .is_empty()
    );
}

/// Edited receipt-owned generated helpers preserve exact bytes outside loader
/// paths before replacement/removal. Preview writes nothing; interruption after
/// either archive or file publication retains original intent and converges once.
#[test]
fn bootstrap_private_archive_preserves_helpers_and_recovers_each_edge() {
    for harness in ["pi", "opencode"] {
        let current = crate::integrations::bootstrap::compiled_manifest(harness, None).unwrap();
        let entry = current
            .entries
            .iter()
            .find(|entry| entry.path.ends_with("index.mjs") || entry.path == "plugins/mezzanine.js")
            .unwrap();
        for operation in [Operation::Install, Operation::Uninstall] {
            for boundary in [1, 2] {
                let fixture = Fixture::new();
                fixture
                    .plan(&current, Operation::Install)
                    .unwrap()
                    .apply()
                    .unwrap();
                let file = fixture.root.join(&entry.path);
                fs::write(&file, b"authored generated helper edit").unwrap();
                let before = tree_snapshot(&fixture.workspace);
                let accepted = fixture
                    .plan(&current, operation)
                    .expect("receipt-owned helper edit is preservable");
                assert_eq!(tree_snapshot(&fixture.workspace), before);
                assert!(
                    accepted.changes()[0]
                        .path
                        .starts_with("@mez-bootstrap-archive/")
                );
                let archive = accepted.changes()[0].path.clone();
                accepted.fixture_interrupt_after(boundary);
                assert!(accepted.apply().is_err());
                let publisher = Publisher::inspect_private(&fixture.root, &fixture.home).unwrap();
                assert_eq!(
                    publisher.read(&archive).unwrap().as_deref(),
                    Some(b"authored generated helper edit".as_slice())
                );
                if boundary == 1 {
                    assert_eq!(fs::read(&file).unwrap(), b"authored generated helper edit");
                }
                fixture.plan(&current, operation).unwrap().apply().unwrap();
                assert!(
                    fixture
                        .plan(&current, operation)
                        .unwrap()
                        .changed_paths()
                        .is_empty()
                );
                assert_eq!(
                    publisher.read(&archive).unwrap().as_deref(),
                    Some(b"authored generated helper edit".as_slice())
                );
                assert_eq!(
                    fs::read(fixture.root.join("authored")).unwrap(),
                    b"preserved"
                );
                if matches!(operation, Operation::Install) {
                    if let crate::integrations::bootstrap::reconciliation::Artifact::File {
                        bytes,
                    } = &entry.artifact
                    {
                        assert_eq!(fs::read(&file).unwrap(), *bytes);
                    }
                } else {
                    assert!(!file.exists());
                }
            }
        }
    }
}

/// A colliding, unsafe or missing required archive cannot permit vendor writes;
/// forged archive bytes/destinations/order or old-version authority are refused.
/// Unowned files and shared Codex whole-file hooks remain strict conflicts.
#[test]
fn bootstrap_private_archive_failure_and_forgery_keep_vendor_bytes() {
    let current = crate::integrations::bootstrap::compiled_manifest("pi", None).unwrap();
    let path = &current
        .entries
        .iter()
        .find(|entry| entry.path.ends_with("index.mjs"))
        .unwrap()
        .path;
    for fault in [
        "collision",
        "payload",
        "destination",
        "grammar",
        "order",
        "omit",
        "version",
    ] {
        let fixture = Fixture::new();
        fixture
            .plan(&current, Operation::Install)
            .unwrap()
            .apply()
            .unwrap();
        let file = fixture.root.join(path);
        fs::write(&file, b"edited").unwrap();
        let accepted = fixture.plan(&current, Operation::Install).unwrap();
        let logical = accepted.changes()[0].path.clone();
        if fault == "collision" {
            let private = fixture.receipt("pi").parent().unwrap().join(format!(
                "archive-pi-{}",
                logical.rsplit('/').next().unwrap()
            ));
            fs::write(&private, b"foreign archive").unwrap();
            fs::set_permissions(&private, fs::Permissions::from_mode(0o600)).unwrap();
            assert!(accepted.apply().is_err());
            assert_eq!(fs::read(&file).unwrap(), b"edited");
            continue;
        }
        accepted.fixture_interrupt_after(1);
        assert!(accepted.apply().is_err());
        let original = fs::read(fixture.journal()).unwrap();
        let mut journal: serde_json::Value = serde_json::from_slice(&original).unwrap();
        match fault {
            "payload" => journal["changes"][0]["after"] = serde_json::json!([1]),
            "destination" => {
                journal["changes"][0]["path"] =
                    format!("@mez-bootstrap-archive/pi/{}", "0".repeat(64)).into()
            }
            "order" => journal["changes"].as_array_mut().unwrap().swap(0, 1),
            "grammar" => {
                journal["changes"][0]["path"] = "@mez-bootstrap-archive/pi/../escape".into()
            }
            "omit" => {
                let private = fixture.receipt("pi").parent().unwrap().join(format!(
                    "archive-pi-{}",
                    logical.rsplit('/').next().unwrap()
                ));
                fs::remove_file(private).unwrap();
                journal["changes"].as_array_mut().unwrap().remove(0);
            }
            "version" => journal["version"] = 3.into(),
            _ => unreachable!(),
        }
        fs::write(fixture.journal(), serde_json::to_vec(&journal).unwrap()).unwrap();
        let before = tree_snapshot(&fixture.workspace);
        assert!(
            fixture.plan(&current, Operation::Install).is_err(),
            "{fault}"
        );
        assert!(
            recover_private(&fixture.root, &fixture.home, &current).is_err(),
            "{fault}"
        );
        assert_eq!(tree_snapshot(&fixture.workspace), before);
        assert_eq!(fs::read(&file).unwrap(), b"edited");
    }
    let fixture = Fixture::new();
    fs::create_dir_all(fixture.root.join(path).parent().unwrap()).unwrap();
    fs::write(fixture.root.join(path), b"foreign unreceipted helper").unwrap();
    assert!(fixture.plan(&current, Operation::Install).is_err());
    let codex = crate::integrations::bootstrap::compiled_manifest("codex", None).unwrap();
    let fixture = Fixture::new();
    fixture
        .plan(&codex, Operation::Install)
        .unwrap()
        .apply()
        .unwrap();
    fs::write(fixture.root.join("hooks.json"), b"authored shared hooks").unwrap();
    assert!(fixture.plan(&codex, Operation::Install).is_err());
}
