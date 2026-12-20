use crate::{
    claude_artifact, codex_artifact, copilot_artifact, cursor_artifact, history, opencode_artifact,
    pi_artifact,
};
use mez_harness_install::installer;
use mez_harness_install::preservation::VendorArtifactPolicy;
use mez_harness_install::reconciliation;
pub struct CompiledVendorArtifacts;

impl mez_harness_install::installer::CompiledCatalog for CompiledVendorArtifacts {
    fn history(&self, manifest: &installer::Manifest) -> Vec<installer::Manifest> {
        compiled_history(manifest)
    }

    fn variant_matches(
        &self,
        candidate: &installer::Manifest,
        target: &installer::Manifest,
    ) -> bool {
        compiled_variant_matches(candidate, target)
    }

    fn opencode_nested(&self, higher: bool) -> installer::Manifest {
        opencode_artifact::nested_manifest(higher)
    }

    fn opencode_jsonc(&self) -> installer::Manifest {
        opencode_artifact::jsonc_manifest()
    }

    fn opencode_manifest(&self) -> installer::Manifest {
        opencode_artifact::manifest()
    }

    fn opencode_historical(&self) -> installer::Manifest {
        opencode_artifact::historical_manifest()
    }

    fn policy(&self) -> &dyn VendorArtifactPolicy {
        self
    }
}

impl VendorArtifactPolicy for CompiledVendorArtifacts {
    fn cursor_document(
        &self,
        current: Option<&[u8]>,
        installing: bool,
    ) -> mez_harness_install::error::Result<Option<Vec<u8>>> {
        cursor_artifact::document(current, installing)
    }

    fn cursor_present_ownership(
        &self,
        current: Option<&[u8]>,
        previous: Option<&reconciliation::Artifact>,
    ) -> mez_harness_install::error::Result<Option<reconciliation::Artifact>> {
        cursor_artifact::present_ownership(current, previous)
    }

    fn codex_historical_shared_member(
        &self,
        bytes: &[u8],
    ) -> mez_harness_install::error::Result<bool> {
        codex_artifact::has_historical_shared_member(bytes)
    }

    fn codex_historical_shared_ownership(
        &self,
        previous: &reconciliation::Artifact,
    ) -> mez_harness_install::error::Result<Option<reconciliation::Artifact>> {
        codex_artifact::historical_shared_ownership(previous)
    }
}

pub fn compiled_manifest(harness: &str, _version: Option<&str>) -> Option<installer::Manifest> {
    match harness {
        "claude" => claude_artifact::manifest(),
        "pi" => Some(pi_artifact::candidate_manifest()),
        "opencode" => Some(opencode_artifact::manifest()),
        "codex" => codex_artifact::manifest(),
        "copilot" => copilot_artifact::manifest(),
        "cursor" => cursor_artifact::manifest(),
        _ => None,
    }
}

/// Recognizes exact shipped predecessors using independent frozen source bytes.
/// Receipts cannot supply authority; explicit or automatic recovery may finish
/// these exact historical targets, while unknown fixed-helper references fail
/// closed. The installer owns read-only overlays and locked reconciliation;
/// this directory supplies immutable artifact authority only.
pub fn compiled_history(manifest: &installer::Manifest) -> Vec<installer::Manifest> {
    if manifest.harness == "cursor" {
        return if Some(manifest) == cursor_artifact::manifest().as_ref() {
            cursor_artifact::historical_manifest().into_iter().collect()
        } else {
            Vec::new()
        };
    }
    if manifest.harness == "copilot" {
        if !compiled_variant_matches(manifest, manifest) {
            return Vec::new();
        }
        let mut history = Vec::new();
        if manifest.revision == 8 {
            history.extend(
                [
                    copilot_artifact::historical_activation_manifest(true),
                    copilot_artifact::historical_activation_manifest(false),
                ]
                .into_iter()
                .flatten(),
            );
        }
        history.extend(
            [
                copilot_artifact::historical_terminal_manifest(),
                copilot_artifact::historical_startup_manifest(),
                copilot_artifact::historical_idle_manifest(),
                copilot_artifact::historical_attachment_manifest(),
                copilot_artifact::historical_lifecycle_manifest(),
                copilot_artifact::historical_manifest(),
            ]
            .into_iter()
            .flatten(),
        );
        return history;
    }
    if manifest.harness == "claude" {
        return if Some(manifest) == claude_artifact::manifest().as_ref() {
            [
                claude_artifact::historical_child_manifest(),
                claude_artifact::historical_model_manifest(),
                claude_artifact::historical_coverage_manifest(),
                claude_artifact::historical_receipt_manifest(),
                claude_artifact::historical_proof_closure_manifest(),
                claude_artifact::historical_paired_clear_manifest(),
                claude_artifact::historical_lifecycle_manifest(),
                claude_artifact::historical_manifest(),
            ]
            .into_iter()
            .flatten()
            .collect()
        } else {
            Vec::new()
        };
    }
    if Some(manifest) == codex_artifact::manifest().as_ref() {
        let mut history = codex_artifact::historical_model_manifest()
            .into_iter()
            .chain(codex_artifact::historical_tool_manifest())
            .chain(codex_artifact::historical_activity_manifest())
            .chain(codex_artifact::historical_fixed_manifest())
            .collect::<Vec<_>>();
        history.extend([
            codex_artifact::historical_shared_manifest(),
            codex_artifact::historical_manifest(),
        ]);
        return history;
    }
    let (mut current, revision, paths) = match manifest.harness.as_str() {
        "pi" => (
            pi_artifact::historical_manifest(),
            2,
            [
                "extensions/mezzanine/persistent_client.mjs",
                "extensions/mezzanine/peer_helper.mjs",
            ],
        ),
        "opencode" => (
            opencode_artifact::historical_manifest(),
            1,
            [
                "plugins/mezzanine/persistent_client.mjs",
                "plugins/mezzanine/peer_helper.mjs",
            ],
        ),
        _ => return Vec::new(),
    };
    let receipt_opencode = [
        opencode_artifact::manifest(),
        opencode_artifact::jsonc_manifest(),
        opencode_artifact::nested_manifest(false),
        opencode_artifact::nested_manifest(true),
    ]
    .into_iter()
    .map(opencode_artifact::historical_receipt_manifest)
    .any(|candidate| candidate == *manifest);
    let usage_opencode = [
        opencode_artifact::manifest(),
        opencode_artifact::jsonc_manifest(),
        opencode_artifact::nested_manifest(false),
        opencode_artifact::nested_manifest(true),
    ]
    .into_iter()
    .map(opencode_artifact::historical_usage_manifest)
    .any(|candidate| candidate == *manifest);
    let one_shot_opencode = [
        opencode_artifact::manifest(),
        opencode_artifact::jsonc_manifest(),
        opencode_artifact::nested_manifest(false),
        opencode_artifact::nested_manifest(true),
    ]
    .into_iter()
    .map(opencode_artifact::historical_one_shot_end_manifest)
    .any(|candidate| candidate == *manifest);
    let bounded_opencode = [
        opencode_artifact::manifest(),
        opencode_artifact::jsonc_manifest(),
        opencode_artifact::nested_manifest(false),
        opencode_artifact::nested_manifest(true),
    ]
    .into_iter()
    .map(opencode_artifact::historical_bounded_end_manifest)
    .any(|candidate| candidate == *manifest);
    // Current, one-shot and pre-end layouts share the same resume ancestry.
    let current_opencode = compiled_variant_matches(manifest, &opencode_artifact::manifest())
        || usage_opencode
        || receipt_opencode
        || one_shot_opencode
        || bounded_opencode
        || [
            opencode_artifact::manifest(),
            opencode_artifact::jsonc_manifest(),
            opencode_artifact::nested_manifest(false),
            opencode_artifact::nested_manifest(true),
        ]
        .into_iter()
        .map(opencode_artifact::historical_end_manifest)
        .any(|candidate| candidate == *manifest);
    let revision10_opencode = [
        opencode_artifact::manifest(),
        opencode_artifact::jsonc_manifest(),
        opencode_artifact::nested_manifest(false),
        opencode_artifact::nested_manifest(true),
    ]
    .into_iter()
    .map(opencode_artifact::historical_pre_resume_manifest)
    .any(|candidate| candidate == *manifest);
    let opencode_history = current_opencode || revision10_opencode;
    if manifest.harness == "opencode"
        && !opencode_artifact::historical_payloads_match(
            include_bytes!("opencode_tui.mjs"),
            &history::persistent_client_v5(),
        )
    {
        return Vec::new();
    }
    let current_pi = manifest.harness == "pi"
        && (*manifest == pi_artifact::candidate_manifest()
            || *manifest == pi_artifact::historical_client_manifest()
            || *manifest == pi_artifact::historical_redisclosure_manifest()
            || *manifest == pi_artifact::historical_auxiliary_manifest()
            || *manifest == pi_artifact::historical_receipt_manifest()
            || *manifest == pi_artifact::historical_bounded_end_manifest()
            || *manifest == pi_artifact::historical_one_shot_end_manifest()
            || *manifest == pi_artifact::historical_end_manifest());
    let revision10_pi =
        manifest.harness == "pi" && *manifest == pi_artifact::historical_usage_manifest();
    let revision11_pi =
        manifest.harness == "pi" && *manifest == pi_artifact::historical_loss_manifest();
    let revision12_pi =
        manifest.harness == "pi" && *manifest == pi_artifact::historical_resume_manifest();
    if !current_pi
        && !revision10_pi
        && !revision11_pi
        && !revision12_pi
        && *manifest != current
        && !opencode_history
    {
        return Vec::new();
    }
    let revision8_client = if manifest.harness == "pi" || opencode_history {
        let mut snapshot = if current_pi || revision10_pi || revision11_pi || revision12_pi {
            current.clone()
        } else {
            manifest.clone()
        };
        snapshot.revision = 8;
        history::freeze_revision8_request_client(&mut snapshot);
        if manifest.harness == "opencode" {
            history::freeze_opencode_pre_usage_tui(&mut snapshot);
        }
        Some(snapshot)
    } else {
        None
    };
    let last_current = if manifest.harness == "pi" || opencode_history {
        let mut snapshot = if current_pi || revision10_pi || revision11_pi || revision12_pi {
            current.clone()
        } else {
            manifest.clone()
        };
        snapshot.revision = 7;
        history::freeze_pre_request_client(&mut snapshot);
        if manifest.harness == "opencode" {
            history::freeze_opencode_pre_usage_tui(&mut snapshot);
        }
        Some(snapshot)
    } else {
        None
    };
    history::freeze_pre_request_client(&mut current);
    let mut latest_client = current.clone();
    latest_client.revision = if manifest.harness == "pi" { 6 } else { 5 };
    for entry in &mut latest_client.entries {
        if entry.path.ends_with("/persistent_client.mjs") {
            entry.artifact = reconciliation::Artifact::File {
                bytes: history::persistent_client_v4(),
            };
        }
    }
    let mut shipped_client = current.clone();
    shipped_client.revision = if manifest.harness == "pi" { 5 } else { 4 };
    for entry in &mut shipped_client.entries {
        if entry.path.ends_with("/persistent_client.mjs") {
            entry.artifact = reconciliation::Artifact::File {
                bytes: history::persistent_client_v3(),
            };
        }
    }
    let mut previous = current;
    let mut last_shipped = previous.clone();
    last_shipped.revision = if manifest.harness == "pi" { 4 } else { 3 };
    last_shipped.entries.retain(|entry| {
        !["plugins/mezzanine/opencode_tui.mjs", "tui.json"].contains(&entry.path.as_str())
    });
    for entry in &mut last_shipped.entries {
        if entry.path.ends_with("/persistent_client.mjs") {
            entry.artifact = reconciliation::Artifact::File {
                bytes: history::persistent_client_v2(),
            };
        }
    }
    previous.revision = revision + 1;
    previous.entries.retain(|entry| {
        ![
            "extensions/mezzanine/pi_persistent.mjs",
            "plugins/mezzanine/opencode_tui.mjs",
            "tui.json",
        ]
        .contains(&entry.path.as_str())
    });
    for entry in &mut previous.entries {
        let frozen = if entry.path == "extensions/mezzanine/index.mjs" {
            Some(history::PI_ENTRY_V3)
        } else if entry.path.ends_with("/persistent_client.mjs") {
            Some(history::PERSISTENT_CLIENT_V1)
        } else {
            None
        };
        if let Some(bytes) = frozen {
            entry.artifact = reconciliation::Artifact::File {
                bytes: bytes.to_vec(),
            };
        }
    }
    let immediate = previous.clone();
    previous.revision = revision;
    previous
        .entries
        .retain(|entry| !paths.contains(&entry.path.as_str()));
    if compiled_predecessor_matches(&previous) {
        let mut history = vec![
            latest_client,
            shipped_client,
            last_shipped,
            immediate,
            previous,
        ];
        if let Some(last_current) = last_current {
            history.insert(0, last_current);
        }
        if opencode_history {
            history.insert(1, opencode_artifact::historical_manifest());
        }
        if let Some(revision8_client) = revision8_client {
            history.insert(0, revision8_client);
        }
        if current_pi || revision10_pi || revision11_pi || revision12_pi {
            history.insert(0, pi_artifact::historical_manifest());
        }
        if current_pi || revision11_pi || revision12_pi {
            history.insert(0, pi_artifact::historical_usage_manifest());
        }
        if current_pi || revision12_pi {
            history.insert(0, pi_artifact::historical_loss_manifest());
        }
        if current_pi {
            history.insert(0, pi_artifact::historical_resume_manifest());
        }
        if manifest.harness == "pi"
            && (*manifest == pi_artifact::candidate_manifest()
                || *manifest == pi_artifact::historical_client_manifest()
                || *manifest == pi_artifact::historical_redisclosure_manifest()
                || *manifest == pi_artifact::historical_auxiliary_manifest()
                || *manifest == pi_artifact::historical_receipt_manifest()
                || *manifest == pi_artifact::historical_bounded_end_manifest()
                || *manifest == pi_artifact::historical_one_shot_end_manifest())
        {
            history.insert(0, pi_artifact::historical_end_manifest());
        }
        if manifest.harness == "pi"
            && (*manifest == pi_artifact::candidate_manifest()
                || *manifest == pi_artifact::historical_client_manifest()
                || *manifest == pi_artifact::historical_redisclosure_manifest()
                || *manifest == pi_artifact::historical_auxiliary_manifest()
                || *manifest == pi_artifact::historical_receipt_manifest()
                || *manifest == pi_artifact::historical_bounded_end_manifest())
        {
            history.insert(0, pi_artifact::historical_one_shot_end_manifest());
        }
        if manifest.harness == "pi"
            && (*manifest == pi_artifact::candidate_manifest()
                || *manifest == pi_artifact::historical_client_manifest()
                || *manifest == pi_artifact::historical_redisclosure_manifest()
                || *manifest == pi_artifact::historical_auxiliary_manifest()
                || *manifest == pi_artifact::historical_receipt_manifest())
        {
            history.insert(0, pi_artifact::historical_bounded_end_manifest());
        }
        if manifest.harness == "pi"
            && (*manifest == pi_artifact::candidate_manifest()
                || *manifest == pi_artifact::historical_client_manifest()
                || *manifest == pi_artifact::historical_redisclosure_manifest()
                || *manifest == pi_artifact::historical_auxiliary_manifest())
        {
            history.insert(0, pi_artifact::historical_receipt_manifest());
        }
        if manifest.harness == "pi"
            && (*manifest == pi_artifact::candidate_manifest()
                || *manifest == pi_artifact::historical_client_manifest()
                || *manifest == pi_artifact::historical_redisclosure_manifest())
        {
            history.insert(0, pi_artifact::historical_auxiliary_manifest());
        }
        if manifest.harness == "pi"
            && (*manifest == pi_artifact::candidate_manifest()
                || *manifest == pi_artifact::historical_client_manifest())
        {
            history.insert(0, pi_artifact::historical_redisclosure_manifest());
        }
        if manifest.harness == "pi" && *manifest == pi_artifact::candidate_manifest() {
            history.insert(0, pi_artifact::historical_client_manifest());
        }
        if opencode_history {
            history.insert(
                0,
                opencode_artifact::historical_request_manifest(manifest.clone()),
            );
            if current_opencode {
                history.insert(
                    0,
                    opencode_artifact::historical_pre_resume_manifest(manifest.clone()),
                );
            }
            if one_shot_opencode
                || receipt_opencode
                || bounded_opencode
                || compiled_variant_matches(manifest, &opencode_artifact::manifest())
            {
                history.insert(
                    0,
                    opencode_artifact::historical_end_manifest(manifest.clone()),
                );
            }
            if bounded_opencode
                || receipt_opencode
                || compiled_variant_matches(manifest, &opencode_artifact::manifest())
            {
                history.insert(
                    0,
                    opencode_artifact::historical_one_shot_end_manifest(manifest.clone()),
                );
            }
            if receipt_opencode
                || compiled_variant_matches(manifest, &opencode_artifact::manifest())
            {
                history.insert(
                    0,
                    opencode_artifact::historical_bounded_end_manifest(manifest.clone()),
                );
            }
            if compiled_variant_matches(manifest, &opencode_artifact::manifest()) {
                history.insert(
                    0,
                    opencode_artifact::historical_receipt_manifest(manifest.clone()),
                );
            }
            if compiled_variant_matches(manifest, &opencode_artifact::manifest()) {
                history.insert(
                    0,
                    opencode_artifact::historical_usage_manifest(manifest.clone()),
                );
            }
            // The newly effective loader layout cannot redefine which shipped
            // predecessors are recognized. Only the four compiled JSONC-era
            // layouts are eligible; receipt-selected paths/pointers and former
            // helper references still supply no authority.
            let mut alternatives = Vec::new();
            for layout in [
                opencode_artifact::manifest(),
                opencode_artifact::jsonc_manifest(),
                opencode_artifact::nested_manifest(false),
                opencode_artifact::nested_manifest(true),
            ] {
                for revision in [7, 8, 9, 10, 11, 12, 13, 14, 15] {
                    if revision >= manifest.revision {
                        continue;
                    }
                    let mut snapshot = layout.clone();
                    snapshot.revision = revision;
                    if revision == 15 {
                        history::freeze_opencode_pre_usage_surface(&mut snapshot);
                    } else if revision == 14 {
                        history::freeze_pre_receipt_bound(&mut snapshot);
                        history::freeze_opencode_pre_usage_surface(&mut snapshot);
                    } else if revision == 13 {
                        history::freeze_bounded_end_transport(&mut snapshot);
                    } else if revision == 12 {
                        history::freeze_one_shot_end_transport(&mut snapshot);
                    } else if revision == 11 {
                        history::freeze_pre_end_transport(&mut snapshot);
                    } else if revision == 10 {
                        history::freeze_pre_resume_transport(&mut snapshot);
                    } else if revision == 9 {
                        history::freeze_revision9_transport(&mut snapshot);
                    } else if revision == 8 {
                        history::freeze_revision8_request_client(&mut snapshot);
                    } else {
                        history::freeze_pre_request_client(&mut snapshot);
                    }
                    if revision < 15 {
                        history::freeze_opencode_pre_usage_tui(&mut snapshot);
                    }
                    if !history.contains(&snapshot) {
                        alternatives.push(snapshot);
                    }
                }
            }
            history.splice(2..2, alternatives);
        }
        history
    } else {
        Vec::new()
    }
}

/// Qualifies fixed Copilot activation and OpenCode layout variants.
/// No path supplied by receipts, journals or environment creates another variant.
pub fn compiled_variant_matches(
    candidate: &installer::Manifest,
    target: &installer::Manifest,
) -> bool {
    if candidate.harness == "copilot" && target.harness == "copilot" {
        if candidate.revision != target.revision {
            return false;
        }
        let variants = match target.revision {
            7 => [false, true].map(copilot_artifact::historical_activation_manifest),
            8 => [false, true].map(copilot_artifact::managed_activation_manifest),
            _ => return false,
        };
        return variants.iter().flatten().any(|value| value == candidate)
            && variants.iter().flatten().any(|value| value == target);
    }
    if candidate.harness != "opencode" || target.harness != "opencode" {
        return false;
    }
    let variants = [
        opencode_artifact::manifest(),
        opencode_artifact::jsonc_manifest(),
        opencode_artifact::nested_manifest(false),
        opencode_artifact::nested_manifest(true),
    ];
    variants.contains(candidate) && variants.contains(target)
}

/// Freezes exact historical ownership bytes; edits to current modules cannot
/// silently redefine a prior revision. A changed predecessor fails closed until
/// an explicit reviewed historical snapshot is supplied by its installer owner.
pub fn compiled_predecessor_matches(manifest: &installer::Manifest) -> bool {
    use sha2::Digest;
    let expected = match (manifest.harness.as_str(), manifest.revision) {
        ("pi", 2) => "daca64626b1d491199e1418607b7ca29ffad0b15de69811f3842a5c030916751",
        ("opencode", 1) => "36a754204d96c6287951d205011a02ca63bfe48b9c6dbffefdaa1fd4f34eea82",
        _ => return false,
    };
    let Ok(bytes) = serde_json::to_vec(manifest) else {
        return false;
    };
    sha2::Sha256::digest(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>()
        == expected
}
