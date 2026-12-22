//! Live configuration replacement, reload, application, memory, and trust prompts.

use std::borrow::Cow;
use std::io::{ErrorKind, Read};
use std::os::unix::fs::OpenOptionsExt;
use std::sync::Arc;

use super::mcp_helpers::{
    runtime_mcp_enabled_server_count, runtime_mcp_pending_discovery_server_ids,
    runtime_mcp_server_has_live_auth_recovery,
};
use super::{
    BTreeMap, BTreeSet, ConfigFormat, ConfigLayer, ConfigScope, EventKind, McpRegistry, MezError,
    ModelProfile, Path, PathBuf, Result, RuntimeConfigApplyReport, RuntimePresentationSettings,
    RuntimeProviderConfig, RuntimeSessionService, RuntimeSideEffect, SnapshotRepository,
    TrustDecision, compose_effective_config, current_unix_seconds, discover_existing_overlays,
    discover_project_root, fs, json_escape, runtime_active_turn_sleep_inhibition_from_config,
    runtime_agent_action_failure_retry_limit_from_config, runtime_agent_auto_sizing_from_config,
    runtime_agent_compaction_raw_retention_percent_from_config,
    runtime_agent_custom_system_prompt_from_config, runtime_agent_enabled_actions_from_config,
    runtime_agent_loop_limit_from_config, runtime_agent_native_shell_timeout_ms_from_config,
    runtime_agent_peer_message_loop_limit_from_config,
    runtime_agent_personality_profiles_from_config, runtime_agent_root_routing_policy_from_config,
    runtime_agent_routing_from_config, runtime_agent_session_title_policy_from_config,
    runtime_agent_turn_timeout_ms_from_config, runtime_always_exposed_mcp_servers_from_config,
    runtime_audit_config_present, runtime_audit_log_from_config,
    runtime_configured_permissions_from_config, runtime_default_agent_personality_from_config,
    runtime_default_models_for_provider, runtime_effective_config_value,
    runtime_history_limit_from_config, runtime_history_rotate_lines_from_config,
    runtime_hook_definitions_from_config, runtime_host_clipboard_from_config,
    runtime_max_concurrent_agents_from_config, runtime_max_queued_agent_bytes_from_config,
    runtime_max_queued_agent_turns_from_config, runtime_max_root_subagents_from_config,
    runtime_max_subagent_depth_from_config, runtime_max_subagent_panes_per_window_from_config,
    runtime_max_subagents_per_subagent_from_config, runtime_mcp_registry_from_config,
    runtime_preset_registry_from_config, runtime_provider_auth_refresh_leeway_seconds_from_config,
    runtime_provider_error_retry_policy_from_config, runtime_provider_registry_from_config,
    runtime_saved_session_retention_policy_from_config, runtime_shell_mode_from_config,
    runtime_subagent_profiles_from_config, runtime_subagent_wait_policy_from_config,
    runtime_terminal_emoji_width_from_config,
    runtime_terminal_shell_output_preview_lines_from_config, runtime_terminal_term_from_config,
};
use crate::runtime::config::{
    AuditOptionField, HookConfigStage, McpTransportFailure, PaneSpawnPolicy,
    instruction_context_max_bytes_from_config, prepare_overlay_config_views,
    runtime_pane_spawn_directory_policy_from_config, runtime_pane_spawn_view_policy_from_config,
    runtime_subagent_name_mode_from_config, runtime_validate_audit_options,
    runtime_validate_mcp_transport,
};
use crate::runtime::{
    RuntimeAgentPersonalityProfile, RuntimeConfigAffectedSubsystems, RuntimePreparedConfigReload,
};
use crate::security::project::{ProjectTrustProvenance, resolve_project_trust_provenance};
use mez_agent::ModelProfileDefinition;

fn read_runtime_config_layers_from_disk(previous: &[ConfigLayer]) -> Result<Vec<ConfigLayer>> {
    let mut layers = previous.to_vec();
    for layer in &mut layers {
        if let Some(path) = layer.path.as_ref() {
            layer.format = ConfigFormat::from_path(path)?;
            layer.text = fs::read_to_string(path)?;
        }
    }
    Ok(layers)
}

fn project_overlay_name(count: usize, index: usize) -> String {
    if count == 1 {
        "project".to_string()
    } else {
        format!("project:{}", index + 1)
    }
}

/// Resolve trust from each file's directory, not from the repository root:
/// a more specific rejected or revoked boundary still governs nested files.
fn project_overlay_is_trusted(
    store: Option<&crate::security::project::ProjectTrustStore>,
    path: &Path,
) -> bool {
    path.parent().is_some_and(|directory| {
        store.is_some_and(|store| {
            matches!(
                resolve_project_trust_provenance(store, directory),
                ProjectTrustProvenance::TrustedRoot(_)
            )
        })
    })
}

/// Discovery only describes the path at lookup time. Open without waiting for
/// a pipe peer, then qualify the actual descriptor before reading any bytes.
fn open_project_overlay(path: &Path) -> Result<fs::File> {
    let file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(path)?;
    if !file.metadata()?.is_file() {
        return Err(MezError::conflict(
            "project overlay source is no longer a regular file",
        ));
    }
    Ok(file)
}

fn read_project_overlay_text(path: &Path) -> Result<String> {
    let mut text = String::new();
    open_project_overlay(path)?.read_to_string(&mut text)?;
    Ok(text)
}

/// Compare the open source using constant working space and at most the
/// original byte length plus one.
fn project_overlay_bytes_match(path: &Path, expected: &[u8]) -> Result<bool> {
    let mut file = open_project_overlay(path)?;
    if file.metadata()?.len() != expected.len() as u64 {
        return Ok(false);
    }
    let mut buffer = [0; 8192];
    for chunk in expected.chunks(buffer.len()) {
        let observed = &mut buffer[..chunk.len()];
        match file.read_exact(observed) {
            Ok(()) if observed == chunk => {}
            Ok(()) => return Ok(false),
            Err(error) if error.kind() == ErrorKind::UnexpectedEof => return Ok(false),
            Err(error) => return Err(error.into()),
        }
    }
    Ok(file.take(1).read(&mut buffer[..1])? == 0)
}

/// The effective input that failed, separate from its user-facing diagnostic.
enum RuntimeOptionSource<'a> {
    Audit(AuditOptionField),
    Profile(&'a str),
    DefaultProfile,
    MissingProfile(String),
    Hook(&'a str, HookConfigStage),
    McpTransport(&'a str, McpTransportFailure),
}

impl RuntimeOptionSource<'_> {
    fn is_inherited(&self, candidate: &serde_json::Value, shared: &serde_json::Value) -> bool {
        let default_path = "/agents/default_personality";
        let profile = |root: &'_ serde_json::Value, id: &str| {
            root.get("personalities")
                .and_then(|profiles| profiles.get(id))
                .cloned()
        };
        match self {
            Self::Audit(field) => field.is_inherited(candidate, shared),
            Self::Profile(id) => profile(candidate, id) == profile(shared, id),
            Self::Hook(id, stage) => stage.is_inherited(id, candidate, shared),
            Self::McpTransport(id, failure) => failure.is_inherited(id, candidate, shared),
            Self::DefaultProfile => candidate.pointer(default_path) == shared.pointer(default_path),
            Self::MissingProfile(id) => {
                candidate.pointer(default_path) == shared.pointer(default_path)
                    && profile(shared, id).is_none()
            }
        }
    }
}

type RuntimeOptionResult<'a, T> = std::result::Result<T, (RuntimeOptionSource<'a>, Box<MezError>)>;

/// Resolve the default against the complete merged profile set, not against
/// any individual layer, which may legitimately reference another layer.
fn runtime_agent_personalities(
    structured: &serde_json::Value,
) -> RuntimeOptionResult<
    '_,
    (
        BTreeMap<String, RuntimeAgentPersonalityProfile>,
        Option<String>,
    ),
> {
    let profiles = runtime_agent_personality_profiles_from_config(structured)
        .map_err(|(id, error)| (RuntimeOptionSource::Profile(id), error))?;
    let default = runtime_default_agent_personality_from_config(structured)
        .map_err(|error| (RuntimeOptionSource::DefaultProfile, Box::new(error)))?;
    if let Some(id) = default.as_ref()
        && !profiles.contains_key(id)
    {
        return Err((
            RuntimeOptionSource::MissingProfile(id.clone()),
            Box::new(MezError::config(format!(
                "agents.default_personality `{id}` is not defined in personalities"
            ))),
        ));
    }
    Ok((profiles, default))
}

/// Check runtime constraints not enforced by layer validation. No live state
/// or writer is touched, so a candidate failure here needs no rollback.
fn validate_project_runtime_options(structured: &serde_json::Value) -> RuntimeOptionResult<'_, ()> {
    runtime_validate_audit_options(structured)
        .map_err(|(field, error)| (RuntimeOptionSource::Audit(field), Box::new(error)))?;
    runtime_agent_personalities(structured)?;
    runtime_hook_definitions_from_config(structured)
        .map_err(|(id, (stage, error))| (RuntimeOptionSource::Hook(id, stage), error))?;
    runtime_validate_mcp_transport(structured)
        .map_err(|(id, failure, error)| (RuntimeOptionSource::McpTransport(id, failure), error))?;
    Ok(())
}

/// Outcome of checking the overlay for one admission. A local preparation
/// refusal cannot publish policy; shared trust and install failures are errors.
pub(in crate::runtime) enum ProjectOverlayRefresh {
    Ready(usize),
    Refused(MezError),
}

/// Local disposition of one deferred prompt. Outer errors are failures of
/// shared policy reconciliation or installation, not retryable prompt holds.
pub(in crate::runtime) enum PromptOverlayAdoption {
    Ready(Vec<PathBuf>, Option<PathBuf>),
    Refused(MezError),
}

/// Immutable inputs for an interactive prompt's overlay parse. Reading and
/// validating these inputs does not authorize any prompt or config change.
#[derive(Debug, Clone)]
pub(crate) struct RuntimePromptOverlayWork {
    generation: u64,
    cwd: Option<PathBuf>,
    installed: Arc<Vec<ConfigLayer>>,
    trust: Option<crate::security::project::ProjectTrustStore>,
    trust_path: Option<PathBuf>,
    trust_apply_pending: bool,
    auth_store: Option<Arc<crate::security::auth::AuthStore>>,
    outgoing_catalogs: PromptOutgoingCatalogSource,
}

/// A worker result whose source must be checked again before submit hooks run.
pub(crate) struct RuntimePreparedPromptOverlay {
    source: RuntimePromptOverlayWork,
    prepared: Result<Option<PreparedProjectOverlay>>,
    resolved_sources: Vec<PathBuf>,
    pending_trust: BTreeMap<PathBuf, Vec<PathBuf>>,
    observation: Option<RuntimePromptHistoryPolicyObservation>,
    outgoing_catalogs: Result<PromptOutgoingCatalogObservation>,
}

/// Immutable policy input for the history worker's final source observation.
pub(crate) struct RuntimePromptHistoryPolicyWork {
    overlay: RuntimePromptOverlayWork,
    resolved_sources: Option<Vec<PathBuf>>,
}

/// An observation, not a transfer of actor-owned policy or prompt authority.
#[derive(Debug, Clone)]
pub(crate) struct RuntimePromptHistoryPolicyObservation {
    source: RuntimePromptOverlayWork,
    trust: Result<Option<crate::security::project::ProjectTrustSnapshot>>,
    reconciliation: super::trust_refresh::PreparedProjectTrustReconciliation,
    overlays: Result<()>,
    installed_inputs: PreparedPromptConfigInputs,
}

/// External inputs needed when reapplying or restoring the installed layers.
#[derive(Debug, Clone, Default)]
pub(super) struct PreparedPromptConfigInputs {
    authenticated_providers: Vec<String>,
    pending_trust: BTreeMap<PathBuf, Vec<PathBuf>>,
    trust_reapply_catalogs: Option<(
        PromptOutgoingCatalogSource,
        Result<PromptOutgoingCatalogObservation>,
    )>,
}

impl RuntimePromptHistoryPolicyObservation {
    pub(in crate::runtime) fn captured_generation(&self) -> u64 {
        self.source.generation
    }

    fn observe(
        source: RuntimePromptOverlayWork,
        layers: &[ConfigLayer],
        resolved_sources: Option<&[PathBuf]>,
        install_candidate: bool,
        mismatch: &'static str,
    ) -> Self {
        // A candidate install may need to restore the prior runtime image.
        // Read its external inputs before the final observations on any path
        // that can admit the prompt. Trust reconciliation below needs extra
        // reads only on paths that already refuse the original submission.
        let candidate_inputs = install_candidate.then(|| PreparedPromptConfigInputs {
            authenticated_providers: read_authenticated_provider_ids(source.auth_store.as_deref()),
            pending_trust: collect_pending_overlay_trust(&source.installed, source.trust.as_ref()),
            trust_reapply_catalogs: None,
        });
        let trust = super::trust_refresh::observe_project_trust(source.trust_path.as_deref());
        let may_reapply_trust = source.trust_apply_pending
            || match &trust {
                Ok(Some(snapshot)) => Some(&snapshot.store) != source.trust.as_ref(),
                Ok(None) => false,
                Err(_) => true,
            };
        // Reconcile only the captured installed image, not an unpublished candidate.
        let reconciliation = match &trust {
            Ok(Some(snapshot)) if Some(&snapshot.store) != source.trust.as_ref() => {
                super::trust_refresh::PreparedProjectTrustReconciliation {
                    layer_trust: source
                        .installed
                        .iter()
                        .filter(|layer| layer.scope == ConfigScope::ProjectOverlay)
                        .filter_map(|layer| layer.path.as_ref())
                        .map(|path| {
                            (
                                path.clone(),
                                project_overlay_is_trusted(Some(&snapshot.store), path),
                            )
                        })
                        .collect(),
                    revoked_roots: super::trust_refresh::revoked_project_trust_roots(
                        source.trust.as_ref(),
                        &snapshot.store,
                    ),
                }
            }
            _ => Default::default(),
        };
        let installed_inputs = if may_reapply_trust {
            let observed_trust = match &trust {
                Ok(Some(snapshot)) => Some(&snapshot.store),
                Ok(None) => source.trust.as_ref(),
                Err(_) => None,
            };
            let semantic_change = observed_trust != source.trust.as_ref();
            let layer_trusted = |layer: &ConfigLayer| match &layer.path {
                // Reconciliation doesn't rewrite synthetic, pathless layers.
                None => layer.trusted,
                Some(_) if trust.is_err() => false,
                Some(path) if semantic_change => reconciliation
                    .layer_trust
                    .get(path)
                    .copied()
                    .unwrap_or(false),
                Some(_) => layer.trusted,
            };
            let pending_trust = collect_pending_overlay_trust_with(
                &source.installed,
                observed_trust,
                layer_trusted,
            );
            let trust_reapply_catalogs = may_reapply_trust.then(|| {
                let catalogs = &source.outgoing_catalogs;
                let mut layers = source.installed.as_ref().clone();
                for layer in &mut layers {
                    if layer.scope == ConfigScope::ProjectOverlay {
                        layer.trusted = layer_trusted(layer);
                    }
                }
                (
                    catalogs.clone(),
                    catalogs.observe_required(&layers, observed_trust),
                )
            });
            PreparedPromptConfigInputs {
                authenticated_providers: read_authenticated_provider_ids(
                    source.auth_store.as_deref(),
                ),
                pending_trust,
                trust_reapply_catalogs,
            }
        } else {
            candidate_inputs.unwrap_or_default()
        };
        let overlays = (|| {
            if let (Some(cwd), Ok(observed)) = (source.cwd.as_deref(), &trust)
                && !RuntimeSessionService::prompt_overlay_sources_match(
                    cwd,
                    layers,
                    resolved_sources,
                    observed
                        .as_ref()
                        .map(|snapshot| &snapshot.store)
                        .or(source.trust.as_ref()),
                )?
            {
                return Err(MezError::conflict(mismatch));
            }
            Ok(())
        })();
        Self {
            source,
            trust,
            reconciliation,
            overlays,
            installed_inputs,
        }
    }

    /// A policy change may be reconciled, but cannot admit the original prompt.
    pub(crate) fn admits_prompt(&self) -> bool {
        !self.source.trust_apply_pending
            && self.overlays.is_ok()
            && self.trust.as_ref().is_ok_and(|snapshot| {
                snapshot
                    .as_ref()
                    .is_none_or(|snapshot| Some(&snapshot.store) == self.source.trust.as_ref())
            })
    }
}

impl RuntimePromptHistoryPolicyWork {
    /// Rechecks disk policy after history preparation, without using live state.
    pub(crate) fn observe(self) -> RuntimePromptHistoryPolicyObservation {
        let installed = self.overlay.installed.clone();
        RuntimePromptHistoryPolicyObservation::observe(
            self.overlay,
            &installed,
            self.resolved_sources.as_deref(),
            false,
            "project overlays changed during prompt history preparation",
        )
    }
}

impl RuntimePromptOverlayWork {
    /// Resolves and parses the candidate without access to the runtime actor.
    pub(crate) fn execute(self) -> Result<RuntimePreparedPromptOverlay> {
        let mut resolved_sources = Vec::new();
        let prepared = (|| {
            let prepared = match &self.cwd {
                Some(cwd) => RuntimeSessionService::prepare_project_overlay_with_sources(
                    cwd,
                    &self.installed,
                    self.trust.as_ref(),
                    Some(&mut resolved_sources),
                )?,
                None => None,
            };
            if let Some(config) = &prepared {
                validate_project_runtime_options(&config.structured)
                    .map_err(|(_, error)| *error)?;
            }
            Ok(prepared)
        })();
        Ok(RuntimePreparedPromptOverlay {
            source: self,
            prepared,
            resolved_sources,
            pending_trust: BTreeMap::new(),
            observation: None,
            outgoing_catalogs: Ok(Default::default()),
        })
    }
}

impl RuntimePreparedPromptOverlay {
    /// Parse and fresh policy observation must both permit admission.
    pub(crate) fn admits_prompt(&self) -> bool {
        self.prepared.is_ok()
            && self.outgoing_catalogs.is_ok()
            && self
                .observation
                .as_ref()
                .is_some_and(|observation| observation.admits_prompt())
    }

    /// Reobserves the source after parsing, rather than using the parse as a
    /// freshness check. A conflicting observation can still contract trust.
    pub(crate) fn observe_for_adoption(mut self) -> Self {
        if let Ok(candidate) = &self.prepared {
            let layers = candidate
                .as_ref()
                .map_or(self.source.installed.as_slice(), |config| {
                    config.layers.as_slice()
                });
            self.pending_trust = collect_pending_overlay_trust(layers, self.source.trust.as_ref());
            if !self.source.trust_apply_pending
                && let Some(candidate) = candidate
            {
                self.outgoing_catalogs = self.source.outgoing_catalogs.observe(
                    &candidate.structured,
                    &self.source.installed,
                    self.source.trust.as_ref(),
                );
            }
        }
        // Even a parse or catalog error must carry independent trust evidence.
        let layers = self
            .prepared
            .as_ref()
            .ok()
            .and_then(Option::as_ref)
            .map_or(self.source.installed.as_slice(), |config| {
                config.layers.as_slice()
            });
        self.observation = Some(RuntimePromptHistoryPolicyObservation::observe(
            self.source.clone(),
            layers,
            Some(&self.resolved_sources),
            self.prepared.as_ref().is_ok_and(Option::is_some),
            "project overlays changed during prompt preparation",
        ));
        self
    }
}

/// Provider synthesis needs IDs only, not the authentication records.
fn read_authenticated_provider_ids(
    store: Option<&crate::security::auth::AuthStore>,
) -> Vec<String> {
    store.map_or_else(Vec::new, |store| {
        store
            .read_all_metadata()
            .unwrap_or_default()
            .into_keys()
            .collect()
    })
}

/// A validated layer replacement. Preparing it does not change live policy or
/// authorize installation; the caller must still own the captured inputs.
struct PreparedProjectOverlay {
    layers: Vec<ConfigLayer>,
    effective: crate::config::EffectiveConfig,
    structured: serde_json::Value,
    /// With no selected overlays, refresh reports the number removed instead
    /// of the number of layers processed by configuration application.
    removal_count: Option<usize>,
}

/// One unbound session catalog captured while preparing a configuration change.
///
/// Captures are committed to durable session metadata before live policy moves.
/// If either the checkpoint or later configuration application fails, this
/// record restores both the pane-local and conversation-owned prior values.
#[derive(Debug, Clone)]
struct AgentActionCatalogFreezeRecord {
    pane_id: String,
    conversation_id: String,
    previous_live_catalog: Option<mez_agent::AllowedActionSet>,
    previous_durable_catalog: Option<mez_agent::AllowedActionSet>,
}

/// Owned inputs for reading the previous sidecars without holding the actor.
#[derive(Debug, Clone)]
struct PromptOutgoingCatalogSource {
    store: Option<crate::storage::transcript::AgentTranscriptStore>,
    actions: mez_agent::AllowedActionSet,
    config_root: Option<PathBuf>,
    unbound: Vec<(CatalogOwner, Option<PathBuf>)>,
}

type CatalogOwner = (String, String, [u8; 16]);
type ObservedCatalogs = BTreeMap<CatalogOwner, ObservedCatalog>;

#[derive(Debug, Clone)]
struct ObservedCatalog {
    previous: Option<mez_agent::AllowedActionSet>,
    saved_name: Option<String>,
    skills_available: bool,
    cwd: Option<PathBuf>,
}

#[derive(Debug, Clone, Default)]
enum PromptOutgoingCatalogObservation {
    #[default]
    Unchanged,
    Observed(ObservedCatalogs),
}

impl PromptOutgoingCatalogSource {
    fn observe(
        &self,
        candidate: &serde_json::Value,
        installed: &[ConfigLayer],
        trust: Option<&crate::security::project::ProjectTrustStore>,
    ) -> Result<PromptOutgoingCatalogObservation> {
        if preserves_static_action_catalog(&self.actions, candidate)? {
            return Ok(PromptOutgoingCatalogObservation::Unchanged);
        }
        self.observe_required(installed, trust)
    }

    fn observe_required(
        &self,
        installed: &[ConfigLayer],
        trust: Option<&crate::security::project::ProjectTrustStore>,
    ) -> Result<PromptOutgoingCatalogObservation> {
        use mez_agent::AllowedAction;

        let skill_policy = (self.actions.contains(AllowedAction::RequestSkills)
            && self.actions.contains(AllowedAction::CallSkill))
        .then(|| compose_effective_config(installed))
        .transpose()?
        .as_ref()
        .map(crate::config::skill_discovery_policy)
        .filter(|policy| policy.global != Some(false));
        self.unbound
            .iter()
            .map(|(key, cwd)| {
                let previous = self
                    .store
                    .as_ref()
                    .map(|store| store.conversation_allowed_actions(&key.1))
                    .transpose()?
                    .flatten();
                let saved_name = self
                    .store
                    .as_ref()
                    .map(|store| store.conversation_primary_display_name(&key.1))
                    .transpose()?
                    .flatten();
                let skills_available = skill_policy.as_ref().is_some_and(|policy| {
                    let provenance = trust
                        .zip(cwd.as_deref())
                        .map(|(trust, cwd)| resolve_project_trust_provenance(trust, cwd));
                    let project_root = provenance.as_ref().and_then(|value| value.trusted_root());
                    let catalog = crate::integrations::skills::discover_skill_catalog(
                        self.config_root.as_deref(),
                        project_root,
                    );
                    !policy.project(&catalog).is_empty()
                });
                Ok((
                    key.clone(),
                    ObservedCatalog {
                        previous,
                        saved_name,
                        skills_available,
                        cwd: cwd.clone(),
                    },
                ))
            })
            .collect::<Result<_>>()
            .map(PromptOutgoingCatalogObservation::Observed)
    }
}

/// Complete equality is known from static actions only when neither
/// pane-local sizing nor skill discovery can affect the result.
fn preserves_static_action_catalog(
    outgoing: &mez_agent::AllowedActionSet,
    structured: &serde_json::Value,
) -> Result<bool> {
    use mez_agent::AllowedAction;

    let incoming = runtime_agent_enabled_actions_from_config(structured)?;
    Ok(outgoing == &incoming
        && !outgoing.contains(AllowedAction::SpawnAgent)
        && !(outgoing.contains(AllowedAction::RequestSkills)
            && outgoing.contains(AllowedAction::CallSkill)))
}

impl RuntimeSessionService {
    /// Returns the configuration layers currently applied to the runtime.
    #[cfg(test)]
    pub fn config_layers(&self) -> &[ConfigLayer] {
        self.integration.config_layers()
    }

    /// Runs the set config root operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    pub fn set_config_root(&mut self, root: PathBuf) {
        let _ = crate::integrations::skills::sync_managed_builtin_skills(&root);
        self.integration.set_config_root(Some(root));
        self.advance_agent_prompt_selector_source_epoch();
    }

    /// Sets the snapshot repository used by live terminal snapshot commands.
    pub fn set_snapshot_repository(&mut self, snapshots: SnapshotRepository) {
        self.persistence.set_snapshot_repository(snapshots);
    }

    /// Runs the replace config layers operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    #[cfg(test)]
    pub fn replace_config_layers(
        &mut self,
        layers: Vec<ConfigLayer>,
    ) -> Result<RuntimeConfigApplyReport> {
        let effective = compose_effective_config(&layers)?;
        let structured = runtime_effective_config_value(&layers)?;
        let search = crate::runtime::config::search::prepare(&structured)?;
        self.integration.replace_config_layers(layers);
        let report = self.project_prepared_runtime_config(
            effective,
            structured,
            RuntimeConfigAffectedSubsystems::all(),
        )?;
        self.integration.replace_search_registry(search);
        self.release_ready_agent_work_after_config_apply();
        Ok(report)
    }

    /// Runs the replace config layers async operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    pub async fn replace_config_layers_async(
        &mut self,
        layers: Vec<ConfigLayer>,
    ) -> Result<RuntimeConfigApplyReport> {
        let effective = compose_effective_config(&layers)?;
        let structured = runtime_effective_config_value(&layers)?;
        let search = crate::runtime::config::search::prepare(&structured)?;
        self.integration.replace_config_layers(layers);
        let report = self.project_prepared_runtime_config(
            effective,
            structured,
            RuntimeConfigAffectedSubsystems::all(),
        )?;
        let report = self.initialize_configured_mcp_transports(report).await?;
        self.integration.replace_search_registry(search);
        self.release_ready_agent_work_after_config_apply();
        Ok(report)
    }

    /// Preserves outgoing conversation authority before a separately committed
    /// configuration operation adopts candidate layers. Failure prevents adoption.
    pub(crate) fn preserve_outgoing_agent_action_catalogs(&mut self) -> Result<()> {
        self.freeze_unbound_agent_session_action_catalogs()
            .map(|_| ())
    }

    /// Freezes every runtime-created session that has not yet issued a model request.
    ///
    /// Agent shell storage deliberately has no runtime configuration dependency.
    /// The service therefore owns this boundary: before replacing live configuration,
    /// it supplies the outgoing complete action catalog to each unbound session.
    /// A later provider, child, or loop action can then never capture a broader
    /// post-reload catalog for a conversation that already existed.
    fn freeze_unbound_agent_session_action_catalogs(
        &mut self,
    ) -> Result<Vec<AgentActionCatalogFreezeRecord>> {
        self.freeze_unbound_agent_session_action_catalogs_with_observation(None)
    }

    fn freeze_unbound_agent_session_action_catalogs_with_observation(
        &mut self,
        observed: Option<&ObservedCatalogs>,
    ) -> Result<Vec<AgentActionCatalogFreezeRecord>> {
        let sessions = self
            .agent_shell_store()
            .sessions()
            .filter(|session| session.allowed_actions.is_none())
            .map(|session| {
                (
                    session.pane_id.clone(),
                    session.session_id.clone(),
                    session.native_message_incarnation.snapshot_identity(),
                )
            })
            .collect::<Vec<_>>();
        let store = self.persistence.cloned_transcript_store();
        // Qualify every participant before touching the first live catalog.
        let prepared = sessions
            .into_iter()
            .map(|key| {
                let (previous_durable_catalog, catalog_inputs) = if let Some(observed) = observed {
                    let catalog = observed.get(&key).ok_or_else(|| {
                        MezError::conflict(
                            "unbound action catalog owner changed during preparation",
                        )
                    })?;
                    if self.agent_effective_working_directory(&key.0) != catalog.cwd {
                        return Err(MezError::conflict(
                            "unbound action catalog working directory changed during preparation",
                        ));
                    }
                    (
                        catalog.previous.clone(),
                        Some((catalog.saved_name.clone(), catalog.skills_available)),
                    )
                } else {
                    (
                        store
                            .as_ref()
                            .map(|store| store.conversation_allowed_actions(&key.1))
                            .transpose()?
                            .flatten(),
                        None,
                    )
                };
                let (pane_id, conversation_id, _) = key;
                Ok((
                    AgentActionCatalogFreezeRecord {
                        pane_id,
                        conversation_id,
                        previous_live_catalog: None,
                        previous_durable_catalog,
                    },
                    catalog_inputs,
                ))
            })
            .collect::<Result<Vec<_>>>()?;
        let mut records: Vec<_> = Vec::with_capacity(prepared.len());
        for (record, catalog_inputs) in prepared {
            if let Err(error) = self.capture_agent_session_allowed_actions_with_observation(
                &record.pane_id,
                catalog_inputs,
            ) {
                if observed.is_some() {
                    self.restore_live_agent_action_catalogs(&records)?;
                } else {
                    let _ = self.rollback_unbound_agent_session_action_catalog_freeze(&records);
                }
                return Err(error);
            }
            records.push(record);
        }
        if records.is_empty() {
            return Ok(records);
        }
        if let Err(error) = self.checkpoint_agent_session_metadata() {
            if observed.is_some() {
                // The compound writer rolls back what it actually changed.
                // An earlier observation owns neither an independent write
                // nor a checkpoint whose publication is already uncertain.
                self.restore_live_agent_action_catalogs(&records)?;
            } else {
                let _ = self.rollback_unbound_agent_session_action_catalog_freeze(&records);
            }
            return Err(error);
        }
        Ok(records)
    }

    /// Restores a failed outgoing-catalog checkpoint before the candidate
    /// configuration becomes visible to any future provider request.
    fn rollback_unbound_agent_session_action_catalog_freeze(
        &mut self,
        records: &[AgentActionCatalogFreezeRecord],
    ) -> Result<()> {
        self.restore_live_agent_action_catalogs(records)?;
        if let Some(store) = self.persistence.cloned_transcript_store() {
            for record in records.iter().rev() {
                store.restore_conversation_allowed_actions(
                    &record.conversation_id,
                    record.previous_durable_catalog.clone(),
                )?;
            }
            self.checkpoint_agent_session_metadata()?;
        }
        Ok(())
    }

    /// An adapter checkpoint queued by this apply cannot have been drained
    /// while the actor still owns the transaction. Replace it with the restored
    /// live snapshot rather than touching conversation sidecars on the actor.
    fn rollback_deferred_agent_action_catalog_freeze(
        &mut self,
        records: &[AgentActionCatalogFreezeRecord],
    ) -> Result<()> {
        if records.is_empty() {
            return Ok(());
        }
        if !self.persistence.transcript_uses_adapter() {
            return self.rollback_unbound_agent_session_action_catalog_freeze(records);
        }
        self.restore_live_agent_action_catalogs(records)?;
        self.checkpoint_agent_session_metadata()?;
        Ok(())
    }

    fn restore_live_agent_action_catalogs(
        &mut self,
        records: &[AgentActionCatalogFreezeRecord],
    ) -> Result<()> {
        for record in records.iter().rev() {
            match record.previous_live_catalog.clone() {
                Some(catalog) => self
                    .agent_shell_store_mut()
                    .restore_allowed_actions(&record.pane_id, catalog)?,
                None => self
                    .agent_shell_store_mut()
                    .clear_allowed_actions(&record.pane_id)?,
            };
        }
        Ok(())
    }

    /// Installs startup configuration and hydrates persistent session memory.
    ///
    /// Persistent memory is independent of ordinary live configuration
    /// changes, so only daemon initialization should scan its on-disk store.
    /// Later config mutations apply their affected runtime state without
    /// reloading every durable memory record.
    pub async fn initialize_config_layers_async(
        &mut self,
        layers: Vec<ConfigLayer>,
    ) -> Result<RuntimeConfigApplyReport> {
        let report = self.replace_config_layers_async(layers).await?;
        self.load_persistent_memory_into_session()?;
        Ok(report)
    }

    /// Injects deterministic preparation gates for actor responsiveness tests.
    #[cfg(test)]
    pub(crate) fn set_config_reload_preparation_probe_for_tests(
        &mut self,
        started: std::sync::Arc<tokio::sync::Notify>,
        release: std::sync::Arc<tokio::sync::Notify>,
    ) {
        self.integration
            .set_config_reload_preparation_probe(started, release);
    }

    /// Injects a deterministic deferred-command worker gate for actor tests.
    #[cfg(test)]
    pub(crate) fn set_deferred_agent_command_probe_for_tests(
        &mut self,
        started: std::sync::Arc<tokio::sync::Notify>,
        release: std::sync::Arc<tokio::sync::Notify>,
    ) {
        self.integration
            .set_deferred_agent_command_probe(started, release);
    }

    /// Observes blocking command return separately from its actor completion
    /// reply, so cancellation tests need not guess from banners or elapsed time.
    #[cfg(test)]
    pub(crate) fn set_deferred_agent_command_completion_probe_for_tests(
        &mut self,
        blocking_done: std::sync::Arc<tokio::sync::Notify>,
        settled: std::sync::Arc<tokio::sync::Notify>,
    ) {
        self.integration
            .set_deferred_agent_command_completion_probe(blocking_done, settled);
    }

    /// Injects a deterministic prompt-history worker gate for actor tests.
    #[cfg(test)]
    pub(crate) fn set_prompt_history_preparation_probe_for_tests(
        &mut self,
        started: std::sync::Arc<tokio::sync::Notify>,
        release: std::sync::Arc<tokio::sync::Notify>,
    ) {
        self.integration
            .set_prompt_history_preparation_probe(started, release);
    }

    /// Signals when fork transcript work enters its blocking worker in actor tests.
    #[cfg(test)]
    pub(crate) fn set_fork_history_started_for_tests(
        &mut self,
        started: std::sync::Arc<tokio::sync::Notify>,
    ) {
        self.integration.set_fork_history_started(started);
    }

    /// Injects a deterministic off-actor frame-composition gate for actor tests.
    #[cfg(test)]
    pub(crate) fn set_client_render_composition_probe_for_tests(
        &mut self,
        started: std::sync::Arc<tokio::sync::Notify>,
        release: crate::runtime::RuntimeClientRenderCompositionGate,
    ) {
        self.integration
            .set_client_render_composition_probe(started, release);
    }

    /// Clones the active frame-composition worker gate for actor tests.
    #[cfg(test)]
    pub(crate) fn client_render_composition_probe_for_tests(
        &self,
    ) -> (
        Option<std::sync::Arc<tokio::sync::Notify>>,
        Option<crate::runtime::RuntimeClientRenderCompositionGate>,
    ) {
        self.integration.client_render_composition_probe()
    }

    /// Reads and validates a reload candidate outside serialized actor ownership.
    ///
    /// Path-backed layers use Tokio filesystem work, while composition and the
    /// protocol result are computed before the actor receives the immutable
    /// candidate. Actor settlement therefore performs no configuration file I/O.
    pub(crate) async fn prepare_runtime_config_reload_async(
        request: &crate::control::JsonRpcRequest,
        previous: Vec<ConfigLayer>,
    ) -> Result<RuntimePreparedConfigReload> {
        let mut layers = previous.clone();
        for layer in &mut layers {
            if let Some(path) = layer.path.as_ref() {
                layer.format = ConfigFormat::from_path(path)?;
                layer.text = tokio::fs::read_to_string(path).await?;
            }
        }
        Self::prepare_runtime_config_reload(request, &previous, layers)
    }

    /// Prepares a reload for the synchronous control entry point.
    pub(crate) fn prepare_runtime_config_reload_direct(
        request: &crate::control::JsonRpcRequest,
        previous: &[ConfigLayer],
    ) -> Result<RuntimePreparedConfigReload> {
        let layers = read_runtime_config_layers_from_disk(previous)?;
        Self::prepare_runtime_config_reload(request, previous, layers)
    }

    fn prepare_runtime_config_reload(
        request: &crate::control::JsonRpcRequest,
        previous: &[ConfigLayer],
        layers: Vec<ConfigLayer>,
    ) -> Result<RuntimePreparedConfigReload> {
        let previous_structured = runtime_effective_config_value(previous)?;
        let mut audit_restore_only = true;
        for (layer, next) in previous.iter().zip(&layers) {
            if layer.format != next.format || layer.text != next.text {
                // Check each changed layer, not just the merged projection:
                // an otherwise masked edit could become effective later.
                let comparable = |format, text: &str| {
                    let (validation, document) = crate::config::validate_config_text_with_document(
                        format,
                        text,
                        layer.scope,
                    );
                    if !validation.valid {
                        return None;
                    }
                    let mut value = document?.ok()?;
                    let root = value.as_object_mut()?;
                    if let Some(audit) = root
                        .get_mut("audit")
                        .and_then(serde_json::Value::as_object_mut)
                    {
                        audit.remove("enabled");
                        audit.remove("path");
                        if audit.is_empty() {
                            root.remove("audit");
                        }
                    }
                    Some(value)
                };
                audit_restore_only = layer.scope == ConfigScope::Primary
                    && comparable(layer.format, &layer.text)
                        .zip(comparable(next.format, &next.text))
                        .is_some_and(|(old, new)| old == new);
                if !audit_restore_only {
                    break;
                }
            }
        }
        let effective = compose_effective_config(&layers)?;
        let structured = runtime_effective_config_value(&layers)?;
        let affected = RuntimeConfigAffectedSubsystems::between(&previous_structured, &structured);
        crate::control::validate_config_control_params_schema(request)?;
        let (apply, result) = crate::control::config_reload_decision(
            request.params.as_deref().unwrap_or("{}"),
            &layers,
        )?;
        Ok(RuntimePreparedConfigReload {
            layers,
            affected,
            effective,
            structured,
            apply,
            result,
            audit_restore_only,
        })
    }

    /// Refreshes trusted or pending project overlay layers for a pane cwd.
    ///
    /// The daemon can outlive shell-directory changes, so project `.mezzanine`
    /// overlays cannot be discovered only at startup. This refresh keeps the
    /// active layer list aligned with the pane's current repository before
    /// agent work or explicit skill display relies on project-scoped config.
    ///
    /// # Parameters
    /// - `pane_id`: Pane whose current working directory determines the
    ///   effective project root and overlay files.
    pub(crate) fn refresh_project_config_layers_for_pane(
        &mut self,
        pane_id: &str,
    ) -> Result<usize> {
        match self.refresh_project_config_layers_for_admission(pane_id)? {
            ProjectOverlayRefresh::Ready(count) => Ok(count),
            ProjectOverlayRefresh::Refused(error) => Err(error),
        }
    }

    /// A refused candidate is local to the selected pane and has not changed
    /// its overlay layers. Trust refresh and live application errors may have
    /// shared effects and remain outer errors, not recipient dispositions.
    pub(in crate::runtime) fn refresh_project_config_layers_for_admission(
        &mut self,
        pane_id: &str,
    ) -> Result<ProjectOverlayRefresh> {
        self.refresh_project_trust_store_from_disk_if_changed()?;
        let Some(current_dir) = self.agent_effective_working_directory(pane_id) else {
            return Ok(ProjectOverlayRefresh::Ready(0));
        };
        match Self::prepare_project_overlay(
            &current_dir,
            self.integration.config_layers(),
            self.project_trust_store(),
        ) {
            Ok(Some(prepared)) => {
                if let Err((source, error)) = validate_project_runtime_options(&prepared.structured)
                {
                    // Attribute only this failed input. Stripping all overlays
                    // can expose unrelated errors not present in the candidate.
                    let shared_layers = prepared
                        .layers
                        .iter()
                        .filter(|layer| layer.scope != ConfigScope::ProjectOverlay)
                        .cloned()
                        .collect::<Vec<_>>();
                    let shared = runtime_effective_config_value(&shared_layers)?;
                    if source.is_inherited(&prepared.structured, &shared) {
                        return Err(*error);
                    }
                    return Ok(ProjectOverlayRefresh::Refused(*error));
                }
                self.install_prepared_project_overlay(prepared)
                    .map(ProjectOverlayRefresh::Ready)
            }
            Ok(None) => Ok(ProjectOverlayRefresh::Ready(0)),
            Err(error) => Ok(ProjectOverlayRefresh::Refused(error)),
        }
    }

    pub(crate) fn capture_prompt_overlay_work(&self, pane: &str) -> RuntimePromptOverlayWork {
        RuntimePromptOverlayWork {
            generation: self.session.config_generation,
            cwd: self.agent_effective_working_directory(pane),
            installed: self.integration.config_layer_snapshot(),
            trust: self.project_trust_store().cloned(),
            trust_path: self
                .integration
                .project_trust_database_path()
                .map(Path::to_path_buf),
            trust_apply_pending: self.integration.project_trust_config_apply_pending,
            auth_store: self.integration.auth_store_binding().cloned(),
            outgoing_catalogs: PromptOutgoingCatalogSource {
                store: self.persistence.cloned_transcript_store(),
                actions: self.agent_enabled_actions().clone(),
                config_root: self.integration.config_root().map(Path::to_path_buf),
                unbound: self
                    .agent_shell_store()
                    .sessions()
                    .filter(|session| session.allowed_actions.is_none())
                    .map(|session| {
                        (
                            (
                                session.pane_id.clone(),
                                session.session_id.clone(),
                                session.native_message_incarnation.snapshot_identity(),
                            ),
                            self.agent_effective_working_directory(&session.pane_id),
                        )
                    })
                    .collect(),
            },
        }
    }

    /// Captures the installed policy image whose hooks admitted this prompt.
    pub(crate) fn capture_prompt_history_policy_work(
        &self,
        dispatch: &crate::runtime::RuntimeAgentPromptHistoryDispatch,
    ) -> RuntimePromptHistoryPolicyWork {
        RuntimePromptHistoryPolicyWork {
            overlay: self.capture_prompt_overlay_work(&dispatch.pane_id),
            resolved_sources: dispatch.resolved_overlay_sources.clone(),
        }
    }

    /// Captures shared trust inputs, independent of the pane's overlay selection.
    /// The original audit owner is qualified separately before applying the result.
    pub(in crate::runtime) fn capture_retained_trust_policy_work(
        &self,
        pane: &str,
    ) -> RuntimePromptHistoryPolicyWork {
        let mut overlay = self.capture_prompt_overlay_work(pane);
        overlay.cwd = None;
        RuntimePromptHistoryPolicyWork {
            overlay,
            resolved_sources: None,
        }
    }

    /// Applies a worker observation only after the caller checks its original
    /// pane, history and configuration owner. A trust change still reconciles
    /// shared policy but refuses admission under the old hook decision.
    pub(in crate::runtime) fn apply_prompt_history_policy_observation(
        &mut self,
        observation: RuntimePromptHistoryPolicyObservation,
        generation: u64,
    ) -> Result<()> {
        match self.reconcile_prompt_policy_observation(observation, generation)? {
            Some(refusal) => Err(refusal),
            None => Ok(()),
        }
    }

    /// Keeps an original prompt's local refusal distinct from a failure to
    /// reconcile the shared trust policy.
    pub(in crate::runtime) fn reconcile_prompt_policy_observation(
        &mut self,
        observation: RuntimePromptHistoryPolicyObservation,
        generation: u64,
    ) -> Result<Option<MezError>> {
        if observation.source.generation != generation
            || !self.prompt_policy_source_is_current(&observation.source)
        {
            return Ok(Some(MezError::conflict(
                "prompt history policy source changed",
            )));
        }
        self.apply_observed_project_trust(
            observation.trust,
            Some(observation.reconciliation),
            Some(&observation.installed_inputs),
        )?;
        if self.session.config_generation != generation {
            return Ok(Some(MezError::conflict(
                "project trust changed during prompt history preparation",
            )));
        }
        Ok(observation.overlays.err())
    }

    /// The installed layer allocation and trust contents are part of the fence:
    /// initialization and replacement can change these without a prompt epoch.
    fn prompt_policy_source_is_current(&self, source: &RuntimePromptOverlayWork) -> bool {
        self.session.config_generation == source.generation
            && Arc::ptr_eq(&self.integration.config_layer_snapshot(), &source.installed)
            && self.project_trust_store() == source.trust.as_ref()
            && self.integration.project_trust_database_path() == source.trust_path.as_deref()
            && (!self.integration.project_trust_config_apply_pending || source.trust_apply_pending)
            && match (self.integration.auth_store_binding(), &source.auth_store) {
                (Some(live), Some(captured)) => Arc::ptr_eq(live, captured),
                (None, None) => true,
                _ => false,
            }
    }

    /// Qualifies the policy snapshot at issuance without filesystem reads.
    pub(in crate::runtime) fn prompt_overlay_work_is_current(
        &self,
        pane: &str,
        work: &RuntimePromptOverlayWork,
    ) -> bool {
        self.prompt_policy_source_is_current(work)
            && self.agent_effective_working_directory(pane) == work.cwd
    }

    #[cfg(test)]
    pub(crate) fn adopt_prompt_overlay(
        &mut self,
        pane: &str,
        outcome: Result<RuntimePreparedPromptOverlay>,
        admitted: bool,
    ) -> Result<Vec<PathBuf>> {
        match self.adopt_prompt_overlay_for_submission(pane, outcome?, admitted)? {
            PromptOverlayAdoption::Ready(_, Some(root)) => {
                Err(Self::deferred_prompt_trust_error(&root))
            }
            PromptOverlayAdoption::Ready(sources, None) => Ok(sources),
            PromptOverlayAdoption::Refused(error) => Err(error),
        }
    }

    /// Applies the observed policy only while the original live owner is current.
    /// The source observation ends on the worker; it is not a filesystem lease.
    pub(in crate::runtime) fn adopt_prompt_overlay_for_submission(
        &mut self,
        pane: &str,
        mut prepared: RuntimePreparedPromptOverlay,
        admitted: bool,
    ) -> Result<PromptOverlayAdoption> {
        use PromptOverlayAdoption::{Ready, Refused};
        if !self.prompt_overlay_work_is_current(pane, &prepared.source) {
            return Ok(Refused(MezError::conflict(
                "prompt overlay preparation is stale",
            )));
        }
        let observation = prepared.observation.take().ok_or_else(|| {
            MezError::invalid_state("prompt overlay policy observation is missing")
        })?;
        self.apply_observed_project_trust(
            observation.trust,
            Some(observation.reconciliation),
            Some(&observation.installed_inputs),
        )?;
        let candidate = match prepared.prepared {
            Ok(candidate) => candidate,
            Err(error) => return Ok(Refused(error)),
        };
        if self.session.config_generation != prepared.source.generation {
            return Ok(Refused(MezError::conflict(
                "prompt overlay preparation is stale",
            )));
        }
        if let Err(error) = observation.overlays {
            return Ok(Refused(error));
        }
        let outgoing_catalogs = match prepared.outgoing_catalogs {
            Ok(observed) => observed,
            Err(error) => return Ok(Refused(error)),
        };
        if !admitted {
            return Ok(Refused(MezError::conflict(
                "prompt overlay admission was refused",
            )));
        }
        if let Some(config) = candidate {
            if let Err(error) =
                self.qualify_prompt_outgoing_catalog_source(&prepared.source.outgoing_catalogs)
            {
                return Ok(Refused(error));
            }
            self.install_project_overlay_with_pending_trust(
                config,
                Some(&prepared.pending_trust),
                Some(&observation.installed_inputs),
                Some(&outgoing_catalogs),
            )?;
        }
        Ok(Ready(
            prepared.resolved_sources,
            prepared.pending_trust.into_keys().next(),
        ))
    }

    fn qualify_prompt_outgoing_catalog_source(
        &self,
        source: &PromptOutgoingCatalogSource,
    ) -> Result<()> {
        let same_store = match (self.persistence.transcript_store(), &source.store) {
            (Some(live), Some(captured)) => live.shares_handle_identity(captured),
            (None, None) => true,
            _ => false,
        };
        if !same_store
            || self.agent_enabled_actions() != &source.actions
            || self.integration.config_root() != source.config_root.as_deref()
        {
            return Err(MezError::conflict("outgoing action catalog source changed"));
        }
        Ok(())
    }

    /// Compare discovered sources in composition order, ignoring non-project
    /// layers. No candidate text is retained here.
    fn prompt_overlay_sources_match(
        cwd: &Path,
        expected: &[ConfigLayer],
        resolved_sources: Option<&[PathBuf]>,
        trust: Option<&crate::security::project::ProjectTrustStore>,
    ) -> Result<bool> {
        let paths = discover_existing_overlays(&discover_project_root(cwd), cwd)?;
        let overlays = expected
            .iter()
            .filter(|layer| layer.scope == ConfigScope::ProjectOverlay)
            .collect::<Vec<_>>();
        if paths.len() != overlays.len()
            || resolved_sources.is_some_and(|sources| sources.len() != paths.len())
        {
            return Ok(false);
        }
        for (index, (path, layer)) in paths.iter().zip(overlays).enumerate() {
            let source = if let Some(sources) = resolved_sources {
                if path.canonicalize()? != sources[index] {
                    return Ok(false);
                }
                &sources[index]
            } else {
                path
            };
            if layer.path.as_ref() != Some(path)
                || layer.name != project_overlay_name(paths.len(), index)
                || layer.format != ConfigFormat::from_path(path)?
                || layer.trusted != project_overlay_is_trusted(trust, path)
                || !project_overlay_bytes_match(source, layer.text.as_bytes())?
                || (resolved_sources.is_some() && path.canonicalize()? != *source)
            {
                return Ok(false);
            }
        }
        Ok(true)
    }

    fn install_prepared_project_overlay(
        &mut self,
        prepared: PreparedProjectOverlay,
    ) -> Result<usize> {
        self.install_project_overlay_with_pending_trust(prepared, None, None, None)
    }

    fn install_project_overlay_with_pending_trust(
        &mut self,
        prepared: PreparedProjectOverlay,
        pending_trust: Option<&BTreeMap<PathBuf, Vec<PathBuf>>>,
        installed_inputs: Option<&PreparedPromptConfigInputs>,
        outgoing_catalogs: Option<&PromptOutgoingCatalogObservation>,
    ) -> Result<usize> {
        // A refused catalog freeze must not leave candidate layers looking
        // installed: a retry with identical bytes would skip applying them.
        let frozen_catalogs = match outgoing_catalogs {
            Some(PromptOutgoingCatalogObservation::Unchanged) => Vec::new(),
            Some(PromptOutgoingCatalogObservation::Observed(catalogs)) => {
                self.freeze_unbound_agent_session_action_catalogs_with_observation(Some(catalogs))?
            }
            None => self.freeze_unbound_agent_session_action_catalogs()?,
        };
        // Applying a new policy can change live state before returning an
        // error. Fence work captured under the old layers before publication.
        self.session.advance_config_generation();
        let previous = self
            .integration
            .swap_config_layer_snapshot(Arc::new(prepared.layers));
        let report = match self.apply_prepared_runtime_config_unfrozen(
            prepared.effective,
            prepared.structured,
            RuntimeConfigAffectedSubsystems::all(),
            pending_trust,
            installed_inputs.map(|inputs| inputs.authenticated_providers.as_slice()),
        ) {
            Ok(report) => report,
            Err(error) => {
                self.integration.swap_config_layer_snapshot(previous);
                let catalogs = if installed_inputs.is_some() {
                    self.rollback_deferred_agent_action_catalog_freeze(&frozen_catalogs)
                } else {
                    self.rollback_unbound_agent_session_action_catalog_freeze(&frozen_catalogs)
                };
                let runtime = self.restore_runtime_config_layers_with_inputs(installed_inputs);
                catalogs?;
                runtime?;
                return Err(error);
            }
        };
        self.release_ready_agent_work_after_config_apply();
        Ok(prepared
            .removal_count
            .unwrap_or_else(|| report.applied_layers.len() + report.skipped_layers.len()))
    }

    /// Reads and validates project overlays against captured configuration and
    /// trust inputs. Does not access live runtime state or publish anything.
    fn prepare_project_overlay(
        current_dir: &Path,
        installed: &[ConfigLayer],
        trust_store: Option<&crate::security::project::ProjectTrustStore>,
    ) -> Result<Option<PreparedProjectOverlay>> {
        Self::prepare_project_overlay_with_sources(current_dir, installed, trust_store, None)
    }

    fn prepare_project_overlay_with_sources(
        current_dir: &Path,
        installed: &[ConfigLayer],
        trust_store: Option<&crate::security::project::ProjectTrustStore>,
        resolved_sources: Option<&mut Vec<PathBuf>>,
    ) -> Result<Option<PreparedProjectOverlay>> {
        let (layers, removal_count) = Self::read_project_overlay_layers(
            current_dir,
            installed,
            trust_store,
            resolved_sources,
        )?;
        if layers.iter().map(Cow::as_ref).eq(installed) {
            return Ok(None);
        }
        Self::validate_project_overlay_layers(
            installed,
            layers.into_iter().map(Cow::into_owned).collect(),
            removal_count,
        )
    }

    /// Collects the ordered layer image and current trust decisions. This can
    /// be repeated at adoption without parsing the candidate a second time or
    /// copying the installed layers that are not replaced by a disk read.
    fn read_project_overlay_layers<'a>(
        current_dir: &Path,
        installed: &'a [ConfigLayer],
        trust_store: Option<&crate::security::project::ProjectTrustStore>,
        mut resolved_sources: Option<&mut Vec<PathBuf>>,
    ) -> Result<(Vec<Cow<'a, ConfigLayer>>, Option<usize>)> {
        let project_root = discover_project_root(current_dir);
        let overlay_files = discover_existing_overlays(&project_root, current_dir)?;

        // Order the project group root to leaf, between primary configuration
        // and live overrides. Reusing old project positions can put a newly
        // discovered parent after its child; appending after live overrides
        // would silently undo an explicit live setting on the next prompt.
        let mut layers = installed
            .iter()
            .filter(|layer| layer.scope == ConfigScope::Primary)
            .map(Cow::Borrowed)
            .collect::<Vec<_>>();

        let overlay_count = overlay_files.len();
        for (index, overlay_path) in overlay_files.into_iter().enumerate() {
            // Read the exact target recorded for the deferred prompt. The
            // selected name still governs overlay format and trust policy.
            let text = if let Some(sources) = resolved_sources.as_mut() {
                let target = overlay_path.canonicalize()?;
                let text = read_project_overlay_text(&target)?;
                sources.push(target);
                text
            } else {
                read_project_overlay_text(&overlay_path)?
            };
            let refreshed = ConfigLayer {
                name: project_overlay_name(overlay_count, index),
                path: Some(overlay_path.clone()),
                format: ConfigFormat::from_path(&overlay_path)?,
                scope: ConfigScope::ProjectOverlay,
                trusted: project_overlay_is_trusted(trust_store, &overlay_path),
                text,
            };
            layers.push(Cow::Owned(refreshed));
        }

        layers.extend(
            installed
                .iter()
                .filter(|layer| layer.scope == ConfigScope::LiveOverride)
                .map(Cow::Borrowed),
        );
        let removal_count = (overlay_count == 0).then(|| installed.len() - layers.len());
        Ok((layers, removal_count))
    }

    fn validate_project_overlay_layers(
        installed: &[ConfigLayer],
        layers: Vec<ConfigLayer>,
        removal_count: Option<usize>,
    ) -> Result<Option<PreparedProjectOverlay>> {
        if installed == layers {
            return Ok(None);
        }
        // Prepare both views before publishing: the structured view also
        // validates pending-trust overlays that composition skips.
        let (effective, structured) = prepare_overlay_config_views(&layers)?;
        Ok(Some(PreparedProjectOverlay {
            layers,
            effective,
            structured,
            removal_count,
        }))
    }

    /// Runs the reload config layers from disk operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    #[cfg(test)]
    pub fn reload_config_layers_from_disk(&mut self) -> Result<RuntimeConfigApplyReport> {
        let (report, search, agents_changed) = self.project_config_layers_from_disk(true)?;
        if let Some(search) = search {
            self.integration.replace_search_registry(search);
        }
        if agents_changed {
            self.release_ready_agent_work_after_config_apply();
        }
        Ok(report)
    }

    /// Returns the search candidate without publishing it. Only an explicit,
    /// accepted reload can adopt an on-disk search selection.
    pub(crate) fn project_config_layers_from_disk(
        &mut self,
        explicit_reload: bool,
    ) -> Result<(
        RuntimeConfigApplyReport,
        Option<mez_config::search::SearchRegistry>,
        bool,
    )> {
        let previous_structured = runtime_effective_config_value(self.integration.config_layers())?;
        let previous_layers = self.integration.config_layers().to_vec();
        let layers = read_runtime_config_layers_from_disk(&previous_layers)?;
        let effective = compose_effective_config(&layers)?;
        let structured = runtime_effective_config_value(&layers)?;
        let affected = RuntimeConfigAffectedSubsystems::between(&previous_structured, &structured);
        let search = explicit_reload
            .then(|| crate::runtime::config::search::prepare(&structured))
            .transpose()?;
        self.integration.replace_config_layers(layers);
        match self.project_prepared_runtime_config(effective, structured, affected) {
            Ok(report) => Ok((report, search, affected.agents)),
            Err(error) => {
                self.integration.replace_config_layers(previous_layers);
                let _ = self.restore_runtime_config_layers_without_catalog_freeze();
                Err(error)
            }
        }
    }

    /// Runs the reload config layers from disk async operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    #[cfg(test)]
    #[allow(
        dead_code,
        reason = "test-only adapter retained for focused boundary coverage"
    )]
    pub async fn reload_config_layers_from_disk_async(
        &mut self,
    ) -> Result<RuntimeConfigApplyReport> {
        for layer in self.integration.config_layers_mut() {
            let Some(path) = layer.path.as_ref() else {
                continue;
            };
            layer.format = ConfigFormat::from_path(path)?;
            layer.text = fs::read_to_string(path)?;
        }
        self.apply_runtime_config_layers_async().await
    }

    /// Captures live generated model profiles referenced by override state.
    pub(super) fn preserved_model_override_profiles(
        &self,
    ) -> BTreeMap<String, (Option<ModelProfileDefinition>, ModelProfile)> {
        let mut names = BTreeSet::new();
        if let Some(profile) = self
            .integration
            .model_profile_overrides()
            .session_profile
            .as_ref()
        {
            names.insert(profile.clone());
        }
        names.extend(
            self.integration
                .model_profile_overrides()
                .window_profiles
                .values()
                .cloned(),
        );
        names.extend(
            self.integration
                .model_profile_overrides()
                .pane_profiles
                .values()
                .cloned(),
        );
        names.extend(
            self.integration
                .model_profile_overrides()
                .agent_profiles
                .values()
                .cloned(),
        );
        names.extend(
            self.integration
                .model_profile_overrides()
                .subagent_profiles
                .values()
                .cloned(),
        );
        names
            .into_iter()
            .filter_map(|name| {
                self.provider_registry()
                    .profile(&name)
                    .cloned()
                    .map(|profile| {
                        let definition = self
                            .provider_registry()
                            .profile_definitions
                            .get(&name)
                            .cloned();
                        (name, (definition, profile))
                    })
            })
            .collect()
    }

    /// Runs the apply runtime config layers operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    pub fn apply_runtime_config_layers(&mut self) -> Result<RuntimeConfigApplyReport> {
        let report = self.apply_runtime_config_layers_with_inputs(None)?;
        self.release_ready_agent_work_after_config_apply();
        Ok(report)
    }

    pub(super) fn apply_runtime_config_layers_with_inputs(
        &mut self,
        inputs: Option<&PreparedPromptConfigInputs>,
    ) -> Result<RuntimeConfigApplyReport> {
        let effective = compose_effective_config(self.integration.config_layers())?;
        let structured = runtime_effective_config_value(self.integration.config_layers())?;
        self.apply_prepared_runtime_config_with_inputs(
            effective,
            structured,
            RuntimeConfigAffectedSubsystems::all(),
            inputs,
        )
    }

    /// Restores prior runtime configuration after a rejected candidate.
    ///
    /// The rejected candidate has already rolled back its outgoing session
    /// catalog transaction, so replaying the previous runtime state must not
    /// capture a new catalog from that restored configuration.
    pub(crate) fn restore_runtime_config_layers_without_catalog_freeze(
        &mut self,
    ) -> Result<RuntimeConfigApplyReport> {
        self.restore_runtime_config_layers_with_inputs(None)
    }

    fn restore_runtime_config_layers_with_inputs(
        &mut self,
        inputs: Option<&PreparedPromptConfigInputs>,
    ) -> Result<RuntimeConfigApplyReport> {
        let effective = compose_effective_config(self.integration.config_layers())?;
        let structured = runtime_effective_config_value(self.integration.config_layers())?;
        self.apply_prepared_runtime_config_unfrozen(
            effective,
            structured,
            RuntimeConfigAffectedSubsystems::all(),
            inputs.map(|inputs| &inputs.pending_trust),
            inputs.map(|inputs| inputs.authenticated_providers.as_slice()),
        )
    }

    pub(crate) fn apply_prepared_runtime_config(
        &mut self,
        effective: crate::config::EffectiveConfig,
        structured: serde_json::Value,
        affected: RuntimeConfigAffectedSubsystems,
    ) -> Result<RuntimeConfigApplyReport> {
        let report = self.project_prepared_runtime_config(effective, structured, affected)?;
        if affected.agents {
            self.release_ready_agent_work_after_config_apply();
        }
        Ok(report)
    }

    /// Projects runtime configuration while the caller still owns a larger
    /// transaction. Only the caller's commit boundary may release ready work.
    pub(crate) fn project_prepared_runtime_config(
        &mut self,
        effective: crate::config::EffectiveConfig,
        structured: serde_json::Value,
        affected: RuntimeConfigAffectedSubsystems,
    ) -> Result<RuntimeConfigApplyReport> {
        self.apply_prepared_runtime_config_with_inputs(effective, structured, affected, None)
    }

    /// Startup failure settles the affected turn; it does not undo a policy
    /// that has already been installed or authorize replay of its apply.
    pub(crate) fn release_ready_agent_work_after_config_apply(&mut self) {
        if let Err(error) = self.start_ready_agent_turns() {
            let _ = self.append_runtime_diagnostic_event(format!(
                r#"{{"kind":"config_apply_ready_work_failed","error_kind":"{:?}"}}"#,
                error.kind(),
            ));
        }
    }

    fn apply_prepared_runtime_config_with_inputs(
        &mut self,
        effective: crate::config::EffectiveConfig,
        structured: serde_json::Value,
        affected: RuntimeConfigAffectedSubsystems,
        inputs: Option<&PreparedPromptConfigInputs>,
    ) -> Result<RuntimeConfigApplyReport> {
        let frozen_catalogs = if let Some(inputs) = inputs {
            // Trust has already been reconciled. If catalog preparation failed,
            // the live contraction stands and the configuration remains pending.
            let (source, catalogs) = inputs.trust_reapply_catalogs.as_ref().ok_or_else(|| {
                MezError::conflict("deferred trust reapply requires a catalog observation")
            })?;
            self.qualify_prompt_outgoing_catalog_source(source)?;
            match catalogs.as_ref().map_err(Clone::clone)? {
                PromptOutgoingCatalogObservation::Unchanged => Vec::new(),
                PromptOutgoingCatalogObservation::Observed(catalogs) => self
                    .freeze_unbound_agent_session_action_catalogs_with_observation(Some(
                        catalogs,
                    ))?,
            }
        } else {
            self.freeze_unbound_agent_session_action_catalogs()?
        };
        match self.apply_prepared_runtime_config_unfrozen(
            effective,
            structured,
            affected,
            inputs.map(|inputs| &inputs.pending_trust),
            inputs.map(|inputs| inputs.authenticated_providers.as_slice()),
        ) {
            Ok(report) => Ok(report),
            Err(error) => {
                if inputs.is_some() {
                    self.rollback_deferred_agent_action_catalog_freeze(&frozen_catalogs)?;
                } else {
                    self.rollback_unbound_agent_session_action_catalog_freeze(&frozen_catalogs)?;
                }
                Err(error)
            }
        }
    }

    /// Applies parsed configuration after outgoing session catalogs are durable.
    ///
    /// Callers must enter through [`Self::apply_prepared_runtime_config`] so
    /// every live configuration path freezes unbound sessions before the
    /// agent action catalog can change.
    fn apply_prepared_runtime_config_unfrozen(
        &mut self,
        effective: crate::config::EffectiveConfig,
        structured: serde_json::Value,
        affected: RuntimeConfigAffectedSubsystems,
        pending_trust: Option<&BTreeMap<PathBuf, Vec<PathBuf>>>,
        authenticated_providers: Option<&[String]>,
    ) -> Result<RuntimeConfigApplyReport> {
        let mut presentation_invalidation = None;
        let mut saved_session_retention = None;
        let previous_frame_geometry = self.effective_frame_geometry();
        let prepared_presentation = if affected.presentation {
            let settings = RuntimePresentationSettings::from_config(
                &structured,
                &effective,
                self.integration.config_layers(),
            )?;
            let host_clipboard = runtime_host_clipboard_from_config(&structured)?;
            let disable_streaming = self.presentation.effective_agent_streaming_output()
                && !settings.effective_agent_streaming_output();
            if disable_streaming {
                self.discard_all_agent_streaming_say_presentations()?;
            }
            Some((settings, host_clipboard))
        } else {
            None
        };
        if affected.terminal {
            let terminal_history_limit = runtime_history_limit_from_config(&structured)?;
            let terminal_history_rotate_lines =
                runtime_history_rotate_lines_from_config(&structured)?;
            saved_session_retention = Some(runtime_saved_session_retention_policy_from_config(
                &structured,
            )?);
            let terminal_term = runtime_terminal_term_from_config(&structured)?;
            let pane_spawn_policy = PaneSpawnPolicy {
                directory: runtime_pane_spawn_directory_policy_from_config(&structured)?,
                view: runtime_pane_spawn_view_policy_from_config(&structured)?,
            };
            let terminal_emoji_width = runtime_terminal_emoji_width_from_config(&structured)?;
            let terminal_shell_output_preview_lines =
                runtime_terminal_shell_output_preview_lines_from_config(&structured)?;
            self.apply_process_terminal_settings(
                terminal_history_limit,
                terminal_history_rotate_lines,
                terminal_term,
                pane_spawn_policy,
                terminal_emoji_width,
                terminal_shell_output_preview_lines,
            )?;
        }
        if let Some((presentation_settings, host_clipboard)) = prepared_presentation {
            presentation_invalidation = self.presentation.apply_settings(presentation_settings);
            self.refresh_agent_log_frame_settings()?;
            self.set_host_clipboard(host_clipboard);
            if previous_frame_geometry != self.effective_frame_geometry() {
                self.presentation.clear_mouse_resize_drag_state();
                self.presentation.clear_stale_frame_coordinate_state();
                self.sync_tracked_pty_sizes()?;
            }
        }
        if affected.audit {
            let audit_log = if runtime_audit_config_present(&structured) {
                Some(runtime_audit_log_from_config(
                    &structured,
                    self.integration.config_root(),
                )?)
            } else {
                None
            };
            match audit_log {
                Some(Some(audit_log)) => {
                    audit_log.validate_config_destinations(
                        self.integration.config_root(),
                        self.integration
                            .config_layers()
                            .iter()
                            .filter_map(|layer| layer.path.as_deref()),
                    )?;
                    self.set_audit_log(audit_log);
                }
                Some(None) => self.clear_audit_log(),
                None => {}
            }
        }
        if affected.agents {
            let instruction_context_max_bytes =
                instruction_context_max_bytes_from_config(&structured)?;
            let max_concurrent_agents = runtime_max_concurrent_agents_from_config(&structured)?;
            let max_queued_agent_turns = runtime_max_queued_agent_turns_from_config(&structured)?;
            let max_queued_agent_bytes = runtime_max_queued_agent_bytes_from_config(&structured)?;
            let provider_retry_policy =
                runtime_provider_error_retry_policy_from_config(&structured)?;
            let maap_repair_attempt_limit = structured
                .pointer("/agents/maap_repair_attempt_limit")
                .map(crate::config::parse_maap_repair_attempt_limit)
                .transpose()?
                .unwrap_or(mez_agent::DEFAULT_MAAP_REPAIR_ATTEMPT_LIMIT);
            self.configure_subagent_policy(
                runtime_max_subagent_panes_per_window_from_config(&structured)?,
                runtime_max_root_subagents_from_config(&structured)?,
                runtime_max_subagents_per_subagent_from_config(&structured)?,
                runtime_max_subagent_depth_from_config(&structured)?,
                runtime_subagent_wait_policy_from_config(&structured)?,
            );
            self.set_subagent_name_mode(runtime_subagent_name_mode_from_config(&structured)?);
            self.set_active_turn_sleep_inhibition(
                runtime_active_turn_sleep_inhibition_from_config(&structured)?,
            );
            self.set_agent_compaction_mode(
                crate::runtime::config::runtime_agent_compaction_mode_from_config(&structured)?,
            );
            self.set_agent_compaction_raw_retention_percent(
                runtime_agent_compaction_raw_retention_percent_from_config(&structured)?,
            );
            self.set_agent_enabled_actions(runtime_agent_enabled_actions_from_config(&structured)?);
            self.set_agent_default_routing(runtime_agent_routing_from_config(&structured)?);
            self.set_agent_default_shell_mode(runtime_shell_mode_from_config(&structured)?);
            self.set_agent_action_failure_retry_limit(
                runtime_agent_action_failure_retry_limit_from_config(&structured)?,
            );
            self.set_agent_turn_timeout_ms(runtime_agent_turn_timeout_ms_from_config(&structured)?);
            self.set_agent_native_shell_timeout_ms(
                runtime_agent_native_shell_timeout_ms_from_config(&structured)?,
            );
            self.set_agent_loop_limit(runtime_agent_loop_limit_from_config(&structured)?);
            self.set_agent_instruction_context_max_bytes(instruction_context_max_bytes);
            self.set_agent_peer_message_loop_limit(
                runtime_agent_peer_message_loop_limit_from_config(&structured)?,
            );
            self.set_agent_session_title_policy(runtime_agent_session_title_policy_from_config(
                &structured,
            )?);
            self.set_agent_auto_sizing(runtime_agent_auto_sizing_from_config(&structured)?);
            self.set_agent_root_routing_policy(runtime_agent_root_routing_policy_from_config(
                &structured,
            )?);
            self.configure_agent_scheduler_limit(max_concurrent_agents)?;
            self.configure_agent_scheduler_queue_limits(
                max_queued_agent_turns,
                max_queued_agent_bytes,
            )?;
            self.set_agent_maap_repair_attempt_limit(maap_repair_attempt_limit);
            self.configure_provider_retry_policy(provider_retry_policy);
            self.integration
                .replace_subagent_profiles(runtime_subagent_profiles_from_config(&structured)?);
            let (personality_profiles, default_personality) =
                runtime_agent_personalities(&structured).map_err(|(_, error)| *error)?;
            self.integration
                .replace_agent_personality_profiles(personality_profiles);
            self.integration
                .set_default_agent_personality(default_personality);
            self.integration.set_custom_agent_system_prompt(
                runtime_agent_custom_system_prompt_from_config(&structured)?,
            );
            self.integration.replace_always_exposed_mcp_servers(
                runtime_always_exposed_mcp_servers_from_config(&structured)?,
            );
        }
        if affected.permissions {
            let mut configured_permissions =
                runtime_configured_permissions_from_config(&structured)?;
            if let Some(config_root) = self.integration.config_root() {
                configured_permissions
                    .resources
                    .add_managed_catalog_scopes(config_root);
            }
            if let Some(active) = self.integration.live_approval_bypass_override() {
                configured_permissions
                    .authorization
                    .set_approval_bypass(active);
            }
            self.integration
                .replace_configured_permissions(configured_permissions);
            self.presentation
                .pane_status_provider_cache
                .borrow_mut()
                .invalidate_all();
        }
        if affected.providers {
            self.integration.set_provider_auth_refresh_leeway_seconds(
                runtime_provider_auth_refresh_leeway_seconds_from_config(&structured),
            );
            let preserved_model_profiles = self.preserved_model_override_profiles();
            let mut provider_registry = runtime_provider_registry_from_config(&structured)?;
            // Names configuration defines, captured before preserved generated
            // definitions are rebased into the registry below: a rebased generated
            // name is not configuration-owned and must keep its marker.
            let configured_names = provider_registry
                .profiles
                .keys()
                .cloned()
                .collect::<std::collections::BTreeSet<_>>();
            for (name, (definition, profile)) in preserved_model_profiles {
                if provider_registry.provider(&profile.provider).is_some() {
                    if provider_registry.profile(&name).is_some() {
                        continue;
                    }
                    if let Some(definition) = definition {
                        provider_registry.insert_profile_definition(name, definition, None)?;
                    } else {
                        provider_registry.profiles.insert(name, profile);
                    }
                }
            }
            let preset_registry =
                runtime_preset_registry_from_config(&structured, &provider_registry.profiles)?;
            // Synthesize provider entries for authenticated providers not in config.
            {
                let ids = authenticated_providers.map_or_else(
                    || {
                        Cow::Owned(read_authenticated_provider_ids(
                            self.integration.auth_store(),
                        ))
                    },
                    Cow::Borrowed,
                );
                for auth_provider in ids.iter() {
                    if !provider_registry.providers.contains_key(auth_provider)
                        && let Ok(default_models) =
                            runtime_default_models_for_provider(auth_provider)
                    {
                        provider_registry.providers.insert(
                            auth_provider.clone(),
                            RuntimeProviderConfig {
                                provider_id: auth_provider.clone(),
                                kind: auth_provider.clone(),
                                api: None,
                                auth_profile: "default".to_string(),
                                base_url: None,
                                models: default_models
                                    .iter()
                                    .map(|model| {
                                        mez_agent::ProviderModelConfig::named(model.as_str())
                                    })
                                    .collect(),
                                default_model: Some(
                                    default_models.first().cloned().unwrap_or_default(),
                                ),
                                options: BTreeMap::new(),
                                access_support: Default::default(),
                                unknown_model_policy: "conservative".to_string(),
                            },
                        );
                    }
                }
            }
            self.integration
                .replace_provider_registry(provider_registry);
            // A name configuration defines must not keep a runtime-generated marker:
            // the marker asserts this process generated that name, and a marker on a
            // configuration-owned name would suppress the degrade report if the name
            // later leaves configuration.
            self.integration
                .model_profile_overrides_mut()
                .runtime_generated_profiles
                .retain(|name| !configured_names.contains(name));
            *self.integration.preset_registry_mut() = preset_registry;
            self.clear_provider_model_catalog_cache();
        }
        if affected.hooks {
            let hooks = runtime_hook_definitions_from_config(&structured)
                .map_err(|(_, (_, error))| *error)?;
            self.integration.replace_hook_definitions(hooks);
        }
        let mut blacklisted = Vec::new();
        if affected.mcp {
            let mut registry = runtime_mcp_registry_from_config(&structured)?;
            let environment = std::env::vars().collect::<BTreeMap<_, _>>();
            blacklisted = registry
                .blacklist_servers_with_missing_environment(&environment, current_unix_seconds())?;
            self.integration.mcp_transports_mut().clear();
            *self.integration.mcp_registry_mut() = registry;
        }
        let trust_prompts_announced = match pending_trust {
            Some(requests) => self.append_prepared_project_trust_prompt_events(requests)?,
            None => self.append_project_trust_prompt_events_for_pending_layers()?,
        };
        // The worker effect captures a clone with these limits. Do not queue it
        // until the fallible projection steps above have accepted the image.
        if let Some(policy) = saved_session_retention
            && let Some(store) = self.persistence.transcript_store_mut()
        {
            let previous = store.saved_session_retention_policy();
            store.set_saved_session_retention_policy(policy)?;
            let tightened = policy.max_active_sessions < previous.max_active_sessions
                || policy.retention_days < previous.retention_days;
            if tightened && self.persistence.transcript_uses_adapter() {
                self.queue_saved_session_retention_operation(current_unix_seconds(), false)?;
            }
        }
        let max_concurrent_agents = self.agent_scheduler().snapshot().max_concurrent_agents;
        let configured = self.integration.mcp_registry().list_servers().len();
        if let Some(reason) = presentation_invalidation {
            let render_effects = self
                .session
                .clients()
                .iter()
                .filter(|client| client.state == mez_mux::session::ClientState::Attached)
                .map(|client| RuntimeSideEffect::RenderClient {
                    client_id: client.id.clone(),
                    reason,
                })
                .collect::<Vec<_>>();
            self.presentation.defer_render_effects(render_effects);
        }
        Ok(RuntimeConfigApplyReport {
            restart_required: affected.transport,
            applied_layers: effective.applied_layers().to_vec(),
            skipped_layers: effective.skipped_layers().to_vec(),
            terminal_history_limit: self.terminal_history_limit(),
            terminal_history_rotate_lines: self.terminal_history_rotate_lines(),
            terminal_term: self.terminal_term().to_string(),
            window_frames_enabled: self.window_frames_enabled(),
            pane_frames_enabled: self.pane_frames_enabled(),
            max_concurrent_agents,
            permission_policy_applied: affected.permissions,
            mcp_servers_configured: configured,
            mcp_servers_blacklisted: blacklisted,
            providers_configured: self.provider_registry().providers.len(),
            model_profiles_configured: self.provider_registry().profiles.len(),
            default_model_profile: self.provider_registry().default_profile.clone(),
            hooks_configured: self.integration.hook_definitions().len(),
            project_trust_prompts_announced: trust_prompts_announced,
            ui_theme: self.ui_theme().name.clone(),
        })
    }

    /// Runs the apply runtime config layers async operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    #[cfg(test)]
    pub async fn apply_runtime_config_layers_async(&mut self) -> Result<RuntimeConfigApplyReport> {
        let report = self.apply_runtime_config_layers()?;
        self.initialize_configured_mcp_transports(report).await
    }

    async fn initialize_configured_mcp_transports(
        &mut self,
        mut report: RuntimeConfigApplyReport,
    ) -> Result<RuntimeConfigApplyReport> {
        let environment = std::env::vars().collect::<BTreeMap<_, _>>();
        let mut registry = std::mem::take(self.integration.mcp_registry_mut());
        let discovery_blacklisted = self
            .initialize_runtime_mcp_transports_async(
                &mut registry,
                &environment,
                "runtime-config-apply",
                true,
            )
            .await?;
        report.mcp_servers_blacklisted.extend(discovery_blacklisted);
        *self.integration.mcp_registry_mut() = registry;
        Ok(report)
    }

    /// Discovers configured MCP transports that are not already available.
    ///
    /// MCP transports are runtime-owned resources shared across agent turns.
    /// This method is intentionally lazy and preserves existing transports so
    /// an agent prompt or `/list-mcp` does not disconnect working servers.
    pub(crate) async fn ensure_runtime_mcp_transports_discovered_async(
        &mut self,
    ) -> Result<Vec<String>> {
        let environment = std::env::vars().collect::<BTreeMap<_, _>>();
        let mut registry = std::mem::take(self.integration.mcp_registry_mut());
        let blacklisted = self
            .initialize_runtime_mcp_transports_async(
                &mut registry,
                &environment,
                "runtime-mcp-ensure",
                false,
            )
            .await?;
        *self.integration.mcp_registry_mut() = registry;
        let _ = self.persist_registry_update_plan(&self.registry_update_plan());
        Ok(blacklisted)
    }

    /// Initializes configured MCP transports and emits readable lifecycle state.
    ///
    /// The startup path calls this immediately after applying configuration so
    /// configured servers are contacted at session start instead of waiting for
    /// the first agent prompt. Failures still degrade MCP availability for the
    /// session rather than failing session or pane startup.
    ///
    /// # Parameters
    /// - `registry`: In-memory MCP registry being initialized.
    /// - `environment`: Process environment used to resolve server startup plans.
    /// - `source`: Stable source label placed in lifecycle event payloads.
    /// - `emit_empty_completion`: Whether to log a completion summary when
    ///   enabled servers exist but none require startup.
    pub(super) async fn initialize_runtime_mcp_transports_async(
        &mut self,
        registry: &mut McpRegistry,
        environment: &BTreeMap<String, String>,
        source: &str,
        emit_empty_completion: bool,
    ) -> Result<Vec<String>> {
        if emit_empty_completion {
            self.append_runtime_mcp_prechecked_status_events(registry, source)?;
        }
        let pending_server_ids = runtime_mcp_pending_discovery_server_ids(registry, |server| {
            runtime_mcp_server_has_live_auth_recovery(server, self.integration.auth_store())
        });
        if pending_server_ids.is_empty() {
            if emit_empty_completion && runtime_mcp_enabled_server_count(registry) > 0 {
                self.append_runtime_mcp_initialization_completed_event(registry, source, 0)?;
            }
            return Ok(Vec::new());
        }

        self.append_runtime_mcp_initialization_started_event(source, pending_server_ids.len())?;
        let blacklisted = self
            .discover_runtime_mcp_transports_async(registry, environment)
            .await?;
        self.append_runtime_mcp_initialization_completed_event(
            registry,
            source,
            pending_server_ids.len(),
        )?;
        Ok(blacklisted)
    }

    /// Loads global and project-scoped persistent memory records into the
    /// session memory store so agents can benefit from user-stored context
    /// loaded through the CLI.
    pub(crate) fn load_persistent_memory_into_session(&mut self) -> Result<()> {
        let Some(config_root) = self.integration.config_root() else {
            return Ok(());
        };
        let store = crate::storage::memory::PersistentMemoryStore::under_config_root(config_root);
        let Ok(records) = store.list() else {
            return Ok(());
        };
        for record in &records {
            match &record.scope {
                mez_agent::memory::MemoryScope::Global
                | mez_agent::memory::MemoryScope::Project { .. }
                    if record.validate_for_session().is_ok() =>
                {
                    let _ = self.integration.session_memory_mut().upsert(record.clone());
                }
                _ => {}
            }
        }
        Ok(())
    }

    /// Persists global and project-scoped session memory records to the
    /// persistent store so they survive beyond this session.
    pub(crate) fn persist_session_memory_to_disk(&mut self) {
        let Some(config_root) = self.integration.config_root() else {
            return;
        };
        let store = crate::storage::memory::PersistentMemoryStore::under_config_root(config_root);
        for record in self.integration.session_memory().export() {
            match &record.scope {
                mez_agent::memory::MemoryScope::Global
                | mez_agent::memory::MemoryScope::Project { .. }
                    if record.validate_for_persistence().is_ok() =>
                {
                    let _ = store.upsert(record);
                }
                _ => {}
            }
        }
    }

    /// Runs the append project trust prompt events for pending layers operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    pub(crate) fn append_project_trust_prompt_events_for_pending_layers(
        &mut self,
    ) -> Result<usize> {
        let requests = collect_pending_overlay_trust(
            self.integration.config_layers(),
            self.project_trust_store(),
        );
        self.append_prepared_project_trust_prompt_events(&requests)
    }

    fn append_prepared_project_trust_prompt_events(
        &mut self,
        overlays_by_root: &BTreeMap<PathBuf, Vec<PathBuf>>,
    ) -> Result<usize> {
        let mut announced = 0usize;
        for (root, overlays) in overlays_by_root {
            if overlays.is_empty() {
                continue;
            }
            if !self
                .integration
                .mark_project_trust_root_announced(root.clone())
            {
                continue;
            }
            let overlay_json = overlays
                .iter()
                .map(|path| format!(r#""{}""#, json_escape(&path.to_string_lossy())))
                .collect::<Vec<_>>()
                .join(",");
            self.append_primary_lifecycle_event(
                EventKind::ConfigChanged,
                format!(
                    r#"{{"project_root":"{}","state":"pending","blocks_until_primary_decision":true,"overlay_files":[{}],"prompt":"project trust decision required","approve_method":"project/trust/decide","reject_method":"project/trust/decide","trust_command":"/sandbox trust {}"}}"#,
                    json_escape(&root.to_string_lossy()),
                    overlay_json,
                    json_escape(&root.to_string_lossy())
                ),
            )?;
            announced = announced.saturating_add(1);
        }
        Ok(announced)
    }
}

/// Discover pending requests from the exact layer and trust images selected for
/// adoption. A synthetic pathless layer still blocks hooks, but has no file to announce.
fn collect_pending_overlay_trust(
    layers: &[ConfigLayer],
    trust: Option<&crate::security::project::ProjectTrustStore>,
) -> BTreeMap<PathBuf, Vec<PathBuf>> {
    collect_pending_overlay_trust_with(layers, trust, |layer| layer.trusted)
}

fn collect_pending_overlay_trust_with(
    layers: &[ConfigLayer],
    trust: Option<&crate::security::project::ProjectTrustStore>,
    is_trusted: impl Fn(&ConfigLayer) -> bool,
) -> BTreeMap<PathBuf, Vec<PathBuf>> {
    let mut requests = BTreeMap::<PathBuf, Vec<PathBuf>>::new();
    for layer in layers {
        if layer.scope != ConfigScope::ProjectOverlay || is_trusted(layer) {
            continue;
        }
        let root = layer.path.as_deref().map_or_else(
            || PathBuf::from("."),
            |path| discover_project_root(path.parent().unwrap_or(path)),
        );
        if trust
            .and_then(|store| store.get(&root))
            .is_none_or(|record| record.state == TrustDecision::Pending)
        {
            let files = requests.entry(root).or_default();
            files.extend(layer.path.iter().cloned());
        }
    }
    requests
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TestDirectory(PathBuf);
    impl Drop for TestDirectory {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn prompt_overlay_apply_failure_replaces_unpublished_catalog_checkpoint() {
        let mut service = crate::test_support::runtime::RuntimeServiceFixture::new().build();
        let primary = ConfigLayer {
            name: "primary".into(),
            path: None,
            format: ConfigFormat::Toml,
            scope: ConfigScope::Primary,
            trusted: true,
            text:
                "[history]\nlines = 9\n[agents]\nenabled_actions = [\"say\", \"shell_command\"]\n"
                    .into(),
        };
        service
            .replace_config_layers(vec![primary.clone()])
            .unwrap();
        let initial_actions = service.agent_enabled_actions().clone();
        let path =
            std::env::temp_dir().join(format!("mez-catalog-{:032x}", rand::random::<u128>()));
        fs::create_dir(&path).unwrap();
        let root = TestDirectory(path);
        let store = crate::storage::transcript::AgentTranscriptStore::new(root.0.join("sessions"));
        service.set_agent_transcript_store(store.clone());
        service.persistence.enable_transcript_adapter();
        service
            .agent_shell_store_mut()
            .enter_or_resume("%1")
            .unwrap();
        let session = service.agent_shell_store().get("%1").unwrap();
        let conversation = session.session_id.clone();
        let owner = (
            session.pane_id.clone(),
            conversation.clone(),
            session.native_message_incarnation.snapshot_identity(),
        );
        let catalogs = PromptOutgoingCatalogObservation::Observed(BTreeMap::from([(
            owner,
            ObservedCatalog {
                previous: None,
                saved_name: None,
                skills_available: false,
                cwd: service.agent_effective_working_directory("%1"),
            },
        )]));
        let independent = mez_agent::AllowedActionSet::say_only();
        store
            .save_conversation_allowed_actions(&conversation, Some(independent.clone()))
            .unwrap();

        // Inject a late apply failure at the private install boundary. Normal
        // preparation catches the missing personality before installation.
        let candidate = ConfigLayer {
            text: "[history]\nlines = 7\n[agents]\nenabled_actions = [\"say\"]\ndefault_personality = \"missing-profile\"\n".into(),
            ..primary.clone()
        };
        let layers = vec![candidate];
        let prepared = PreparedProjectOverlay {
            effective: compose_effective_config(&layers).unwrap(),
            structured: runtime_effective_config_value(&layers).unwrap(),
            layers,
            removal_count: None,
        };
        let error = service
            .install_project_overlay_with_pending_trust(
                prepared,
                Some(&BTreeMap::new()),
                Some(&PreparedPromptConfigInputs::default()),
                Some(&catalogs),
            )
            .unwrap_err();
        assert!(error.message().contains("is not defined"), "{error}");
        assert_eq!(service.config_layers(), &[primary]);
        assert_eq!(service.terminal_history_limit(), 9);
        assert_eq!(service.agent_enabled_actions(), &initial_actions);
        assert!(
            service
                .agent_shell_store()
                .get("%1")
                .unwrap()
                .allowed_actions
                .is_none()
        );

        let effects = service.persistence.take_transcript_effects();
        let [RuntimeSideEffect::PersistAgentSessionMetadata { records, .. }] = effects.as_slice()
        else {
            panic!("expected one corrected checkpoint: {effects:?}");
        };
        assert!(records.iter().any(|record| {
            record.conversation_id == conversation && record.allowed_actions.is_none()
        }));
        assert_eq!(
            store.conversation_allowed_actions(&conversation).unwrap(),
            Some(independent)
        );
    }

    #[test]
    fn prompt_overlay_source_comparison_checks_the_complete_file() {
        let path = std::env::temp_dir().join(format!(
            "mez-prompt-overlay-comparison-{:032x}",
            rand::random::<u128>()
        ));
        fs::create_dir(&path).unwrap();
        let root = TestDirectory(path);
        let path = root.0.join("overlay.toml");
        let expected = vec![b'#'; 8192 + 17];
        fs::write(&path, &expected).unwrap();
        assert!(project_overlay_bytes_match(&path, &expected).unwrap());

        let mut changed = expected.clone();
        changed[8192] = b' ';
        fs::write(&path, &changed).unwrap();
        assert!(!project_overlay_bytes_match(&path, &expected).unwrap());
        fs::write(&path, &expected[..8192]).unwrap();
        assert!(!project_overlay_bytes_match(&path, &expected).unwrap());
        changed[8192] = b'#';
        changed.push(b'\n');
        fs::write(&path, changed).unwrap();
        assert!(!project_overlay_bytes_match(&path, &expected).unwrap());

        // Discovery may have selected a regular file before its path changed.
        fs::remove_file(&path).unwrap();
        fs::create_dir(&path).unwrap();
        for error in [
            read_project_overlay_text(&path).unwrap_err(),
            project_overlay_bytes_match(&path, &expected).unwrap_err(),
        ] {
            assert!(error.message().contains("no longer a regular file"));
        }
    }

    #[test]
    fn prompt_overlay_capture_shares_immutable_installed_layers() {
        let mut service = crate::test_support::runtime::RuntimeServiceFixture::new().build();
        let text = format!("# {}\n[history]\nlines = 7\n", "fixture".repeat(16_384));
        service.integration.replace_config_layers(vec![ConfigLayer {
            name: "prompt-capture-fixture".into(),
            path: None,
            format: ConfigFormat::Toml,
            scope: ConfigScope::Primary,
            trusted: true,
            text: text.clone(),
        }]);
        let work = service.capture_prompt_overlay_work("%1");
        assert!(std::ptr::eq(
            work.installed.as_slice(),
            service.config_layers()
        ));

        service.integration.config_layers_mut()[0].text = "[history]\nlines = 9\n".into();
        assert_eq!(work.installed[0].text, text);
        assert_eq!(service.config_layers()[0].text, "[history]\nlines = 9\n");
    }
}
