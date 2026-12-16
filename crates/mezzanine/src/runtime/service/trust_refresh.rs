//! Persisted project-trust refresh and live-state reconciliation.
//!
//! Long-running services retain trust in memory, while standalone CLI commands
//! can update the shared database. This module refreshes that state at explicit
//! trust-sensitive boundaries, invalidates generation-keyed authority evidence,
//! and contracts live permissions before reporting malformed external state.

use super::{
    ConfigScope, EventKind, MezError, Path, ProjectTrustStore, Result, RuntimeSessionService,
    TrustDecision, json_escape,
};
use crate::security::project::{
    ProjectTrustProvenance, ProjectTrustSnapshot, resolve_project_trust_provenance,
};
use std::{collections::BTreeMap, path::PathBuf};

use super::config_apply::PreparedPromptConfigInputs;

/// Filesystem-qualified reconciliation inputs for the exact observed trust image.
#[derive(Debug, Clone, Default)]
pub(super) struct PreparedProjectTrustReconciliation {
    pub(super) layer_trust: BTreeMap<PathBuf, bool>,
    pub(super) revoked_roots: Vec<PathBuf>,
}

/// A trust lookup may canonicalize paths. Deferred callers compute this on
/// their worker; cleanup is not authorized until the actor adopts the image.
pub(super) fn revoked_project_trust_roots(
    previous: Option<&ProjectTrustStore>,
    next: &ProjectTrustStore,
) -> Vec<PathBuf> {
    previous
        .into_iter()
        .flat_map(ProjectTrustStore::records)
        .filter(|record| record.state == TrustDecision::Trusted)
        .filter(|record| {
            next.get(&record.project_root)
                .is_none_or(|current| current.state != TrustDecision::Trusted)
        })
        .map(|record| record.project_root.clone())
        .collect()
}

/// Reads one persisted trust image without access to live runtime state.
pub(super) fn observe_project_trust(path: Option<&Path>) -> Result<Option<ProjectTrustSnapshot>> {
    path.map(|path| {
        ProjectTrustStore::load_snapshot_from_file(path).map_err(|error| {
            MezError::invalid_state(format!(
                "failed to reload project trust database {}: {error}",
                path.display()
            ))
        })
    })
    .transpose()
}

impl RuntimeSessionService {
    /// Reloads the configured trust database when its exact content changed.
    ///
    /// Returns `true` only for a semantic trust change. Byte-only rewrites
    /// update the retained revision without invalidating runtime caches.
    pub(crate) fn refresh_project_trust_store_from_disk_if_changed(&mut self) -> Result<bool> {
        let observation = observe_project_trust(self.integration.project_trust_database_path());
        self.apply_observed_project_trust(observation, None, None)
    }

    /// Applies an observation from the current trust owner without reading the
    /// database again. Deferred callers must first fence the original owner.
    pub(super) fn apply_observed_project_trust(
        &mut self,
        observation: Result<Option<ProjectTrustSnapshot>>,
        prepared: Option<PreparedProjectTrustReconciliation>,
        inputs: Option<&PreparedPromptConfigInputs>,
    ) -> Result<bool> {
        let snapshot = match observation {
            Ok(Some(snapshot)) => snapshot,
            Ok(None) => {
                self.retry_pending_project_trust_config(inputs)?;
                return Ok(false);
            }
            Err(error) => {
                self.fail_closed_project_trust_refresh(inputs);
                return Err(error);
            }
        };
        if self.integration.project_trust_revision() == Some(&snapshot.revision) {
            self.retry_pending_project_trust_config(inputs)?;
            return Ok(false);
        }
        let changed_layers =
            self.reconcile_project_trust_snapshot_with_observation(snapshot, prepared)?;
        self.finish_project_trust_refresh(changed_layers, "external_project_trust_refresh", inputs)
    }

    fn finish_project_trust_refresh(
        &mut self,
        changed_layers: Option<Vec<String>>,
        event_source: &str,
        inputs: Option<&PreparedPromptConfigInputs>,
    ) -> Result<bool> {
        self.retry_pending_project_trust_config(inputs)?;
        let Some(changed_layers) = changed_layers else {
            return Ok(false);
        };
        self.append_primary_lifecycle_event(
            EventKind::ConfigChanged,
            format!(
                r#"{{"source":"{}","changed_layers":{}}}"#,
                json_escape(event_source),
                changed_layers.len()
            ),
        )?;
        Ok(true)
    }

    /// Reconcile the effective policy before a trust-sensitive caller can
    /// proceed. A successful trust read alone does not settle the config apply.
    fn retry_pending_project_trust_config(
        &mut self,
        inputs: Option<&PreparedPromptConfigInputs>,
    ) -> Result<()> {
        if self.integration.project_trust_config_apply_pending {
            // Even at the same persisted revision, retry can change live
            // policy. Fence receipts prepared against the partially applied
            // image before attempting any runtime mutation.
            self.session.advance_config_generation();
            self.apply_project_trust_config_with_inputs(inputs)?;
        }
        Ok(())
    }

    pub(crate) fn apply_project_trust_config(&mut self) -> Result<super::RuntimeConfigApplyReport> {
        self.apply_project_trust_config_with_inputs(None)
    }

    fn apply_project_trust_config_with_inputs(
        &mut self,
        inputs: Option<&PreparedPromptConfigInputs>,
    ) -> Result<super::RuntimeConfigApplyReport> {
        let report = self.apply_runtime_config_layers_with_inputs(inputs)?;
        self.integration.project_trust_config_apply_pending = false;
        self.release_ready_agent_work_after_config_apply();
        Ok(report)
    }

    /// Replaces live trust from one persisted snapshot and invalidates every
    /// authority artifact derived from the prior semantic state.
    pub(crate) fn reconcile_project_trust_snapshot(
        &mut self,
        snapshot: ProjectTrustSnapshot,
    ) -> Result<Option<Vec<String>>> {
        self.reconcile_project_trust_snapshot_with_observation(snapshot, None)
    }

    fn reconcile_project_trust_snapshot_with_observation(
        &mut self,
        snapshot: ProjectTrustSnapshot,
        prepared: Option<PreparedProjectTrustReconciliation>,
    ) -> Result<Option<Vec<String>>> {
        let semantic_change = self
            .integration
            .project_trust_store()
            .is_none_or(|store| store != &snapshot.store);
        if !semantic_change {
            self.integration
                .set_project_trust_revision(Some(snapshot.revision));
            return Ok(None);
        }

        let (layer_trust, revoked_roots) = match prepared {
            Some(prepared) => (Some(prepared.layer_trust), prepared.revoked_roots),
            None => (
                None,
                revoked_project_trust_roots(
                    self.integration.project_trust_store(),
                    &snapshot.store,
                ),
            ),
        };

        let deferred = layer_trust.is_some();
        let revision = snapshot.revision;
        self.integration
            .set_project_trust_store(Some(snapshot.store));
        self.integration
            .set_project_trust_revision(Some(revision.clone()));
        self.integration.clear_project_trust_root_announcements();
        let changed_layers = match layer_trust {
            Some(trust) => {
                self.apply_project_overlay_trust(|path| trust.get(path).copied().unwrap_or(false))
            }
            None => self.reconcile_project_overlay_trust(),
        };
        self.session.advance_config_generation();

        if !revoked_roots.is_empty()
            && let Some(config_root) = self.integration.config_root()
        {
            if deferred {
                if let Some(database_path) = self.integration.project_trust_database_path() {
                    let work = crate::runtime::transitions::RuntimeRevokedHomeMaintenance::new(
                        config_root.to_path_buf(),
                        database_path.to_path_buf(),
                        revision,
                        revoked_roots,
                        self.integration.prompt_policy_epoch.clone(),
                    );
                    self.persistence.queue_config(
                        crate::runtime::RuntimeSideEffect::MaintainRevokedHomes { work },
                    );
                }
            } else {
                for root in revoked_roots {
                    let _ = crate::security::sandbox::remove_bubblewrap_managed_home(
                        config_root,
                        &root,
                    );
                }
            }
        }
        Ok(Some(changed_layers))
    }

    /// Removes stale authority immediately after a persisted reload failure.
    fn fail_closed_project_trust_refresh(&mut self, inputs: Option<&PreparedPromptConfigInputs>) {
        let had_state = self
            .integration
            .project_trust_store()
            .is_some_and(|store| store.records().next().is_some());
        self.integration
            .set_project_trust_store(Some(ProjectTrustStore::default()));
        self.integration.set_project_trust_revision(None);
        self.integration.clear_project_trust_root_announcements();
        let changed_layers = self.apply_project_overlay_trust(|_| false);
        if had_state || !changed_layers.is_empty() {
            self.session.advance_config_generation();
            let _ = self.apply_project_trust_config_with_inputs(inputs);
        }
    }

    /// Recomputes every loaded project overlay against the current trust store.
    ///
    /// A layer is trusted only when the deepest stored decision governing the
    /// overlay file's own directory is an explicit trust, so a nested rejection
    /// or revocation cannot leave a nested overlay applied behind a broader
    /// trusted ancestor, even when the nested root has no repository marker of
    /// its own.
    pub(crate) fn reconcile_project_overlay_trust(&mut self) -> Vec<String> {
        let store = self.integration.project_trust_store().cloned();
        self.apply_project_overlay_trust(|path| {
            path.parent().is_some_and(|directory| {
                store.as_ref().is_some_and(|store| {
                    matches!(
                        resolve_project_trust_provenance(store, directory),
                        ProjectTrustProvenance::TrustedRoot(_)
                    )
                })
            })
        })
    }

    fn apply_project_overlay_trust(&mut self, trusted: impl Fn(&Path) -> bool) -> Vec<String> {
        let mut changed = Vec::new();
        for layer in self.integration.config_layers_mut() {
            if layer.scope != ConfigScope::ProjectOverlay {
                continue;
            }
            let Some(path) = layer.path.as_ref() else {
                continue;
            };
            let trusted = trusted(path);
            if layer.trusted != trusted {
                layer.trusted = trusted;
                changed.push(layer.name.clone());
            }
        }
        self.integration.project_trust_config_apply_pending |= !changed.is_empty();
        changed
    }
}
