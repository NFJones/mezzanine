//! Compiled ordinary Claude skills-directory mod artifacts and focused acceptance.
//! Exact owned private files reuse the common installer; no credential/settings,
//! vendor executable, trust review, disabled policy or provider work is changed.

pub mod curated;

use mez_harness_install::error::Result;
use mez_harness_install::installer::Manifest;
use mez_harness_install::reconciliation::{Artifact, Entry};

/// Pins only the installing executable, never a vendor payload, PATH search or
/// launcher environment. Missing representable evidence leaves support absent.
pub fn manifest() -> Option<Manifest> {
    manifest_for_helper(&std::env::current_exe().ok()?).ok()
}

/// Compiles the exact private mod graph for a trusted code-owned helper path.
/// The public CLI supplies only current_exe; tests qualify a built fixed helper.
pub fn manifest_for_helper(helper: &std::path::Path) -> Result<Manifest> {
    build_manifest(helper, 9)
}

/// Exact revision-1 ownership for the same fixed installing executable. No
/// receipt-selected helper path or arbitrary source bytes enter this recipe.
pub fn historical_manifest() -> Option<Manifest> {
    build_manifest(&std::env::current_exe().ok()?, 1).ok()
}

/// Exact revision-2 lifecycle bundle for the same installing executable.
/// Independent template/fingerprint guards cannot accept relocated receipt refs.
pub fn historical_lifecycle_manifest() -> Option<Manifest> {
    build_manifest(&std::env::current_exe().ok()?, 2).ok()
}

/// Exact revision-3 paired-clear bundle before owned negative-proof closure.
/// The old client snapshot cannot borrow authority from current helper bytes.
pub fn historical_paired_clear_manifest() -> Option<Manifest> {
    build_manifest(&std::env::current_exe().ok()?, 3).ok()
}

/// Exact revision-4 negative-proof closure before pending-outcome retention.
/// Independent module/client/step snapshots retain the final shipped authority.
pub fn historical_proof_closure_manifest() -> Option<Manifest> {
    build_manifest(&std::env::current_exe().ok()?, 4).ok()
}

/// Exact revision-5 pending-outcome bundle before bounded settled receipts.
/// Its independent accounting snapshot cannot borrow new active source bytes.
pub fn historical_receipt_manifest() -> Option<Manifest> {
    build_manifest(&std::env::current_exe().ok()?, 5).ok()
}

/// Exact revision-6 before current-epoch request coverage diagnostics.
/// The module matches revision5; the bounded receipt client remains current.
pub fn historical_coverage_manifest() -> Option<Manifest> {
    build_manifest(&std::env::current_exe().ok()?, 6).ok()
}

/// Exact revision7 before accepting bounded response-model metadata labels.
pub fn historical_model_manifest() -> Option<Manifest> {
    build_manifest(&std::env::current_exe().ok()?, 7).ok()
}

/// Exact revision8 before original-parent-correlated child request accounting.
/// It retains the metadata-label projector and the unchanged revision7 entry.
pub fn historical_child_manifest() -> Option<Manifest> {
    build_manifest(&std::env::current_exe().ok()?, 8).ok()
}

/// Builds only current or guarded historical compiled private artifacts.
fn build_manifest(helper: &std::path::Path, revision: u32) -> Result<Manifest> {
    let prefix = "skills/mezzanine-telemetry";
    let module = match revision {
        1 => crate::curated::historical_claude_module_v1(helper)?,
        2 => crate::curated::historical_claude_module_v2(helper)?,
        3 => crate::curated::historical_claude_module_v3(helper)?,
        4 => crate::curated::historical_claude_module_v4(helper)?,
        5 | 6 => crate::curated::historical_claude_module_v5(helper)?,
        7 | 8 => crate::curated::historical_claude_module_v7(helper)?,
        9 => crate::curated::module_source(helper, 10_000)?,
        _ => {
            return Err(
                mez_harness_install::error::HarnessInstallError::invalid_state(
                    "Claude compiled revision unavailable",
                ),
            );
        }
    };
    let mut files = vec![
        (".claude-plugin/plugin.json", b"{\"name\":\"mezzanine-telemetry\",\"version\":\"0.1.0\",\"description\":\"Observational Mezzanine lifecycle and available request accounting\"}\n".to_vec()),
        ("hooks/hooks.json", b"{\"modules\":[\"./register.mjs\"]}\n".to_vec()),
        ("hooks/register.mjs", module.into_bytes()),
        ("hooks/curated_lifetime.mjs", include_bytes!("assets/curated_lifetime.mjs").to_vec()),
        ("hooks/claude_observer.mjs", if revision == 1 { include_bytes!("assets/history/claude_observer_v1.mjs").to_vec() } else { include_bytes!("assets/claude_observer.mjs").to_vec() }),
        ("hooks/claude_request.mjs", if revision <= 7 { include_bytes!("assets/history/claude_request_v7.mjs").to_vec() } else if revision == 8 { include_bytes!("assets/history/claude_request_v8.mjs").to_vec() } else { include_bytes!("assets/claude_request.mjs").to_vec() }),
    ];
    if revision >= 7 {
        files.push((
            "hooks/claude_usage_gap.mjs",
            include_bytes!("assets/claude_usage_gap.mjs").to_vec(),
        ));
    }
    if revision >= 9 {
        files.push((
            "hooks/claude_child_scopes.mjs",
            include_bytes!("assets/claude_child_scopes.mjs").to_vec(),
        ));
    }
    for (name, source) in crate::curated::request_accounting_sources() {
        let path = match name {
            "curated_request_accounting.mjs" => "hooks/curated_request_accounting.mjs",
            "request_accounting.mjs" => "hooks/request_accounting.mjs",
            _ => unreachable!("compiled curated source graph has only two enumerated siblings"),
        };
        let source = if revision <= 5 && name == "request_accounting.mjs" {
            include_str!("assets/history/request_accounting_pre_receipt_bound.mjs")
        } else {
            source
        };
        files.push((path, source.as_bytes().to_vec()));
    }
    Ok(Manifest {
        harness: "claude".into(),
        revision,
        vendor_version: "best-effort".into(),
        entries: files
            .into_iter()
            .map(|(path, bytes)| Entry {
                path: format!("{prefix}/{path}"),
                artifact: Artifact::File { bytes },
            })
            .collect(),
    })
}

/// Compiled Claude asset bytes, addressed by their manifest-relative name.
pub fn asset(name: &str) -> Option<&'static [u8]> {
    ASSETS
        .iter()
        .find(|(candidate, _)| *candidate == name)
        .map(|(_, bytes)| *bytes)
}

static ASSETS: &[(&str, &[u8])] = &[
    (
        "claude_child_scopes.mjs",
        include_bytes!("assets/claude_child_scopes.mjs"),
    ),
    (
        "claude_lifecycle_runner.mjs",
        include_bytes!("assets/claude_lifecycle_runner.mjs"),
    ),
    (
        "claude_observer.mjs",
        include_bytes!("assets/claude_observer.mjs"),
    ),
    (
        "claude_request.mjs",
        include_bytes!("assets/claude_request.mjs"),
    ),
    (
        "claude_request_step.mjs",
        include_bytes!("assets/claude_request_step.mjs"),
    ),
    (
        "claude_usage_gap.mjs",
        include_bytes!("assets/claude_usage_gap.mjs"),
    ),
    (
        "claude_usage_gap_runner.mjs",
        include_bytes!("assets/claude_usage_gap_runner.mjs"),
    ),
    (
        "curated_client.mjs",
        include_bytes!("assets/curated_client.mjs"),
    ),
    (
        "curated_lifetime.mjs",
        include_bytes!("assets/curated_lifetime.mjs"),
    ),
    (
        "curated_module.mjs",
        include_bytes!("assets/curated_module.mjs"),
    ),
    (
        "curated_request_accounting.mjs",
        include_bytes!("assets/curated_request_accounting.mjs"),
    ),
    (
        "curated_request_runner.mjs",
        include_bytes!("assets/curated_request_runner.mjs"),
    ),
    (
        "history/claude_observer_v1.mjs",
        include_bytes!("assets/history/claude_observer_v1.mjs"),
    ),
    (
        "history/claude_request_step_v4.mjs",
        include_bytes!("assets/history/claude_request_step_v4.mjs"),
    ),
    (
        "history/claude_request_step_v6.mjs",
        include_bytes!("assets/history/claude_request_step_v6.mjs"),
    ),
    (
        "history/claude_request_step_v7.mjs",
        include_bytes!("assets/history/claude_request_step_v7.mjs"),
    ),
    (
        "history/claude_request_v7.mjs",
        include_bytes!("assets/history/claude_request_v7.mjs"),
    ),
    (
        "history/claude_request_v8.mjs",
        include_bytes!("assets/history/claude_request_v8.mjs"),
    ),
    (
        "history/curated_client_claude_v1.mjs",
        include_bytes!("assets/history/curated_client_claude_v1.mjs"),
    ),
    (
        "history/curated_client_claude_v4.mjs",
        include_bytes!("assets/history/curated_client_claude_v4.mjs"),
    ),
    (
        "history/curated_module_claude_v1.mjs",
        include_bytes!("assets/history/curated_module_claude_v1.mjs"),
    ),
    (
        "history/curated_module_claude_v2.mjs",
        include_bytes!("assets/history/curated_module_claude_v2.mjs"),
    ),
    (
        "history/curated_module_claude_v4.mjs",
        include_bytes!("assets/history/curated_module_claude_v4.mjs"),
    ),
    (
        "history/curated_module_claude_v6.mjs",
        include_bytes!("assets/history/curated_module_claude_v6.mjs"),
    ),
    (
        "history/curated_module_claude_v7.mjs",
        include_bytes!("assets/history/curated_module_claude_v7.mjs"),
    ),
    (
        "history/request_accounting_pre_receipt_bound.mjs",
        include_bytes!("assets/history/request_accounting_pre_receipt_bound.mjs"),
    ),
    (
        "request_accounting.mjs",
        include_bytes!("assets/request_accounting.mjs"),
    ),
];
