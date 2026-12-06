//! Manifest receipts and exact-entry install/upgrade/uninstall transactions.
//!
//! The adapter registry supplies immutable manifests; process input never supplies
//! executable templates. Receipts record only owned payloads, not surrounding
//! vendor configuration. Artifacts precede private receipt publication and exact
//! legacy-marker removal in one recovery journal. Version 2 keeps original vendor
//! receipt targets; version 3 freezes explicit private placement/source identity.
//! Shared documents may be reformatted on change, but unrelated values survive.
//! Content-free outcomes derive only from the captured authorized plan; requested
//! reconciliation is classified after original pending recovery. Preview facts
//! are not publication proof or evidence of vendor load/enrollment/accounting.

use crate::error::{HarnessInstallError, Result};
use crate::preservation::{VendorArtifactPolicy, reconcile_preserving};
use crate::publication::{Change, PendingRecovery, Publisher, private_receipt_path};
use crate::reconciliation::{Entry, reconcile, validate};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::OnceLock;

/// Trusted release-qualified adapter artifacts and required operator guidance.
/// Compiled trust/history/variant policy supplied once per process.
pub trait CompiledCatalog: Send + Sync {
    fn history(&self, manifest: &Manifest) -> Vec<Manifest>;
    fn variant_matches(&self, candidate: &Manifest, target: &Manifest) -> bool;
    fn opencode_nested(&self, higher: bool) -> Manifest;
    fn opencode_jsonc(&self) -> Manifest;
    fn opencode_manifest(&self) -> Manifest;
    fn opencode_historical(&self) -> Manifest;
    fn policy(&self) -> &dyn VendorArtifactPolicy;
}

static CATALOG: OnceLock<(&'static str, &'static dyn CompiledCatalog)> = OnceLock::new();

/// Registers one process-wide compiled policy. Idempotent calls must pass the
/// same captured instance: the installed pointer and its vtable identify the
/// exact policy, so another instance of the same type with different state is
/// rejected. A losing first-use race re-reads the winner.
pub fn install_compiled_catalog(
    origin: &'static str,
    catalog: &'static dyn CompiledCatalog,
) -> Result<()> {
    if let Some((_, installed)) = CATALOG.get() {
        return if std::ptr::eq(*installed, catalog) {
            Ok(())
        } else {
            Err(HarnessInstallError::invalid_state(
                "compiled catalog already installed for another instance",
            ))
        };
    }
    if CATALOG.set((origin, catalog)).is_err() {
        return match CATALOG.get() {
            Some((_, installed)) if std::ptr::eq(*installed, catalog) => Ok(()),
            Some(_) => Err(HarnessInstallError::invalid_state(
                "compiled catalog already installed for another instance",
            )),
            None => Err(HarnessInstallError::invalid_state(
                "compiled catalog registration failed",
            )),
        };
    }
    Ok(())
}

/// Returns the registered compiled manifest set.
pub fn catalog() -> Result<&'static dyn CompiledCatalog> {
    CATALOG.get().map(|(_, catalog)| *catalog).ok_or_else(|| {
        HarnessInstallError::invalid_state("compiled harness catalog is not installed")
    })
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Manifest {
    pub harness: String,
    pub revision: u32,
    pub vendor_version: String,
    pub entries: Vec<Entry>,
}

/// Accepted ownership; unknown schemas never authorize overwrite or uninstall.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Receipt {
    pub schema: u32,
    pub manifest: Manifest,
}

/// Explicit accepted installation operation, independent of daemon availability.
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub enum Operation {
    Install,
    Uninstall,
}

/// Installation effects only, never a vendor-load/enrollment/accounting claim.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BootstrapOutcome {
    /// First requested install with no previously accepted ownership.
    Installed,
    /// Replacement of an exact recognized predecessor manifest.
    Upgraded,
    /// Current-owned state repair, including receipt placement migration.
    Repaired,
    /// Requested removal of accepted ownership/artifacts.
    Uninstalled,
    /// Original accepted journal settlement, not a new install intention.
    Recovered,
    /// No requested reconciliation effects after any original recovery.
    Unchanged,
}

impl BootstrapOutcome {
    /// Stable content-free labels shared by plain and JSON CLI reports.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Installed => "installed",
            Self::Upgraded => "upgraded",
            Self::Repaired => "repaired",
            Self::Uninstalled => "uninstalled",
            Self::Recovered => "recovered",
            Self::Unchanged => "unchanged",
        }
    }
}

/// Authorized original recovery facts; actual callers receive this only after
/// settlement, while preview callers receive the same planned facts without writes.
#[derive(Debug)]
pub struct RecoveryReport {
    /// Original journal effects, including already-confirmed publication paths.
    pub changed_paths: Vec<String>,
    /// Exact preserved destinations, never archived configuration payloads.
    pub preserved_paths: Vec<String>,
    /// Whether original accepted intent includes exact compiled private adoption.
    pub adopted: bool,
}

/// Original receipt destination is frozen by the journal version and intent.
/// Missing fields belong only to recognized version-2 vendor-root journals.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum ReceiptLocation {
    #[default]
    Vendor,
    Private,
}

/// Journal intent is evidence only; recovery checks both manifests against
/// compiled authority and recomputes every artifact edit from its preimage.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Intent {
    pub manifest: Manifest,
    pub previous: Option<Manifest>,
    pub operation: Operation,
    #[serde(default)]
    pub receipt_location: ReceiptLocation,
    #[serde(default)]
    pub previous_private: Option<Manifest>,
    #[serde(default)]
    pub previous_vendor: Option<Manifest>,
    /// Exact unreceipted compiled bundle, not a previous receipt or journal grant.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub adopted: Option<Manifest>,
    #[serde(default)]
    pub archives: BTreeMap<String, String>,
}

/// New leaf semantics are authority only when an exact compiled graph owns one.
fn has_boolean(intent: &Intent) -> bool {
    std::iter::once(&intent.manifest)
        .chain(intent.previous.iter())
        .chain(intent.previous_private.iter())
        .chain(intent.previous_vendor.iter())
        .chain(intent.adopted.iter())
        .any(|source| {
            source.entries.iter().any(|entry| {
                matches!(
                    entry.artifact,
                    crate::reconciliation::Artifact::JsoncBoolEntry { .. }
                )
            })
        })
}

/// One read-only inspected plan; publication acquires ownership and revalidates
/// all captured preimages, including unchanged artifacts and the receipt.
pub struct Plan {
    publisher: Publisher,
    changes: Vec<Change>,
    observed: Vec<(String, Option<Vec<u8>>)>,
    intent: Intent,
    pending: Option<PendingRecovery>,
    history: Vec<Manifest>,
    /// Captured activation plan only, never evidence of actual vendor loading.
    copilot_activation: Option<&'static str>,
}

impl Plan {
    /// Confirms the recovered pending intent this plan was built from.
    pub fn pending_matches(&self, pending: &Option<PendingRecovery>) -> bool {
        self.pending == *pending
    }

    /// Captured preimage for one path, if this plan observed it.
    pub fn observation(&self, path: &str) -> Option<&Option<Vec<u8>>> {
        self.observed
            .iter()
            .find(|(observed, _)| observed == path)
            .map(|(_, bytes)| bytes)
    }

    /// Appends one product-owned observation to the publication fence.
    pub fn record_observation(&mut self, path: String, bytes: Option<Vec<u8>>) {
        self.observed.push((path, bytes));
    }

    /// Records the captured activation plan without claiming vendor loading.
    pub fn set_copilot_activation(&mut self, status: Option<&'static str>) {
        self.copilot_activation = status;
    }

    /// Authored changes captured for inspection and assertion in tests.
    #[cfg(any(test, feature = "test-hooks"))]
    pub fn changes(&self) -> &[Change] {
        &self.changes
    }

    /// Captured intent captured for assertion in tests.
    #[cfg(any(test, feature = "test-hooks"))]
    pub fn intent(&self) -> &Intent {
        &self.intent
    }

    /// Publication owner used by fault-injection fixtures.
    #[cfg(any(test, feature = "test-hooks"))]
    pub fn publisher(&self) -> &Publisher {
        &self.publisher
    }

    /// Mutable publication owner for lock-ordering fixtures.
    #[cfg(any(test, feature = "test-hooks"))]
    pub fn publisher_mut(&mut self) -> &mut Publisher {
        &mut self.publisher
    }

    /// Recovered pending intent for fixture assertions.
    #[cfg(any(test, feature = "test-hooks"))]
    pub fn pending(&self) -> Option<&PendingRecovery> {
        self.pending.as_ref()
    }
}

/// Validates bounded registry metadata and one artifact per destination.
fn validate_manifest(manifest: &Manifest) -> Result<()> {
    if manifest.harness.is_empty()
        || manifest.harness.len() > 32
        || !manifest
            .harness
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte == b'-')
        || manifest.revision == 0
        || manifest.vendor_version.is_empty()
        || manifest.vendor_version.len() > 128
        || manifest.vendor_version.chars().any(char::is_control)
        || manifest.entries.is_empty()
        || manifest.entries.len() > 15
    {
        return Err(HarnessInstallError::invalid_args(
            "bootstrap manifest bounds",
        ));
    }
    let mut paths = BTreeSet::new();
    for entry in &manifest.entries {
        validate(entry)?;
        if entry.path.starts_with("mez-bootstrap-ownership-")
            || entry.path.starts_with("@mez-bootstrap")
            || !paths.insert(&entry.path)
        {
            return Err(HarnessInstallError::invalid_args(
                "bootstrap duplicate or reserved destination",
            ));
        }
    }
    receipt_bytes(manifest)?;
    Ok(())
}

/// Bounds the serialized receipt at admission, not after artifact publication.
pub fn receipt_bytes(manifest: &Manifest) -> Result<Vec<u8>> {
    let bytes = serde_json::to_vec(&Receipt {
        schema: 1,
        manifest: manifest.clone(),
    })
    .map_err(|error| {
        HarnessInstallError::invalid_state(format!("bootstrap receipt encoding: {error}"))
    })?;
    if bytes.len() > 1024 * 1024 {
        return Err(HarnessInstallError::invalid_args(
            "bootstrap serialized ownership receipt exceeds byte limit",
        ));
    }
    Ok(bytes)
}

/// Reads a protected marker through actual captured root evidence for CLI tests.
/// Production inspection stays behind planning/recovery and exposes no fixture API.
#[cfg(any(test, feature = "test-hooks"))]
pub fn fixture_private_receipt(root: &Path, home: &Path, harness: &str) -> Result<Option<Vec<u8>>> {
    Publisher::inspect_private(root, home)
        .and_then(|publisher| publisher.read(&private_receipt_path(harness)?))
}

/// Captures a deterministic ownership-checked plan without changing destinations.
/// Recognized pending intent is virtually completed before requested reconciliation.
pub fn plan(root: &Path, manifest: &Manifest, operation: Operation) -> Result<Plan> {
    plan_with_history(root, manifest, operation, &catalog()?.history(manifest))
}

/// Captures a plan with caller-owned compiled historical revisions. Neither a
/// receipt nor process input can add a recognized revision to this authority.
pub fn plan_with_history(
    root: &Path,
    manifest: &Manifest,
    operation: Operation,
    history: &[Manifest],
) -> Result<Plan> {
    validate_manifest(manifest)?;
    plan_with_publisher(Publisher::inspect(root)?, manifest, operation, history)
}

/// Captures a private-journal plan with explicit HOME and native root witnesses.
/// Public CLI intents share compiled history and deterministic reconciliation
/// through this owner; actual OS access governs vendor-directory eligibility.
pub fn plan_private(
    root: &Path,
    home: &Path,
    manifest: &Manifest,
    operation: Operation,
) -> Result<Plan> {
    validate_manifest(manifest)?;
    let publisher = Publisher::inspect_private(root, home)?;
    let history = catalog()?.history(manifest);
    if manifest.harness == "copilot" && catalog()?.variant_matches(manifest, manifest) {
        return Err(HarnessInstallError::invalid_state(
            "copilot planning is product-owned",
        ));
    }
    if manifest.harness == "opencode" && catalog()?.variant_matches(manifest, manifest) {
        let pending = publisher.inspect_pending_authorized(|version, value, changes| {
            authorize_recovery(&publisher, manifest, &history, version, value, changes)
        })?;
        let mut observations = Vec::new();
        for path in ["tui.json", "tui.jsonc"] {
            let bytes = if let Some(change) = pending
                .as_ref()
                .and_then(|pending| pending.changes.iter().find(|change| change.path == path))
            {
                change.after.clone()
            } else {
                publisher.read(path)?
            };
            observations.push((path.to_string(), bytes));
        }
        let higher = observations[1].1.is_some();
        let nested = observations[usize::from(higher)]
            .1
            .as_deref()
            .map(crate::jsonc::plugin_pointer)
            .transpose()?
            == Some("/tui/plugin");
        let selected = if nested {
            catalog()?.opencode_nested(higher)
        } else if higher {
            catalog()?.opencode_jsonc()
        } else {
            catalog()?.opencode_manifest()
        };
        let mut plan = plan_with_publisher(publisher, &selected, operation, &history)?;
        if plan.pending != pending {
            return Err(HarnessInstallError::conflict(
                "bootstrap TUI selection recovery changed",
            ));
        }
        for observation in observations {
            if let Some((_, bytes)) = plan
                .observed
                .iter()
                .find(|(path, _)| path == &observation.0)
            {
                if bytes != &observation.1 {
                    return Err(HarnessInstallError::conflict(
                        "bootstrap TUI selection preimage changed",
                    ));
                }
            } else {
                plan.observed.push(observation);
            }
        }
        Ok(plan)
    } else {
        plan_with_publisher(publisher, manifest, operation, &history)
    }
}

/// Builds one deterministic plan through its captured publication owner.
/// Both legacy and private journal paths retain the same compiled authority,
/// virtual recovery overlay and preimage validation before any publication.
pub fn plan_with_publisher(
    publisher: Publisher,
    manifest: &Manifest,
    operation: Operation,
    history: &[Manifest],
) -> Result<Plan> {
    if !publisher.uses_private_state()
        && manifest.entries.iter().any(|entry| {
            matches!(
                entry.artifact,
                crate::reconciliation::Artifact::JsonArrayEntries { .. }
                    | crate::reconciliation::Artifact::JsoncArrayEntry { .. }
                    | crate::reconciliation::Artifact::JsoncBoolEntry { .. }
            )
        })
    {
        return Err(HarnessInstallError::invalid_args(
            "bootstrap multi-array ownership requires private publication",
        ));
    }
    let pending = publisher.inspect_pending_authorized(|version, value, changes| {
        authorize_recovery(&publisher, manifest, history, version, value, changes)
    })?;
    let read = |path: &str| -> Result<Option<Vec<u8>>> {
        if let Some(change) = pending
            .as_ref()
            .and_then(|pending| pending.changes.iter().find(|change| change.path == path))
        {
            Ok(change.after.clone())
        } else {
            publisher.read(path)
        }
    };
    let vendor_receipt_path = format!("mez-bootstrap-ownership-{}.json", manifest.harness);
    let receipt_location = if publisher.uses_private_state() {
        ReceiptLocation::Private
    } else {
        ReceiptLocation::Vendor
    };
    let receipt_path = if receipt_location == ReceiptLocation::Private {
        private_receipt_path(&manifest.harness)?
    } else {
        vendor_receipt_path.clone()
    };
    let receipt_bytes = read(&receipt_path)?;
    let vendor_bytes = if receipt_location == ReceiptLocation::Private {
        read(&vendor_receipt_path)?
    } else {
        None
    };
    let primary: Option<Receipt> = receipt_bytes
        .as_ref()
        .map(|bytes| {
            serde_json::from_slice(bytes).map_err(|_| {
                HarnessInstallError::conflict("bootstrap receipt invalid; no mutation")
            })
        })
        .transpose()?;
    let vendor: Option<Receipt> = vendor_bytes
        .as_ref()
        .map(|bytes| {
            serde_json::from_slice(bytes).map_err(|_| {
                HarnessInstallError::conflict("bootstrap legacy receipt invalid; no mutation")
            })
        })
        .transpose()?;
    for receipt in primary.iter().chain(&vendor) {
        if receipt.schema != 1 || receipt.manifest.harness != manifest.harness {
            return Err(HarnessInstallError::conflict(
                "bootstrap receipt identity/version mismatch",
            ));
        }
        validate_manifest(&receipt.manifest)?;
        if receipt.manifest != *manifest
            && !history.contains(&receipt.manifest)
            && !catalog()?.variant_matches(&receipt.manifest, manifest)
        {
            return Err(HarnessInstallError::conflict(
                "bootstrap receipt is not a recognized compiled manifest revision; no publication; preserve existing files and receipts; use a trusted installer that recognizes this receipt, or review the legacy installation for manual migration",
            ));
        }
    }
    if let (Some(primary), Some(vendor)) = (&primary, &vendor)
        && primary.manifest != vendor.manifest
    {
        return Err(HarnessInstallError::conflict(
            "bootstrap ownership receipt copies disagree; no mutation",
        ));
    }
    let previous_private = if receipt_location == ReceiptLocation::Private {
        primary.as_ref().map(|receipt| receipt.manifest.clone())
    } else {
        None
    };
    let previous_vendor = if receipt_location == ReceiptLocation::Private {
        vendor.as_ref().map(|receipt| receipt.manifest.clone())
    } else {
        None
    };
    let previous = primary.or(vendor);
    let adopted = if previous.is_none()
        && receipt_location == ReceiptLocation::Private
        && matches!(operation, Operation::Install)
    {
        super::adoption::recognize(manifest, history, &read)?
    } else {
        None
    };
    let old = previous
        .as_ref()
        .map(|receipt| &receipt.manifest)
        .or(adopted.as_ref())
        .map(|manifest| {
            manifest
                .entries
                .iter()
                .map(|entry| (entry.path.clone(), &entry.artifact))
                .collect::<BTreeMap<_, _>>()
        })
        .unwrap_or_default();
    let desired = if matches!(operation, Operation::Install) {
        manifest
            .entries
            .iter()
            .map(|entry| (entry.path.clone(), &entry.artifact))
            .collect::<BTreeMap<_, _>>()
    } else {
        BTreeMap::new()
    };
    let paths = old
        .keys()
        .chain(desired.keys())
        .cloned()
        .collect::<BTreeSet<_>>();
    if paths.len() > 15 {
        return Err(HarnessInstallError::invalid_args(
            "bootstrap upgrade destination limit",
        ));
    }
    let mut changes = Vec::new();
    let mut archive_requirements = BTreeMap::new();
    let mut observed = vec![(receipt_path.clone(), receipt_bytes.clone())];
    if receipt_location == ReceiptLocation::Private {
        observed.push((vendor_receipt_path.clone(), vendor_bytes.clone()));
    }
    for path in paths {
        let before = read(&path)?;
        observed.push((path.clone(), before.clone()));
        if adopted.is_some()
            && let Some(crate::reconciliation::Artifact::File { bytes }) = old.get(&path).copied()
            && before.as_deref() != Some(bytes.as_slice())
        {
            return Err(HarnessInstallError::conflict(
                "bootstrap adopted bundle changed during inspection",
            ));
        }
        let (after, archive) = reconcile_preserving(
            &manifest.harness,
            &path,
            before.as_deref(),
            old.get(&path).copied(),
            desired.get(&path).copied(),
            (receipt_location == ReceiptLocation::Private).then_some(9),
            catalog()?.policy(),
        )?;
        if let Some(archive) = archive {
            archive_requirements.insert(path.clone(), archive.clone());
            let archived = read(&archive)?;
            if archived.is_some() && archived != before {
                return Err(HarnessInstallError::conflict(
                    "bootstrap archive collision; no overwrite",
                ));
            }
            observed.push((archive.clone(), archived.clone()));
            if archived.is_none() {
                changes.push(Change {
                    path: archive,
                    before: None,
                    after: before.clone(),
                });
            }
        }
        if before != after {
            changes.push(Change {
                path,
                before,
                after,
            });
        }
    }
    let after = if matches!(operation, Operation::Install) {
        Some(
            serde_json::to_vec(&Receipt {
                schema: 1,
                manifest: manifest.clone(),
            })
            .map_err(|error| {
                HarnessInstallError::invalid_state(format!("bootstrap receipt encoding: {error}"))
            })?,
        )
    } else {
        None
    };
    if after
        .as_ref()
        .is_some_and(|bytes| bytes.len() > 1024 * 1024)
    {
        return Err(HarnessInstallError::invalid_args(
            "bootstrap serialized ownership receipt exceeds byte limit",
        ));
    }
    if receipt_bytes != after {
        changes.push(Change {
            path: receipt_path,
            before: receipt_bytes,
            after,
        });
    }
    if let Some(before) = vendor_bytes {
        changes.push(Change {
            path: vendor_receipt_path,
            before: Some(before),
            after: None,
        });
    }
    Ok(Plan {
        publisher,
        changes,
        observed,
        intent: Intent {
            manifest: manifest.clone(),
            previous: previous.map(|receipt| receipt.manifest),
            operation,
            receipt_location,
            previous_private,
            previous_vendor,
            adopted,
            archives: archive_requirements,
        },
        pending,
        history: history.to_vec(),
        copilot_activation: None,
    })
}

impl Plan {
    /// Returns the captured default/policy decision without rereading user data.
    pub fn copilot_activation(&self) -> Option<&'static str> {
        self.copilot_activation
    }

    /// Stops a controlled fixture after one confirmed publication boundary.
    /// This test-only seam drives CLI recovery with real accepted engine intent;
    /// no public CLI flag, process-visible manifest, or production fault is added.
    #[cfg(any(test, feature = "test-hooks"))]
    pub fn fixture_interrupt_after(&self, count: usize) {
        self.publisher.stop_after.set(Some(count));
    }

    /// Whether publication must first finish an accepted original operation.
    pub fn recovery_pending(&self) -> bool {
        self.pending.is_some()
    }

    /// Reports qualified requested/original adoption, not proof of publication.
    pub fn adoption_pending(&self) -> bool {
        self.intent.adopted.is_some() || self.pending.iter().any(|pending| pending.adopted)
    }

    /// Classifies requested reconciliation after any original pending recovery.
    /// Receipt migration counts as repair; runtime behavior is not inspected.
    pub fn outcome(&self) -> BootstrapOutcome {
        if self.changes.is_empty() {
            BootstrapOutcome::Unchanged
        } else if matches!(self.intent.operation, Operation::Uninstall) {
            BootstrapOutcome::Uninstalled
        } else if let Some(previous) = self
            .intent
            .previous
            .as_ref()
            .or(self.intent.adopted.as_ref())
        {
            if previous == &self.intent.manifest {
                BootstrapOutcome::Repaired
            } else {
                BootstrapOutcome::Upgraded
            }
        } else {
            BootstrapOutcome::Installed
        }
    }

    /// Reports required preservation for requested and original pending intent.
    /// Reused exact archives count; this is not evidence publication has occurred.
    pub fn preserved_paths(&self) -> Vec<&str> {
        self.intent
            .archives
            .keys()
            .map(String::as_str)
            .chain(
                self.pending
                    .iter()
                    .flat_map(|pending| pending.preserved_paths.iter().map(String::as_str)),
            )
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect()
    }

    /// Reports planned changes without exposing any configuration payload.
    pub fn changed_paths(&self) -> Vec<&str> {
        let mut seen = BTreeSet::new();
        self.pending
            .iter()
            .flat_map(|pending| &pending.changes)
            .chain(&self.changes)
            .map(|change| change.path.as_str())
            .filter(|path| seen.insert(*path))
            .collect()
    }

    /// Publishes the accepted plan once; no-op plans do not write any journal.
    pub fn apply(mut self) -> Result<()> {
        let unbound_receipt = self
            .publisher
            .private_state_is_unbound()
            .then(|| private_receipt_path(&self.intent.manifest.harness))
            .transpose()?;
        if !self.changes.is_empty() || self.pending.is_some() {
            self.publisher.acquire_lock()?;
        }
        if let Some(pending) = &self.pending {
            let current =
                self.publisher
                    .inspect_pending_authorized(|version, value, changes| {
                        authorize_recovery(
                            &self.publisher,
                            &self.intent.manifest,
                            &self.history,
                            version,
                            value,
                            changes,
                        )
                    })?;
            if current.as_ref() != Some(pending) {
                return Err(HarnessInstallError::conflict(
                    "bootstrap inspected recovery changed; no publication",
                ));
            }
            // Unchanged requested-plan paths must remain exact before recovery
            // too; otherwise a stale preview could settle prior intent first.
            for (path, before) in &self.observed {
                let virtual_bytes = match pending.changes.iter().find(|change| change.path == *path)
                {
                    Some(change) => change.after.clone(),
                    None => self.publisher.read(path)?,
                };
                if virtual_bytes != *before {
                    return Err(HarnessInstallError::conflict(
                        "bootstrap inspected preimage changed; no publication",
                    ));
                }
            }
            self.publisher
                .recover_pending_authorized(pending, |version, value, changes| {
                    authorize_recovery(
                        &self.publisher,
                        &self.intent.manifest,
                        &self.history,
                        version,
                        value,
                        changes,
                    )
                })?;
        }
        self.publisher.require_no_pending_journal()?;
        for (path, before) in &self.observed {
            let current = self.publisher.read(path)?;
            if current != *before {
                if before.is_none() && unbound_receipt.as_ref() == Some(path) {
                    return Err(HarnessInstallError::conflict(
                        "bootstrap private ownership receipt appeared after root creation; no publication; preserve the receipt and inspect the current installation before retrying",
                    ));
                }
                return Err(HarnessInstallError::conflict(
                    "bootstrap inspected preimage changed; no publication",
                ));
            }
        }
        if self.changes.is_empty() {
            return Ok(());
        }
        let intent = serde_json::to_value(&self.intent).map_err(|error| {
            HarnessInstallError::invalid_state(format!("bootstrap intent encoding: {error}"))
        })?;
        if has_boolean(&self.intent) {
            self.publisher
                .apply_boolean_authorized(self.changes, intent)
        } else {
            self.publisher.apply_authorized(self.changes, intent)
        }
    }
}

/// Explicitly settles previously accepted intent; conflicts preserve the journal.
/// Public private-state recovery shares compiled authorization and exact source
/// fencing with normal installation. An absent root is a no-op, never creation.
pub fn recover_private(root: &Path, home: &Path, manifest: &Manifest) -> Result<bool> {
    Ok(recover_private_mode(root, home, manifest, false)?.is_some())
}

/// Previews original accepted private/legacy intent without locks or writes.
/// Unknown or conflicting copies remain errors; root absence returns no work.
pub fn preview_recovery_private(
    root: &Path,
    home: &Path,
    manifest: &Manifest,
) -> Result<Option<RecoveryReport>> {
    recover_private_mode(root, home, manifest, true)
}

/// Returns actual settlement facts through the same single captured owner used
/// by boolean recovery. Failures emit no success report and never reapply effects.
pub fn recover_private_report(
    root: &Path,
    home: &Path,
    manifest: &Manifest,
) -> Result<Option<RecoveryReport>> {
    recover_private_mode(root, home, manifest, false)
}

/// Uses the same captured private publication owner for inspection and explicit
/// original-operation recovery. No unlocked recovery/replanning shortcut exists.
fn recover_private_mode(
    root: &Path,
    home: &Path,
    manifest: &Manifest,
    preview: bool,
) -> Result<Option<RecoveryReport>> {
    validate_manifest(manifest)?;
    let history = catalog()?.history(manifest);
    recover_private_owner(
        Publisher::inspect_private(root, home)?,
        manifest,
        &history,
        preview,
    )
}

/// Settles explicit recovery through one already captured private publisher.
/// Snapshot inspection precedes acquisition; exact reauthorization and source
/// fencing occur under the same retained owner before any recovery effects.
pub fn recover_private_owner(
    mut publisher: Publisher,
    manifest: &Manifest,
    history: &[Manifest],
    preview: bool,
) -> Result<Option<RecoveryReport>> {
    let Some(pending) = publisher.inspect_pending_authorized(|version, value, changes| {
        authorize_recovery(&publisher, manifest, history, version, value, changes)
    })?
    else {
        return Ok(None);
    };
    let report = RecoveryReport {
        changed_paths: pending
            .changes
            .iter()
            .map(|change| change.path.clone())
            .collect(),
        preserved_paths: pending.preserved_paths.clone(),
        adopted: pending.adopted,
    };
    if preview {
        return Ok(Some(report));
    }
    publisher.acquire_lock()?;
    publisher.recover_pending_authorized(&pending, |version, value, changes| {
        authorize_recovery(&publisher, manifest, history, version, value, changes)
    })?;
    Ok(Some(report))
}

/// Explicitly settles previously accepted intent; conflicts preserve the journal.
pub fn recover(root: &Path, manifest: &Manifest) -> Result<bool> {
    recover_with_history(root, manifest, &catalog()?.history(manifest))
}

/// Previews accepted recovery with compiled authority and no root/state writes.
/// None means no pending journal; Some(empty) still means accepted pending work.
pub fn preview_recovery(root: &Path, manifest: &Manifest) -> Result<Option<Vec<String>>> {
    recover_with_history_mode(root, manifest, &catalog()?.history(manifest), true)
}

/// Authorizes recovery only for the selected compiled release and recognized
/// historical revisions. Journal paths/payloads never supply mutation authority.
pub fn recover_with_history(
    root: &Path,
    manifest: &Manifest,
    history: &[Manifest],
) -> Result<bool> {
    Ok(recover_with_history_mode(root, manifest, history, false)?.is_some())
}

/// Uses one authorization closure for read-only preview and locked recovery;
/// journal payloads never become new path/manifest authority in either mode.
fn recover_with_history_mode(
    root: &Path,
    manifest: &Manifest,
    history: &[Manifest],
    preview: bool,
) -> Result<Option<Vec<String>>> {
    validate_manifest(manifest)?;
    let publisher = if preview {
        Publisher::inspect(root)?
    } else {
        Publisher::open(root)?
    };
    let authorize = |version: u32, value: &serde_json::Value, changes: &[Change]| {
        authorize_recovery(&publisher, manifest, history, version, value, changes)
    };
    if preview {
        Ok(publisher
            .inspect_recovery_authorized(authorize)?
            .map(|changes| changes.into_iter().map(|change| change.path).collect()))
    } else {
        Ok(publisher.recover_authorized(authorize)?.then(Vec::new))
    }
}

/// Recomputes original-operation authority from compiled manifests and actual
/// omitted destinations. Shared by explicit recovery and virtual normal plans;
/// caller-owned journal bytes never introduce paths or artifact identities.
/// Leaf-typed adapter for callbacks that must return the installer result.
pub fn authorize_recovery(
    publisher: &Publisher,
    manifest: &Manifest,
    history: &[Manifest],
    version: u32,
    value: &serde_json::Value,
    changes: &[Change],
) -> crate::error::Result<()> {
    authorize_recovery_product(publisher, manifest, history, version, value, changes)
}

fn authorize_recovery_product(
    publisher: &Publisher,
    manifest: &Manifest,
    history: &[Manifest],
    version: u32,
    value: &serde_json::Value,
    changes: &[Change],
) -> Result<()> {
    let intent: Intent = serde_json::from_value(value.clone())
        .map_err(|_| HarnessInstallError::conflict("bootstrap journal intent invalid"))?;
    if let Some(adopted) = &intent.adopted {
        if version < 6
            || intent.receipt_location != ReceiptLocation::Private
            || !matches!(intent.operation, Operation::Install)
            || intent.previous.is_some()
            || intent.previous_private.is_some()
            || intent.previous_vendor.is_some()
            || adopted.harness != manifest.harness
            || (adopted != manifest && !history.contains(adopted))
        {
            return Err(HarnessInstallError::forbidden(
                "bootstrap adoption provenance/version unavailable",
            ));
        }
        validate_manifest(adopted)?;
        crate::adoption::prove_preimages(adopted, changes, |path| publisher.read(path))?;
    }
    if (version == 2
        && (intent.receipt_location != ReceiptLocation::Vendor
            || intent.previous_private.is_some()
            || intent.previous_vendor.is_some()))
        || (version >= 3 && intent.receipt_location != ReceiptLocation::Private)
    {
        return Err(HarnessInstallError::forbidden(
            "bootstrap journal receipt placement/version mismatch",
        ));
    }
    let compiled = catalog()?;
    if intent.manifest.harness != manifest.harness
        || (intent.manifest != *manifest
            && !history.contains(&intent.manifest)
            && !compiled.variant_matches(&intent.manifest, manifest))
        || intent.previous.as_ref().is_some_and(|old| {
            old.harness != manifest.harness
                || (old != manifest
                    && !history.contains(old)
                    && !compiled.variant_matches(old, manifest))
        })
    {
        return Err(HarnessInstallError::forbidden(
            "bootstrap recovery manifest/release mismatch",
        ));
    }
    // Compiled membership above is authority; the journal only identifies
    // which original immutable target must finish before current refresh.
    if (version < 9 && has_boolean(&intent)) || (version == 9 && !has_boolean(&intent)) {
        return Err(HarnessInstallError::forbidden(
            "bootstrap journal boolean ownership version mismatch",
        ));
    }
    if version < 8
        && std::iter::once(&intent.manifest)
            .chain(intent.previous.iter())
            .chain(intent.previous_private.iter())
            .chain(intent.previous_vendor.iter())
            .any(|source| source.harness == "claude")
    {
        return Err(HarnessInstallError::forbidden(
            "bootstrap historical journal cannot authorize Claude mod ownership",
        ));
    }
    if version < 5
        && std::iter::once(&intent.manifest)
            .chain(intent.previous.iter())
            .chain(intent.previous_private.iter())
            .chain(intent.previous_vendor.iter())
            .any(|source| {
                source.entries.iter().any(|entry| {
                    matches!(
                        entry.artifact,
                        crate::reconciliation::Artifact::JsonArrayEntries { .. }
                    )
                })
            })
    {
        return Err(HarnessInstallError::forbidden(
            "bootstrap historical journal cannot authorize multi-array ownership",
        ));
    }
    if version < 7
        && std::iter::once(&intent.manifest)
            .chain(intent.previous.iter())
            .chain(intent.previous_private.iter())
            .chain(intent.previous_vendor.iter())
            .any(|source| {
                source.entries.iter().any(|entry| {
                    matches!(
                        entry.artifact,
                        crate::reconciliation::Artifact::JsoncArrayEntry { .. }
                    )
                })
            })
    {
        return Err(HarnessInstallError::forbidden(
            "bootstrap historical journal cannot authorize JSONC ownership",
        ));
    }
    let target = &intent.manifest;
    validate_manifest(target)?;
    if let Some(old) = &intent.previous {
        validate_manifest(old)?;
    }
    for source in intent
        .previous_private
        .iter()
        .chain(&intent.previous_vendor)
    {
        if source.harness != manifest.harness
            || (source != manifest
                && !history.contains(source)
                && !catalog()?.variant_matches(source, manifest))
        {
            return Err(HarnessInstallError::forbidden(
                "bootstrap recovery receipt source outside compiled history",
            ));
        }
        validate_manifest(source)?;
    }
    if intent.receipt_location == ReceiptLocation::Private
        && (intent
            .previous_private
            .as_ref()
            .or(intent.previous_vendor.as_ref())
            != intent.previous.as_ref()
            || matches!((&intent.previous_private, &intent.previous_vendor), (Some(left), Some(right)) if left != right))
    {
        return Err(HarnessInstallError::forbidden(
            "bootstrap recovery receipt sources disagree",
        ));
    }
    let old = intent
        .previous
        .as_ref()
        .or(intent.adopted.as_ref())
        .map(|old| {
            old.entries
                .iter()
                .map(|entry| (entry.path.as_str(), &entry.artifact))
                .collect::<BTreeMap<_, _>>()
        })
        .unwrap_or_default();
    let desired = if matches!(intent.operation, Operation::Install) {
        target
            .entries
            .iter()
            .map(|entry| (entry.path.as_str(), &entry.artifact))
            .collect::<BTreeMap<_, _>>()
    } else {
        BTreeMap::new()
    };
    let vendor_receipt_path = format!("mez-bootstrap-ownership-{}.json", manifest.harness);
    let receipt_path = if intent.receipt_location == ReceiptLocation::Private {
        private_receipt_path(&manifest.harness)?
    } else {
        vendor_receipt_path.clone()
    };
    let mut paths = BTreeSet::new();
    let mut required_archives = BTreeMap::new();
    let mut archive_requirements = BTreeMap::new();
    for change in changes {
        let prior = old.get(change.path.as_str()).copied();
        let next = desired.get(change.path.as_str()).copied();
        if prior.is_some() || next.is_some() {
            let (after, archive) = reconcile_preserving(
                &manifest.harness,
                &change.path,
                change.before.as_deref(),
                prior,
                next,
                Some(version),
                catalog()?.policy(),
            )?;
            if after != change.after {
                return Err(HarnessInstallError::forbidden(
                    "recovery artifact payload mismatch",
                ));
            }
            if let Some(archive) = archive {
                archive_requirements.insert(change.path.clone(), archive.clone());
                required_archives.insert(archive, change.before.clone());
            }
        }
    }
    if intent.archives != archive_requirements || (version < 4 && !intent.archives.is_empty()) {
        return Err(HarnessInstallError::forbidden(
            "recovery archive requirements differ from compiled preservation",
        ));
    }
    let mut seen_archives = BTreeSet::new();
    let mut receipt_phase = false;
    let mut vendor_receipt_seen = false;
    for change in changes {
        if !paths.insert(change.path.as_str()) {
            return Err(HarnessInstallError::conflict(
                "duplicate recovery destination",
            ));
        }
        if change.path.starts_with("@mez-bootstrap-archive/") {
            if version < 4
                || receipt_phase
                || change.before.is_some()
                || required_archives.get(&change.path) != Some(&change.after)
            {
                return Err(HarnessInstallError::forbidden(
                    "recovery archive outside qualified preservation",
                ));
            }
            seen_archives.insert(change.path.clone());
        } else if change.path == receipt_path {
            if intent.receipt_location == ReceiptLocation::Private && vendor_receipt_seen {
                return Err(HarnessInstallError::forbidden(
                    "recovery private receipt must precede legacy removal",
                ));
            }
            receipt_phase = true;
            let previous: Option<Receipt> = change
                .before
                .as_ref()
                .map(|bytes| serde_json::from_slice(bytes))
                .transpose()
                .map_err(|_| HarnessInstallError::conflict("recovery receipt invalid"))?;
            if previous.as_ref().is_some_and(|receipt| receipt.schema != 1)
                || previous.map(|receipt| receipt.manifest)
                    != if intent.receipt_location == ReceiptLocation::Private {
                        intent.previous_private.clone()
                    } else {
                        intent.previous.clone()
                    }
            {
                return Err(HarnessInstallError::forbidden(
                    "recovery prior receipt mismatch",
                ));
            }
            let expected = if matches!(intent.operation, Operation::Install) {
                Some(receipt_bytes(target)?)
            } else {
                None
            };
            if change.after != expected {
                return Err(HarnessInstallError::forbidden(
                    "recovery receipt payload mismatch",
                ));
            }
        } else if intent.receipt_location == ReceiptLocation::Private
            && change.path == vendor_receipt_path
        {
            receipt_phase = true;
            vendor_receipt_seen = true;
            let previous: Receipt =
                serde_json::from_slice(change.before.as_deref().ok_or_else(|| {
                    HarnessInstallError::forbidden("recovery legacy receipt removal lacks preimage")
                })?)
                .map_err(|_| HarnessInstallError::conflict("recovery legacy receipt invalid"))?;
            if previous.schema != 1
                || Some(previous.manifest) != intent.previous_vendor
                || change.after.is_some()
            {
                return Err(HarnessInstallError::forbidden(
                    "recovery legacy receipt migration mismatch",
                ));
            }
        } else {
            if intent.receipt_location == ReceiptLocation::Private && receipt_phase {
                return Err(HarnessInstallError::forbidden(
                    "recovery artifacts must precede receipt settlement",
                ));
            }
            let prior = old.get(change.path.as_str()).copied();
            let next = desired.get(change.path.as_str()).copied();
            if prior.is_none() && next.is_none() {
                return Err(HarnessInstallError::forbidden(
                    "recovery destination outside compiled manifest",
                ));
            }
            let (after, archive) = reconcile_preserving(
                &manifest.harness,
                &change.path,
                change.before.as_deref(),
                prior,
                next,
                Some(version),
                catalog()?.policy(),
            )?;
            if after != change.after {
                return Err(HarnessInstallError::forbidden(
                    "recovery artifact payload mismatch",
                ));
            }
            if let Some(archive) = archive
                && !seen_archives.contains(&archive)
                && (changes.iter().any(|change| change.path == archive)
                    || publisher.read(&archive)? != change.before)
            {
                return Err(HarnessInstallError::forbidden(
                    "recovery required archive absent or misordered",
                ));
            }
        }
    }
    // Omitted destinations must already satisfy the exact desired state;
    // a forged journal cannot omit a required edit or ownership receipt.
    for path in old.keys().chain(desired.keys()) {
        if paths.contains(path) {
            continue;
        }
        let current = publisher.read(path)?;
        let next = desired.get(path).copied();
        if next.is_some() {
            if reconcile(current.as_deref(), next, next)? != current {
                return Err(HarnessInstallError::conflict(
                    "recovery omitted artifact changed",
                ));
            }
        } else if let Some(artifact) = old.get(path)
            && reconcile(current.as_deref(), None, Some(artifact)).is_err()
        {
            return Err(HarnessInstallError::conflict(
                "recovery omitted removal remains owned",
            ));
        }
    }
    if !paths.contains(receipt_path.as_str()) {
        let current = publisher.read(&receipt_path)?;
        let expected = if matches!(intent.operation, Operation::Install) {
            Some(receipt_bytes(target)?)
        } else {
            None
        };
        if current != expected {
            return Err(HarnessInstallError::conflict(
                "recovery omitted ownership receipt",
            ));
        }
    }
    if intent.receipt_location == ReceiptLocation::Private
        && !paths.contains(vendor_receipt_path.as_str())
        && publisher.read(&vendor_receipt_path)?.is_some()
    {
        return Err(HarnessInstallError::conflict(
            "recovery omitted legacy ownership receipt removal",
        ));
    }
    Ok(())
}

#[cfg(test)]
mod catalog_registration_tests {
    use super::*;

    #[allow(dead_code)]
    struct PolicyA(u8);

    impl CompiledCatalog for PolicyA {
        fn history(&self, _: &Manifest) -> Vec<Manifest> {
            Vec::new()
        }
        fn variant_matches(&self, _: &Manifest, _: &Manifest) -> bool {
            false
        }
        fn opencode_nested(&self, _: bool) -> Manifest {
            unimplemented!()
        }
        fn opencode_jsonc(&self) -> Manifest {
            unimplemented!()
        }
        fn opencode_manifest(&self) -> Manifest {
            unimplemented!()
        }
        fn opencode_historical(&self) -> Manifest {
            unimplemented!()
        }
        fn policy(&self) -> &dyn VendorArtifactPolicy {
            unimplemented!()
        }
    }

    static POLICY: PolicyA = PolicyA(0);
    static OTHER_INSTANCE: PolicyA = PolicyA(1);

    #[test]
    fn registration_requires_the_installed_instance() {
        if catalog().is_err() {
            install_compiled_catalog("a", &POLICY).expect("first registration");
        }
        install_compiled_catalog("a", &POLICY).expect("same instance is idempotent");
        assert!(
            install_compiled_catalog("b", &OTHER_INSTANCE).is_err(),
            "another instance of the same type must conflict"
        );
        assert!(catalog().is_ok());
    }
}
