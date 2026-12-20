//! Owned classic Copilot hooks, extension attachment and concrete idle proof.
//!
//! Official hooks-reference/use-hooks document version1 JSON in COPILOT_HOME/hooks
//! and CLI-only exec/args. A fixed installing executable receives one known hook
//! name; no shell, permission decision, trust, exporter or credential is installed.
//! The bundled-SDK extension attaches only to an existing native-qualified run;
//! Startup attachment retries only within a finite window; neither loading policy
//! nor accounting is inferred by waiting for the original classic enrollment.
//! Live per-call metadata is independently bounded and explicitly unattributed.
//! Exact compiled variants own only a missing supported JSONC activation leaf;
//! authored flags and vendor loading/disabled/trust policy remain authoritative.

use super::{
    installer::Manifest,
    reconciliation::{Artifact, Entry},
};

/// Compiles documented user hooks and the bounded native observer entry.
/// Unrepresentable installing evidence cannot guess PATH or another user root.
pub fn manifest() -> Option<Manifest> {
    activation_manifest(true)
}

/// Exact current graph with or without ownership of the missing user flag.
/// Authored values are selected without a settings entry, never adopted.
pub fn activation_manifest(owned: bool) -> Option<Manifest> {
    historical_activation_manifest(owned)
}

/// Compiled managed graph for installer qualification. Bootstrap continues to
/// select revision 7 until the receiving server admits managed callbacks.
pub fn managed_activation_manifest(owned: bool) -> Option<Manifest> {
    let mut manifest = extension_manifest(
        8,
        include_bytes!("copilot_entry.mjs"),
        include_bytes!("copilot_extension.mjs"),
        Some(include_bytes!("copilot_lifetime.mjs")),
        Some(include_bytes!("copilot_usage.mjs")),
    )?;
    for (path, bytes) in [
        (
            "extensions/mezzanine/copilot_managed.mjs",
            include_bytes!("copilot_managed.mjs").as_slice(),
        ),
        (
            "extensions/mezzanine/copilot_pairing.mjs",
            include_bytes!("copilot_pairing.mjs").as_slice(),
        ),
        (
            "extensions/mezzanine/copilot_startup.mjs",
            include_bytes!("copilot_startup.mjs").as_slice(),
        ),
    ] {
        manifest.entries.push(Entry {
            path: path.into(),
            artifact: Artifact::File {
                bytes: bytes.to_vec(),
            },
        });
    }
    Some(activation_entry(manifest, owned))
}

/// Both revision-7 variants predate managed route selection. Their lifetime
/// and usage bytes are identical to revision 6; entry/client are distinct.
pub fn historical_activation_manifest(owned: bool) -> Option<Manifest> {
    let manifest = extension_manifest(
        7,
        include_bytes!("history/copilot_entry_v7.mjs"),
        include_bytes!("history/copilot_extension_v7.mjs"),
        Some(include_bytes!("history/copilot_lifetime_v6.mjs")),
        Some(include_bytes!("history/copilot_usage_v6.mjs")),
    )?;
    Some(activation_entry(manifest, owned))
}

fn activation_entry(mut manifest: Manifest, owned: bool) -> Manifest {
    if owned {
        manifest.entries.push(Entry {
            path: "settings.json".into(),
            artifact: Artifact::JsoncBoolEntry {
                pointer: "/enabledFeatureFlags/EXTENSIONS".into(),
                value: true,
            },
        });
    }
    manifest
}

/// Frozen revision6 graph before exact missing-default activation ownership.
pub fn historical_terminal_manifest() -> Option<Manifest> {
    extension_manifest(
        6,
        include_bytes!("history/copilot_entry_v6.mjs"),
        include_bytes!("history/copilot_extension_v6.mjs"),
        Some(include_bytes!("history/copilot_lifetime_v6.mjs")),
        Some(include_bytes!("history/copilot_usage_v6.mjs")),
    )
}

/// Independently frozen revision5 graph before live terminal metadata delivery.
pub fn historical_startup_manifest() -> Option<Manifest> {
    extension_manifest(
        5,
        include_bytes!("history/copilot_entry_v5.mjs"),
        include_bytes!("history/copilot_extension_v5.mjs"),
        Some(include_bytes!("history/copilot_lifetime_v5.mjs")),
        None,
    )
}

/// Independently frozen revision4 graph before bounded startup ordering.
pub fn historical_idle_manifest() -> Option<Manifest> {
    extension_manifest(
        4,
        include_bytes!("history/copilot_entry_v4.mjs"),
        include_bytes!("history/copilot_extension_v4.mjs"),
        Some(include_bytes!("history/copilot_lifetime_v4.mjs")),
        None,
    )
}

/// Independently frozen revision3 graph before concrete idle source proof.
pub fn historical_attachment_manifest() -> Option<Manifest> {
    extension_manifest(
        3,
        include_bytes!("history/copilot_entry_v3.mjs"),
        include_bytes!("history/copilot_extension_v3.mjs"),
        None,
        None,
    )
}

/// Compiles only enumerated fixed graph slots; historical bytes never depend on
/// changed active source. The native installing executable supplies peer checks.
fn extension_manifest(
    revision: u32,
    entry: &[u8],
    client: &[u8],
    lifetime: Option<&[u8]>,
    usage: Option<&[u8]>,
) -> Option<Manifest> {
    let command = if revision == 8 {
        "copilot-route-hook"
    } else {
        "copilot-hook"
    };
    let mut manifest = build(revision, LIFECYCLE_EVENTS, command)?;
    for (path, bytes) in [
        ("extensions/mezzanine/extension.mjs", entry),
        ("extensions/mezzanine/copilot_extension.mjs", client),
    ] {
        manifest.entries.push(Entry {
            path: path.into(),
            artifact: Artifact::File {
                bytes: bytes.to_vec(),
            },
        });
    }
    if let Some(bytes) = lifetime {
        manifest.entries.push(Entry {
            path: "extensions/mezzanine/copilot_lifetime.mjs".into(),
            artifact: Artifact::File {
                bytes: bytes.to_vec(),
            },
        });
    }
    if let Some(bytes) = usage {
        manifest.entries.push(Entry {
            path: "extensions/mezzanine/copilot_usage.mjs".into(),
            artifact: Artifact::File {
                bytes: bytes.to_vec(),
            },
        });
    }
    manifest.entries.push(Entry {
        path: "extensions/mezzanine/peer_helper.mjs".into(),
        artifact: Artifact::File {
            bytes: format!(
                "export const peerHelper = {};\n",
                serde_json::json!(std::env::current_exe().ok()?.to_str()?)
            )
            .into_bytes(),
        },
    });
    Some(manifest)
}

/// Reconstructs exact revision2 hook bytes without the new extension graph.
pub fn historical_lifecycle_manifest() -> Option<Manifest> {
    build(2, LIFECYCLE_EVENTS, "copilot-hook")
}

const LIFECYCLE_EVENTS: &[&str] = &[
    "sessionStart",
    "userPromptSubmitted",
    "preToolUse",
    "postToolUse",
    "notification",
    "agentStop",
    "errorOccurred",
    "sessionEnd",
];

/// Reconstructs exact revision1 bytes independently of new event deployment.
pub fn historical_manifest() -> Option<Manifest> {
    build(
        1,
        &["sessionStart", "agentStop", "sessionEnd"],
        "copilot-hook",
    )
}

/// Literal reviewed event lists alone determine artifact authority and revision.
fn build(revision: u32, events: &[&str], command: &str) -> Option<Manifest> {
    let helper = std::env::current_exe().ok()?;
    let helper_text = helper.to_str()?;
    if !helper.is_absolute()
        || helper_text.len() > 4096
        || helper_text.chars().any(char::is_control)
    {
        return None;
    }
    let mut hooks = serde_json::Map::new();
    for event in events {
        hooks.insert(
            (*event).into(),
            serde_json::json!([{"type":"command","exec":helper_text,
            "args":[command,event],"timeoutSec":1}]),
        );
    }
    Some(Manifest {
        harness: "copilot".into(),
        revision,
        vendor_version: "best-effort".into(),
        entries: vec![Entry {
            path: "hooks/mezzanine.json".into(),
            artifact: Artifact::File {
                bytes: (serde_json::json!({"version":1,"hooks":hooks}).to_string() + "\n")
                    .into_bytes(),
            },
        }],
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The shipped revision3 attachment entry/client are independent immutable
    /// inputs. Active pulse edits must never redefine an old receipt's authority;
    /// the historical graph has no lifetime module or pulse activation.
    #[test]
    fn bootstrap_copilot_attachment_history_uses_frozen_revision3_bytes() {
        use sha2::Digest;
        let old = historical_attachment_manifest().unwrap();
        assert_eq!(old.revision, 3);
        assert_eq!(old.entries.len(), 4);
        for (index, expected) in [
            (
                1,
                "7d245415649144f2660e691189b9a253efb8d7b2d94678d1a9e37b9f31f0557a",
            ),
            (
                2,
                "34b0c8ff57d75a4abaf372940ba0bd0830dbce6c376d0c54223cdc058261656a",
            ),
        ] {
            let Artifact::File { bytes } = &old.entries[index].artifact else {
                panic!("frozen source file");
            };
            let actual = sha2::Sha256::digest(bytes)
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect::<String>();
            assert_eq!(actual, expected);
        }
    }
    /// Revision4's entry, direct client and pulse lifetime are immutable receipt
    /// authority. Startup retry edits must not redefine the historical graph.
    #[test]
    fn bootstrap_copilot_idle_history_uses_frozen_revision4_bytes() {
        use sha2::Digest;
        let old = historical_idle_manifest().unwrap();
        assert_eq!(old.revision, 4);
        assert_eq!(old.entries.len(), 5);
        for (index, expected) in [
            (
                1,
                "ca091ed90bd0ae0024c3342fb1777736f649930164bb65a5407599fc5eaeadd6",
            ),
            (
                2,
                "41329c7e4bd3ab98b7dad26b803af27e991a632087c3b35734173b63eaca0bed",
            ),
            (
                3,
                "daea5e20758aa68296f3fd978ca618ac7bb931a1b0e5e6d9b004ab6cd659a545",
            ),
        ] {
            let Artifact::File { bytes } = &old.entries[index].artifact else {
                panic!("frozen source file");
            };
            let actual = sha2::Sha256::digest(bytes)
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect::<String>();
            assert_eq!(actual, expected);
        }
    }

    /// Public bootstrap must supply documented version1 direct-exec user hooks,
    /// with no shell interpolation, prompt/permission output or settings owner.
    /// Revision5 startup sources remain independent immutable receipt authority.
    /// Adding terminal delivery must not reinterpret installed old bytes; upgrade
    /// recognizes the old graph and uninstall removes only its owned artifacts.
    #[test]
    fn bootstrap_copilot_startup_history_uses_frozen_revision5_bytes() {
        use sha2::Digest;
        let old = historical_startup_manifest().unwrap();
        assert_eq!(old.revision, 5);
        assert_eq!(old.entries.len(), 5);
        for (index, expected) in [
            (
                1,
                "3277d35851f349f1dff2c5e2b6829fe8a573e48feb536815c8ce3e4601819816",
            ),
            (
                2,
                "41329c7e4bd3ab98b7dad26b803af27e991a632087c3b35734173b63eaca0bed",
            ),
            (
                3,
                "8e9a3a42deb36100de3a7ecfbbc657a5c5032e44d13a7a30b11cea500128e408",
            ),
        ] {
            let Artifact::File { bytes } = &old.entries[index].artifact else {
                panic!("frozen source");
            };
            let actual = sha2::Sha256::digest(bytes)
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect::<String>();
            assert_eq!(actual, expected);
        }
    }

    /// Revision6's live metadata graph remains immutable receipt authority.
    /// Adding activation cannot redefine historical source bytes or claim that
    /// the prior revision owned user settings merely because its files match.
    #[test]
    fn bootstrap_copilot_terminal_history_uses_frozen_revision6_bytes() {
        use sha2::Digest;
        let old = historical_terminal_manifest().unwrap();
        assert_eq!(old.revision, 6);
        assert_eq!(old.entries.len(), 6);
        for (index, expected) in [
            (
                1,
                "a3f553a37b788db2614e46762e671b094b80797f09b2244f60da207517e1e383",
            ),
            (
                2,
                "62b50abbc45477680654b92749a5c1d7ec553aada172bfb866ef792afa5e52d7",
            ),
            (
                3,
                "8e9a3a42deb36100de3a7ecfbbc657a5c5032e44d13a7a30b11cea500128e408",
            ),
            (
                4,
                "2b1a061ea889a297d6ceb59dfb51cf01097cba9e5e84792a1b8dceb5c09dd04c",
            ),
        ] {
            let Artifact::File { bytes } = &old.entries[index].artifact else {
                panic!("frozen source");
            };
            let actual = sha2::Sha256::digest(bytes)
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect::<String>();
            assert_eq!(actual, expected);
        }
    }

    /// Recognize both exact predecessor receipts without adopting authored settings.
    #[test]
    fn bootstrap_copilot_activation_history_uses_frozen_revision7_bytes() {
        use sha2::Digest;
        let authored = historical_activation_manifest(false).unwrap();
        let owned = historical_activation_manifest(true).unwrap();
        assert_eq!(authored.revision, 7);
        assert_eq!(owned.revision, 7);
        assert_eq!(authored.entries.len(), 6);
        assert_eq!(owned.entries.len(), 7);
        assert_eq!(authored.entries, owned.entries[..6]);
        assert_eq!(
            owned.entries[6],
            Entry {
                path: "settings.json".into(),
                artifact: Artifact::JsoncBoolEntry {
                    pointer: "/enabledFeatureFlags/EXTENSIONS".into(),
                    value: true,
                },
            }
        );
        for (entry, expected) in authored.entries[1..5].iter().zip([
            "0f407f2feaf23e826224607c3959adf08d95f3a52ee255cf528d3ccec40e0481",
            "490b28b7776d5de358285f750bcb12bc9036bdc05259e467b7ff4f50d477be8e",
            "8e9a3a42deb36100de3a7ecfbbc657a5c5032e44d13a7a30b11cea500128e408",
            "2b1a061ea889a297d6ceb59dfb51cf01097cba9e5e84792a1b8dceb5c09dd04c",
        ]) {
            let Artifact::File { bytes } = &entry.artifact else {
                panic!("frozen source file");
            };
            let actual = sha2::Sha256::digest(bytes)
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect::<String>();
            assert_eq!(actual, expected);
        }
    }

    /// Default activation ownership does not claim vendor loading or request origin.
    /// Installation is not proof of loaded/enrolled or accounted callbacks.
    #[test]
    fn bootstrap_copilot_manifest_pins_only_metadata_user_hooks() {
        let manifest =
            super::super::compiled_manifest("copilot", None).expect("compiled Copilot hooks");
        assert_eq!(manifest.entries.len(), 7);
        assert_eq!(manifest.revision, 7);
        assert_eq!(manifest.entries[0].path, "hooks/mezzanine.json");
        let Artifact::File { bytes } = &manifest.entries[0].artifact else {
            panic!("owned private hook document");
        };
        let document: serde_json::Value = serde_json::from_slice(bytes).unwrap();
        assert_eq!(
            manifest.entries[1].path,
            "extensions/mezzanine/extension.mjs"
        );
        assert_eq!(
            manifest.entries[2].path,
            "extensions/mezzanine/copilot_extension.mjs"
        );
        assert_eq!(
            manifest.entries[5].path,
            "extensions/mezzanine/peer_helper.mjs"
        );
        assert_eq!(document["version"], 1);
        assert_eq!(document["hooks"].as_object().unwrap().len(), 8);
        for event in [
            "sessionStart",
            "userPromptSubmitted",
            "preToolUse",
            "postToolUse",
            "notification",
            "agentStop",
            "errorOccurred",
            "sessionEnd",
        ] {
            let hook = &document["hooks"][event][0];
            assert_eq!(
                hook["exec"],
                std::env::current_exe().unwrap().to_str().unwrap()
            );
            assert_eq!(hook["args"], serde_json::json!(["copilot-hook", event]));
            assert!(hook.get("bash").is_none());
            assert!(hook.get("env").is_none());
        }
    }
}
