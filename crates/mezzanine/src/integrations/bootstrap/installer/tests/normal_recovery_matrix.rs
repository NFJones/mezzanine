//! Real recovery at each artifact and receipt edge of the legacy journal.

use super::*;
use std::collections::BTreeMap;

fn current_manifest(harness: &str) -> Manifest {
    match harness {
        "pi" => crate::integrations::bootstrap::compiled_manifest(harness, None).unwrap(),
        "opencode" => crate::integrations::bootstrap::opencode_artifact::historical_manifest(),
        _ => unreachable!("unexpected recovery matrix harness: {harness}"),
    }
}

/// The census checks that every compiled predecessor and the selected current
/// basis has exactly one named case. Within each case the two original and
/// two requested operations cross every artifact and receipt boundary.
macro_rules! recovery_cases {
    ($($harness:literal => {$($name:ident: $revision:literal),+ $(,)?}),+ $(,)?) => {
        $($(
            #[test]
            fn $name() {
                recover_revision($harness, $revision);
            }
        )+)+

        #[test]
        fn named_cases_cover_every_compiled_revision() {
            $(
                let current = current_manifest($harness);
                let mut counts = BTreeMap::new();
                for target in crate::integrations::bootstrap::compiled_history(&current)
                    .into_iter()
                    .chain(std::iter::once(current))
                {
                    assert!(counts.insert(target.revision, 4 * (target.entries.len() + 1)).is_none());
                }
                let revisions = [$($revision),+];
                assert_eq!(counts.keys().copied().collect::<Vec<_>>(), revisions, "{}", $harness);
                println!("{}: {counts:?}", $harness);
            )+
        }
    };
}

recovery_cases! {
    "pi" => {
        pi_02: 2, pi_03: 3, pi_04: 4, pi_05: 5, pi_06: 6, pi_07: 7,
        pi_08: 8, pi_09: 9, pi_10: 10, pi_11: 11, pi_12: 12, pi_13: 13,
        pi_14: 14, pi_15: 15, pi_16: 16, pi_17: 17, pi_18: 18, pi_19: 19,
        pi_20: 20, pi_21: 21,
    },
    "opencode" => {
        opencode_01: 1, opencode_02: 2, opencode_03: 3,
        opencode_04: 4, opencode_05: 5, opencode_06: 6,
    },
}

fn recover_revision(harness: &str, revision: u32) {
    let current = current_manifest(harness);
    let history = crate::integrations::bootstrap::compiled_history(&current);
    let target = history
        .iter()
        .chain(std::iter::once(&current))
        .find(|target| target.revision == revision)
        .unwrap();
    for original in [Operation::Install, Operation::Uninstall] {
        for requested in [Operation::Install, Operation::Uninstall] {
            for boundary in 1..=target.entries.len() + 1 {
                recover_row(target, &current, original, requested, boundary);
            }
        }
    }
}

/// Preserve the preview tree and authored bytes, check the requested receipt,
/// and prove idempotence after restoring the original journal to completion.
fn recover_row(
    target: &Manifest,
    current: &Manifest,
    original: Operation,
    requested: Operation,
    boundary: usize,
) {
    let root = std::env::temp_dir().join(format!(
        "mez-auto-recovery-matrix-{}",
        crate::storage::token_usage::new_token_usage_event_id()
    ));
    fs::create_dir(&root).unwrap();
    fs::write(root.join("authored"), b"preserved").unwrap();
    if matches!(original, Operation::Uninstall) {
        plan(&root, target, Operation::Install)
            .unwrap()
            .apply()
            .unwrap();
    }
    let accepted = plan(&root, target, original).unwrap();
    assert_eq!(accepted.changes().len(), target.entries.len() + 1);
    accepted.publisher().stop_after.set(Some(boundary));
    assert!(accepted.apply().is_err());
    fs::remove_file(root.join(".mez-bootstrap-lock")).unwrap();
    let before = tree_snapshot(&root);
    let refresh = plan(&root, current, requested).unwrap();
    assert!(refresh.recovery_pending());
    assert!(!refresh.changed_paths().is_empty());
    assert_eq!(tree_snapshot(&root), before);
    refresh.apply().unwrap();
    let receipt_path = root.join(format!("mez-bootstrap-ownership-{}.json", current.harness));
    if matches!(requested, Operation::Install) {
        let receipt: Receipt = serde_json::from_slice(&fs::read(receipt_path).unwrap()).unwrap();
        assert_eq!(&receipt.manifest, current);
    } else {
        assert!(!receipt_path.exists());
    }
    assert_eq!(fs::read(root.join("authored")).unwrap(), b"preserved");
    assert!(!root.join(".mez-bootstrap-journal").exists());
    let repeat = plan(&root, current, requested).unwrap();
    assert!(!repeat.recovery_pending());
    assert!(repeat.changed_paths().is_empty());
    repeat.apply().unwrap();
    fs::remove_dir_all(root).unwrap();
}
