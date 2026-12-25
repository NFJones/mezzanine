//! Concrete product integration state ownership.
//!
//! This component owns live application bindings that join otherwise separate
//! configuration, security, provider, storage, and hook domains. Its state is
//! intentionally private: runtime adapters may borrow focused values through
//! typed operations, but the session coordinator does not expose a second
//! crate-wide field bag.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::config::ConfigLayer;
use crate::error::{MezError, Result};
use crate::host::async_runtime::AsyncRuntimeActorMetrics;
use crate::integrations::hooks::{FocusedShellHookQueue, HookDefinition, HookExecutionResult};
use crate::runtime::config::ConfiguredPermissions;
use crate::runtime::{RuntimeIrohDiagnostics, RuntimeIrohDiagnosticsSnapshot};
use crate::security::auth::AuthStore;
use crate::security::project::{ProjectTrustRevision, ProjectTrustStore};
use crate::security::remote::{RemoteEndpointIdentity, RemoteTrustStore};
use mez_agent::ApprovalPolicy;
use mez_agent::mcp::McpRegistry;
use mez_agent::memory::SessionMemoryStore;
use mez_agent::permissions::{BlockedApprovalQueue, PermissionPolicy, SessionApprovalStore};
use mez_agent::{
    PresetRegistry as RuntimePresetRegistry, ProviderRegistry as RuntimeProviderRegistry,
    SubagentProfile,
};

use super::service_state::{
    PendingFocusedShellHookTransaction, PendingProgramHookContinuation,
    RuntimeAgentPersonalityProfile, RuntimeMcpTransportSet, RuntimeMetricsSnapshot,
    RuntimeModelProfileOverrideStore,
};

mod bindings;
mod credentials;
mod hooks;
mod security;

use bindings::RuntimeBindingsState;
use credentials::RuntimeCredentialState;
use hooks::RuntimeHookState;
use security::{PanePermissionOverride, RuntimeSecurityState};

/// Test-only blocking gate used to hold one immutable client-frame composition.
#[cfg(test)]
pub(crate) type RuntimeClientRenderCompositionGate =
    Arc<(std::sync::Mutex<bool>, std::sync::Condvar)>;

/// Owns concrete application integration bindings for one runtime session.
#[derive(Debug)]
pub(crate) struct RuntimeIntegrationComponent {
    config_layers: Arc<Vec<ConfigLayer>>,
    config_root: Option<PathBuf>,
    search_registry: Option<mez_config::search::SearchRegistry>,
    search_registry_revision: u64,
    remote_endpoint_identity: Option<RemoteEndpointIdentity>,
    remote_trust_store: Option<RemoteTrustStore>,
    remote_endpoint_addr: tokio::sync::watch::Sender<Option<iroh::EndpointAddr>>,
    remote_iroh_diagnostics: Option<RuntimeIrohDiagnostics>,
    /// Session-local invitation creation time; never overrides redemption time.
    #[cfg(test)]
    remote_invitation_now_unix_seconds: Option<u64>,
    /// One-shot dedicated theme settlement fault, isolated to this fixture.
    #[cfg(test)]
    theme_selection_fault: Option<&'static str>,
    #[cfg(test)]
    config_reload_preparation_started: Option<Arc<tokio::sync::Notify>>,
    #[cfg(test)]
    config_reload_preparation_release: Option<Arc<tokio::sync::Notify>>,
    #[cfg(test)]
    deferred_agent_command_started: Option<Arc<tokio::sync::Notify>>,
    #[cfg(test)]
    deferred_agent_command_release: Option<Arc<tokio::sync::Notify>>,
    /// Test receipts distinguish actual blocking work return from actor reply.
    #[cfg(test)]
    deferred_agent_command_completion: Option<(Arc<tokio::sync::Notify>, Arc<tokio::sync::Notify>)>,
    #[cfg(test)]
    prompt_history_preparation_started: Option<Arc<tokio::sync::Notify>>,
    #[cfg(test)]
    prompt_history_preparation_release: Option<Arc<tokio::sync::Notify>>,
    #[cfg(test)]
    fork_history_started: Option<Arc<tokio::sync::Notify>>,
    #[cfg(test)]
    client_render_composition_started: Option<Arc<tokio::sync::Notify>>,
    #[cfg(test)]
    client_render_composition_release: Option<RuntimeClientRenderCompositionGate>,
    async_runtime_metrics: Option<AsyncRuntimeActorMetrics>,
    runtime_metrics: RuntimeMetricsSnapshot,
    security: RuntimeSecurityState,
    bindings: RuntimeBindingsState,
    credentials: RuntimeCredentialState,
    /// Layer trust flags have changed but their effective config hasn't applied.
    pub(crate) project_trust_config_apply_pending: bool,
    pub(crate) prompt_policy_epoch: super::service_state::RuntimePromptWorkerEpoch,
    hooks: RuntimeHookState,
}

#[cfg(test)]
impl super::RuntimeSessionService {
    pub(crate) fn legacy_search_available_for_tests(&self) -> bool {
        self.integration.legacy_search_available()
    }
}

impl RuntimeIntegrationComponent {
    /// Installs only a changed, validated search registry. Compare against the
    /// installed registry, not config layers that may have changed during an
    /// audit-only restoration or a non-search projection. Only startup and a
    /// positively settled explicit reload call this adoption seam.
    pub(in crate::runtime) fn replace_search_registry(
        &mut self,
        registry: mez_config::search::SearchRegistry,
    ) {
        if self.search_registry.as_ref() != Some(&registry) {
            // Equality against the previous registry does not revive an
            // approval after an intervening adoption.
            self.search_registry_revision = self
                .search_registry_revision
                .checked_add(1)
                .expect("search registry revision cannot exhaust within one runtime session");
            self.search_registry = Some(registry);
        }
    }

    /// Returns the installed search revision, not the general config generation.
    #[cfg(test)]
    pub(in crate::runtime) fn search_registry_revision(&self) -> u64 {
        self.search_registry_revision
    }

    /// Snapshot of the only executable search backend and its installed revision.
    pub(in crate::runtime) fn builtin_search_revision(&self) -> Option<u64> {
        self.legacy_search_available()
            .then_some(self.search_registry_revision)
    }

    /// Named profiles require the separate approved execution binding, even
    /// when they declare DuckDuckGo with different limits.
    pub(in crate::runtime) fn legacy_search_available(&self) -> bool {
        self.search_registry.as_ref().is_none_or(|registry| {
            registry.selected_name() == mez_config::search::BUILTIN_SEARCH_PROFILE
        })
    }

    /// Builds integration ownership from constructor-resolved live catalogs.
    pub(crate) fn new(
        provider_registry: RuntimeProviderRegistry,
        subagent_profiles: BTreeMap<String, SubagentProfile>,
    ) -> Self {
        let (remote_endpoint_addr, _) = tokio::sync::watch::channel(None);
        Self {
            config_layers: Arc::default(),
            config_root: None,
            search_registry: None,
            search_registry_revision: 0,
            remote_endpoint_identity: None,
            remote_trust_store: None,
            remote_endpoint_addr,
            remote_iroh_diagnostics: None,
            #[cfg(test)]
            remote_invitation_now_unix_seconds: None,
            #[cfg(test)]
            theme_selection_fault: None,
            #[cfg(test)]
            config_reload_preparation_started: None,
            #[cfg(test)]
            config_reload_preparation_release: None,
            #[cfg(test)]
            deferred_agent_command_started: None,
            #[cfg(test)]
            deferred_agent_command_release: None,
            #[cfg(test)]
            deferred_agent_command_completion: None,
            #[cfg(test)]
            prompt_history_preparation_started: None,
            #[cfg(test)]
            prompt_history_preparation_release: None,
            #[cfg(test)]
            fork_history_started: None,
            #[cfg(test)]
            client_render_composition_started: None,
            #[cfg(test)]
            client_render_composition_release: None,
            async_runtime_metrics: None,
            runtime_metrics: RuntimeMetricsSnapshot::default(),
            security: RuntimeSecurityState::default(),
            bindings: RuntimeBindingsState::new(provider_registry, subagent_profiles),
            credentials: RuntimeCredentialState::default(),
            project_trust_config_apply_pending: false,
            prompt_policy_epoch: Default::default(),
            hooks: RuntimeHookState::default(),
        }
    }

    /// Returns the active configuration layers in precedence order.
    pub(crate) fn config_layers(&self) -> &[ConfigLayer] {
        &self.config_layers
    }

    /// Captures the immutable ordered image without copying layer contents.
    pub(crate) fn config_layer_snapshot(&self) -> Arc<Vec<ConfigLayer>> {
        Arc::clone(&self.config_layers)
    }

    /// Returns live layers for mutation, leaving any worker snapshots intact.
    pub(crate) fn config_layers_mut(&mut self) -> &mut Vec<ConfigLayer> {
        self.prompt_policy_epoch.advance();
        Arc::make_mut(&mut self.config_layers)
    }

    /// Replaces every active configuration layer atomically.
    pub(crate) fn replace_config_layers(&mut self, layers: Vec<ConfigLayer>) {
        self.prompt_policy_epoch.advance();
        self.config_layers = Arc::new(layers);
    }

    /// Swaps whole images without copying the previous one for rollback.
    pub(crate) fn swap_config_layer_snapshot(
        &mut self,
        layers: Arc<Vec<ConfigLayer>>,
    ) -> Arc<Vec<ConfigLayer>> {
        self.prompt_policy_epoch.advance();
        std::mem::replace(&mut self.config_layers, layers)
    }

    /// Arms one dedicated theme phase failure without global fixture state.
    #[cfg(test)]
    pub(crate) fn set_theme_selection_fault(&mut self, phase: &'static str) {
        self.theme_selection_fault = Some(phase);
    }

    /// Consumes the fault only at its exact phase.
    #[cfg(test)]
    pub(crate) fn take_theme_selection_fault(&mut self, phase: &str) -> bool {
        if self.theme_selection_fault != Some(phase) {
            return false;
        }
        self.theme_selection_fault = None;
        true
    }

    /// Installs a deterministic asynchronous reload probe for actor tests.
    #[cfg(test)]
    pub(crate) fn set_config_reload_preparation_probe(
        &mut self,
        started: Arc<tokio::sync::Notify>,
        release: Arc<tokio::sync::Notify>,
    ) {
        self.config_reload_preparation_started = Some(started);
        self.config_reload_preparation_release = Some(release);
    }

    /// Clones the active asynchronous reload probe for worker handoff.
    #[cfg(test)]
    pub(crate) fn config_reload_preparation_probe(
        &self,
    ) -> (
        Option<Arc<tokio::sync::Notify>>,
        Option<Arc<tokio::sync::Notify>>,
    ) {
        (
            self.config_reload_preparation_started.clone(),
            self.config_reload_preparation_release.clone(),
        )
    }

    /// Installs a deterministic deferred-command worker gate for actor tests.
    #[cfg(test)]
    pub(crate) fn set_deferred_agent_command_probe(
        &mut self,
        started: Arc<tokio::sync::Notify>,
        release: Arc<tokio::sync::Notify>,
    ) {
        self.deferred_agent_command_started = Some(started);
        self.deferred_agent_command_release = Some(release);
    }

    /// Clones the active deferred-command worker gate for claimed work handoff.
    #[cfg(test)]
    pub(crate) fn deferred_agent_command_probe(
        &self,
    ) -> (
        Option<Arc<tokio::sync::Notify>>,
        Option<Arc<tokio::sync::Notify>>,
    ) {
        (
            self.deferred_agent_command_started.clone(),
            self.deferred_agent_command_release.clone(),
        )
    }

    /// Installs independent blocking-return and actor-reply receipts for tests.
    /// These do not turn cancellation or deadline outcomes into worker exits.
    #[cfg(test)]
    pub(crate) fn set_deferred_agent_command_completion_probe(
        &mut self,
        blocking_done: Arc<tokio::sync::Notify>,
        settled: Arc<tokio::sync::Notify>,
    ) {
        self.deferred_agent_command_completion = Some((blocking_done, settled));
    }

    /// Copies the optional completion observations into exact claimed work.
    #[cfg(test)]
    pub(crate) fn deferred_agent_command_completion_probe(
        &self,
    ) -> Option<(Arc<tokio::sync::Notify>, Arc<tokio::sync::Notify>)> {
        self.deferred_agent_command_completion.clone()
    }

    /// Installs a deterministic prompt-history preparation gate for actor tests.
    #[cfg(test)]
    pub(crate) fn set_prompt_history_preparation_probe(
        &mut self,
        started: Arc<tokio::sync::Notify>,
        release: Arc<tokio::sync::Notify>,
    ) {
        self.prompt_history_preparation_started = Some(started);
        self.prompt_history_preparation_release = Some(release);
    }

    /// Clones the active prompt-history preparation gate for worker handoff.
    #[cfg(test)]
    pub(crate) fn prompt_history_preparation_probe(
        &self,
    ) -> (
        Option<Arc<tokio::sync::Notify>>,
        Option<Arc<tokio::sync::Notify>>,
    ) {
        (
            self.prompt_history_preparation_started.clone(),
            self.prompt_history_preparation_release.clone(),
        )
    }

    /// Installs a worker-start signal for a fork-history actor regression.
    #[cfg(test)]
    pub(crate) fn set_fork_history_started(&mut self, started: Arc<tokio::sync::Notify>) {
        self.fork_history_started = Some(started);
    }

    /// Clones the fork-history start signal into captured work.
    #[cfg(test)]
    pub(crate) fn fork_history_started(&self) -> Option<Arc<tokio::sync::Notify>> {
        self.fork_history_started.clone()
    }

    /// Installs a deterministic off-actor frame-composition gate for actor tests.
    #[cfg(test)]
    pub(crate) fn set_client_render_composition_probe(
        &mut self,
        started: Arc<tokio::sync::Notify>,
        release: RuntimeClientRenderCompositionGate,
    ) {
        self.client_render_composition_started = Some(started);
        self.client_render_composition_release = Some(release);
    }

    /// Clones the active frame-composition worker gate for render handoff.
    #[cfg(test)]
    pub(crate) fn client_render_composition_probe(
        &self,
    ) -> (
        Option<Arc<tokio::sync::Notify>>,
        Option<RuntimeClientRenderCompositionGate>,
    ) {
        (
            self.client_render_composition_started.clone(),
            self.client_render_composition_release.clone(),
        )
    }

    /// Returns the optional project configuration root.
    pub(crate) fn config_root(&self) -> Option<&Path> {
        self.config_root.as_deref()
    }

    /// Replaces the optional project configuration root.
    pub(crate) fn set_config_root(&mut self, root: Option<PathBuf>) {
        if self.config_root != root {
            self.prompt_policy_epoch.advance();
            self.config_root = root;
        }
    }

    /// Sets a fixture-local invitation timestamp without changing global time,
    /// remote authentication, or any other runtime session. `None` restores the
    /// production wall-clock source; the override exists only in test builds.
    #[cfg(test)]
    pub(crate) fn set_remote_invitation_time_for_tests(&mut self, now: Option<u64>) {
        self.remote_invitation_now_unix_seconds = now;
    }

    /// Samples invitation creation time once at the remote integration boundary.
    /// Production uses Unix wall time; deterministic fixtures may replace only
    /// this sample. TTL arithmetic and expiration validation stay in the store.
    pub(crate) fn remote_invitation_unix_seconds(&self) -> u64 {
        #[cfg(test)]
        if let Some(now) = self.remote_invitation_now_unix_seconds {
            return now;
        }
        crate::runtime::current_unix_seconds()
    }

    /// Loads or creates and then retains the per-session remote endpoint lock.
    pub(crate) fn ensure_remote_endpoint_identity(
        &mut self,
        session_id: &str,
    ) -> Result<&RemoteEndpointIdentity> {
        if self.remote_endpoint_identity.is_none() {
            let config_root = self
                .config_root
                .as_deref()
                .ok_or_else(|| MezError::invalid_state("remote identity requires a config root"))?;
            self.remote_endpoint_identity = Some(RemoteEndpointIdentity::load_or_create(
                config_root,
                session_id,
            )?);
        }
        self.remote_endpoint_identity
            .as_ref()
            .ok_or_else(|| MezError::invalid_state("remote endpoint identity is unavailable"))
    }

    /// Loads or creates the trust store shared by direct Iroh authentication,
    /// live authority watchers, and local administrative mutations.
    pub(crate) fn ensure_remote_trust_store(
        &mut self,
        session_id: &str,
    ) -> Result<&RemoteTrustStore> {
        if self.remote_trust_store.is_none() {
            let config_root = self
                .config_root
                .as_deref()
                .ok_or_else(|| MezError::invalid_state("remote trust requires a config root"))?;
            self.remote_trust_store = Some(RemoteTrustStore::under_config_root(
                config_root,
                session_id,
            )?);
        }
        self.remote_trust_store
            .as_ref()
            .ok_or_else(|| MezError::invalid_state("remote trust store is unavailable"))
    }

    /// Publishes the currently bound Iroh endpoint address for local invitation creation.
    pub(crate) fn set_remote_endpoint_addr(&mut self, addr: Option<iroh::EndpointAddr>) {
        self.remote_endpoint_addr.send_replace(addr);
    }

    /// Returns the currently bound Iroh endpoint address, when remote transport is active.
    pub(crate) fn remote_endpoint_addr(&self) -> Option<iroh::EndpointAddr> {
        self.remote_endpoint_addr.borrow().clone()
    }

    /// Replaces the endpoint-address publication channel with a live listener source.
    pub(crate) fn set_remote_endpoint_addr_publisher(
        &mut self,
        publisher: tokio::sync::watch::Sender<Option<iroh::EndpointAddr>>,
    ) {
        self.remote_endpoint_addr = publisher;
    }

    /// Replaces the shared privacy-safe Iroh listener diagnostics.
    pub(crate) fn set_remote_iroh_diagnostics(
        &mut self,
        diagnostics: Option<RuntimeIrohDiagnostics>,
    ) {
        self.remote_iroh_diagnostics = diagnostics;
    }

    /// Returns the latest privacy-safe Iroh listener diagnostics snapshot.
    pub(crate) fn remote_iroh_diagnostics(&self) -> RuntimeIrohDiagnosticsSnapshot {
        self.remote_iroh_diagnostics
            .as_ref()
            .map(RuntimeIrohDiagnostics::snapshot)
            .unwrap_or_default()
    }

    /// Returns the latest privacy-safe Iroh path sample for one client.
    pub(crate) fn remote_iroh_connection_quality(
        &self,
        client_id: &mez_core::ids::ClientId,
    ) -> Option<crate::runtime::RuntimeIrohConnectionQualitySnapshot> {
        self.remote_iroh_diagnostics
            .as_ref()
            .and_then(|diagnostics| diagnostics.connection_quality(client_id))
    }

    /// Returns the latest async-actor metrics snapshot.
    pub(crate) fn async_runtime_metrics(&self) -> Option<&AsyncRuntimeActorMetrics> {
        self.async_runtime_metrics.as_ref()
    }

    /// Replaces the latest async-actor metrics snapshot.
    pub(crate) fn set_async_runtime_metrics(&mut self, metrics: Option<AsyncRuntimeActorMetrics>) {
        self.async_runtime_metrics = metrics;
    }

    /// Returns application runtime metrics.
    pub(crate) fn runtime_metrics(&self) -> &RuntimeMetricsSnapshot {
        &self.runtime_metrics
    }

    /// Returns application runtime metrics for serialized mutation.
    pub(crate) fn runtime_metrics_mut(&mut self) -> &mut RuntimeMetricsSnapshot {
        &mut self.runtime_metrics
    }

    /// Returns the effective session permission policy.
    pub(crate) fn permission_policy(&self) -> &PermissionPolicy {
        self.security.permission_policy()
    }

    /// Returns the permission policy for serialized mutation.
    pub(crate) fn permission_policy_mut(&mut self) -> &mut PermissionPolicy {
        self.security.permission_policy_mut()
    }

    /// Returns authorization, maximum resource authority, and sandbox config.
    pub(crate) fn configured_permissions(&self) -> &ConfiguredPermissions {
        self.security.configured_permissions()
    }

    /// Atomically replaces configured permission and confinement state.
    pub(crate) fn replace_configured_permissions(&mut self, permissions: ConfiguredPermissions) {
        self.security.replace_configured_permissions(permissions);
    }

    /// Returns one pane's explicit sparse permission override.
    pub(crate) fn pane_permission_override(&self, pane_id: &str) -> Option<PanePermissionOverride> {
        self.security.pane_permission_override(pane_id)
    }

    /// Sets or clears one pane's explicit permission-preset override.
    pub(crate) fn set_pane_permission_preset_override(
        &mut self,
        pane_id: &str,
        value: Option<mez_agent::PermissionPreset>,
    ) {
        self.security
            .set_pane_permission_preset_override(pane_id, value);
    }

    /// Sets or clears one pane's explicit approval-policy override.
    pub(crate) fn set_pane_approval_policy_override(
        &mut self,
        pane_id: &str,
        value: Option<ApprovalPolicy>,
    ) {
        self.security
            .set_pane_approval_policy_override(pane_id, value);
    }

    /// Sets or clears the sandbox backend owned only by one exact pane.
    pub(crate) fn set_pane_sandbox_override(
        &mut self,
        pane_id: &str,
        value: Option<crate::runtime::SandboxConfig>,
    ) {
        self.security.set_pane_sandbox_override(pane_id, value);
    }

    /// Removes every explicit permission field owned by one pane.
    pub(crate) fn remove_pane_permission_override(&mut self, pane_id: &str) {
        self.security.remove_pane_permission_override(pane_id);
    }

    /// Clears all explicit pane-owned permission overrides.
    pub(crate) fn clear_pane_permission_overrides(&mut self) {
        self.security.clear_pane_permission_overrides();
    }

    /// Returns the explicit live approval-bypass override.
    pub(crate) fn live_approval_bypass_override(&self) -> Option<bool> {
        self.security.live_approval_bypass_override()
    }

    /// Replaces the explicit live approval-bypass override.
    pub(crate) fn set_live_approval_bypass_override(&mut self, value: Option<bool>) {
        self.security.set_live_approval_bypass_override(value);
    }

    /// Returns the blocked approval queue.
    pub(crate) fn blocked_approvals(&self) -> &BlockedApprovalQueue {
        self.security.blocked_approvals()
    }

    /// Returns the blocked approval queue for decision mutation.
    pub(crate) fn blocked_approvals_mut(&mut self) -> &mut BlockedApprovalQueue {
        self.security.blocked_approvals_mut()
    }

    /// Clears all blocked approval requests during session replacement.
    pub(crate) fn reset_blocked_approvals(&mut self) {
        self.security.reset_blocked_approvals();
    }

    /// Returns session-scoped approval grants.
    pub(crate) fn session_approvals(&self) -> &SessionApprovalStore {
        self.security.session_approvals()
    }

    /// Returns session-scoped approval grants for decision mutation.
    #[cfg(test)]
    #[allow(
        dead_code,
        reason = "test-only adapter retained for focused boundary coverage"
    )]
    pub(crate) fn session_approvals_mut(&mut self) -> &mut SessionApprovalStore {
        self.security.session_approvals_mut()
    }

    /// Clears all session approval grants during session replacement.
    pub(crate) fn reset_session_approvals(&mut self) {
        self.security.reset_session_approvals();
    }

    /// Returns session-scoped in-memory records.
    pub(crate) fn session_memory(&self) -> &SessionMemoryStore {
        self.security.session_memory()
    }

    /// Returns session-scoped in-memory records for mutation.
    pub(crate) fn session_memory_mut(&mut self) -> &mut SessionMemoryStore {
        self.security.session_memory_mut()
    }

    /// Returns the canonical MCP registry.
    pub(crate) fn mcp_registry(&self) -> &McpRegistry {
        self.bindings.mcp_registry()
    }

    /// Returns the MCP registry for lifecycle mutation.
    pub(crate) fn mcp_registry_mut(&mut self) -> &mut McpRegistry {
        self.bindings.mcp_registry_mut()
    }

    /// Returns concrete MCP transport bindings for mutation.
    pub(crate) fn mcp_transports_mut(&mut self) -> &mut RuntimeMcpTransportSet {
        self.bindings.mcp_transports_mut()
    }

    /// Returns MCP server ids exposed on every applicable model turn.
    pub(crate) fn always_exposed_mcp_servers(&self) -> &[String] {
        self.bindings.always_exposed_mcp_servers()
    }

    /// Replaces the always-exposed MCP server ids after config reload.
    pub(crate) fn replace_always_exposed_mcp_servers(&mut self, servers: Vec<String>) {
        self.bindings.replace_always_exposed_mcp_servers(servers);
    }

    /// Borrows disjoint MCP transport and credential bindings for one execution.
    #[allow(
        dead_code,
        reason = "retained for direct MCP service adapters outside actor workers"
    )]
    pub(crate) fn mcp_execution_bindings(
        &mut self,
    ) -> (&mut RuntimeMcpTransportSet, Option<&AuthStore>) {
        (
            self.bindings.mcp_transports_mut(),
            self.credentials.auth_store(),
        )
    }

    /// Returns the live provider registry.
    pub(crate) fn provider_registry(&self) -> &RuntimeProviderRegistry {
        self.bindings.provider_registry()
    }

    /// Returns the live provider registry for mutation.
    pub(crate) fn provider_registry_mut(&mut self) -> &mut RuntimeProviderRegistry {
        self.bindings.provider_registry_mut()
    }

    /// Replaces the live provider registry atomically.
    pub(crate) fn replace_provider_registry(&mut self, registry: RuntimeProviderRegistry) {
        self.bindings.replace_provider_registry(registry);
    }

    /// Returns the live model preset registry.
    pub(crate) fn preset_registry(&self) -> &RuntimePresetRegistry {
        self.bindings.preset_registry()
    }

    /// Returns the live model preset registry for mutation.
    pub(crate) fn preset_registry_mut(&mut self) -> &mut RuntimePresetRegistry {
        self.bindings.preset_registry_mut()
    }

    /// Returns configured subagent profiles.
    pub(crate) fn subagent_profiles(&self) -> &BTreeMap<String, SubagentProfile> {
        self.bindings.subagent_profiles()
    }

    /// Replaces configured subagent profiles atomically.
    pub(crate) fn replace_subagent_profiles(
        &mut self,
        profiles: BTreeMap<String, SubagentProfile>,
    ) {
        self.bindings.replace_subagent_profiles(profiles);
    }

    /// Returns configured agent personality profiles.
    pub(crate) fn agent_personality_profiles(
        &self,
    ) -> &BTreeMap<String, RuntimeAgentPersonalityProfile> {
        self.bindings.agent_personality_profiles()
    }

    /// Replaces configured agent personality profiles atomically.
    pub(crate) fn replace_agent_personality_profiles(
        &mut self,
        profiles: BTreeMap<String, RuntimeAgentPersonalityProfile>,
    ) {
        self.bindings.replace_agent_personality_profiles(profiles);
    }

    /// Returns the configured default agent personality id.
    pub(crate) fn default_agent_personality(&self) -> Option<&str> {
        self.bindings.default_agent_personality()
    }

    /// Replaces the configured default agent personality id.
    pub(crate) fn set_default_agent_personality(&mut self, personality: Option<String>) {
        self.bindings.set_default_agent_personality(personality);
    }

    /// Returns the configured custom agent system prompt.
    pub(crate) fn custom_agent_system_prompt(&self) -> Option<&str> {
        self.bindings.custom_agent_system_prompt()
    }

    /// Replaces the configured custom agent system prompt.
    pub(crate) fn set_custom_agent_system_prompt(&mut self, prompt: Option<String>) {
        self.bindings.set_custom_agent_system_prompt(prompt);
    }

    /// Returns pane-local personality selections.
    pub(crate) fn agent_personality_selections(&self) -> &BTreeMap<String, String> {
        self.bindings.agent_personality_selections()
    }

    /// Returns pane-local personality selections for mutation.
    pub(crate) fn agent_personality_selections_mut(&mut self) -> &mut BTreeMap<String, String> {
        self.bindings.agent_personality_selections_mut()
    }

    /// Returns model-profile overrides.
    pub(crate) fn model_profile_overrides(&self) -> &RuntimeModelProfileOverrideStore {
        self.bindings.model_profile_overrides()
    }

    /// Returns model-profile overrides for mutation.
    pub(crate) fn model_profile_overrides_mut(&mut self) -> &mut RuntimeModelProfileOverrideStore {
        self.bindings.model_profile_overrides_mut()
    }

    /// Returns the optional provider credential store.
    pub(crate) fn auth_store(&self) -> Option<&AuthStore> {
        self.credentials.auth_store()
    }

    /// Identifies the installed credential store, including same-path replacements.
    pub(crate) fn auth_store_binding(&self) -> Option<&std::sync::Arc<AuthStore>> {
        self.credentials.auth_store_binding()
    }

    /// Replaces the optional provider credential store.
    pub(crate) fn set_auth_store(&mut self, store: Option<AuthStore>) {
        if store.is_some() || self.credentials.auth_store().is_some() {
            self.prompt_policy_epoch.advance();
        }
        self.credentials.set_auth_store(store);
    }

    /// Returns the proactive provider-token refresh leeway.
    pub(crate) fn provider_auth_refresh_leeway_seconds(&self) -> u64 {
        self.credentials.provider_auth_refresh_leeway_seconds()
    }

    /// Replaces the proactive provider-token refresh leeway.
    pub(crate) fn set_provider_auth_refresh_leeway_seconds(&mut self, seconds: u64) {
        self.credentials
            .set_provider_auth_refresh_leeway_seconds(seconds);
    }

    /// Returns the optional project-trust store.
    pub(crate) fn project_trust_store(&self) -> Option<&ProjectTrustStore> {
        self.credentials.project_trust_store()
    }

    /// Returns the project-trust store for decision mutation.
    pub(crate) fn project_trust_store_mut(&mut self) -> Option<&mut ProjectTrustStore> {
        self.prompt_policy_epoch.advance();
        self.credentials.project_trust_store_mut()
    }

    /// Replaces the optional project-trust store.
    pub(crate) fn set_project_trust_store(&mut self, store: Option<ProjectTrustStore>) {
        self.prompt_policy_epoch.advance();
        self.credentials.set_project_trust_store(store);
    }

    /// Returns the persisted revision represented by the live trust store.
    pub(crate) fn project_trust_revision(&self) -> Option<&ProjectTrustRevision> {
        self.credentials.project_trust_revision()
    }

    /// Replaces the persisted revision represented by the live trust store.
    pub(crate) fn set_project_trust_revision(&mut self, revision: Option<ProjectTrustRevision>) {
        self.credentials.set_project_trust_revision(revision);
    }

    /// Returns the optional project-trust database path.
    pub(crate) fn project_trust_database_path(&self) -> Option<&Path> {
        self.credentials.project_trust_database_path()
    }

    /// Replaces the optional project-trust database path.
    pub(crate) fn set_project_trust_database_path(&mut self, path: Option<PathBuf>) {
        self.prompt_policy_epoch.advance();
        self.credentials.set_project_trust_database_path(path);
    }

    /// Marks a project-trust root as already announced and reports whether it was new.
    pub(crate) fn mark_project_trust_root_announced(&mut self, root: PathBuf) -> bool {
        self.credentials.mark_project_trust_root_announced(root)
    }

    /// Clears a project-trust root announcement marker.
    pub(crate) fn clear_project_trust_root_announcement(&mut self, root: &Path) -> bool {
        self.credentials.clear_project_trust_root_announcement(root)
    }

    /// Clears all retained project-trust prompt announcement markers.
    pub(crate) fn clear_project_trust_root_announcements(&mut self) {
        self.credentials.clear_project_trust_root_announcements();
    }

    /// Returns configured hook definitions.
    pub(crate) fn hook_definitions(&self) -> &[HookDefinition] {
        self.hooks.definitions()
    }

    /// Replaces configured hook definitions.
    pub(crate) fn replace_hook_definitions(&mut self, definitions: Vec<HookDefinition>) {
        self.hooks.replace_definitions(definitions);
    }

    /// Returns the focused-shell hook queue.
    #[cfg(test)]
    pub(crate) fn focused_shell_hook_queue(&self) -> &FocusedShellHookQueue {
        self.hooks.focused_shell_queue()
    }

    /// Returns the focused-shell hook queue for mutation.
    pub(crate) fn focused_shell_hook_queue_mut(&mut self) -> &mut FocusedShellHookQueue {
        self.hooks.focused_shell_queue_mut()
    }

    /// Replaces the focused-shell hook queue after transactional execution.
    #[cfg(test)]
    #[allow(
        dead_code,
        reason = "test-only adapter retained for focused boundary coverage"
    )]
    pub(crate) fn replace_focused_shell_hook_queue(&mut self, queue: FocusedShellHookQueue) {
        self.hooks.replace_focused_shell_queue(queue);
    }

    /// Allocates one monotonic focused-shell hook marker.
    pub(crate) fn allocate_focused_shell_hook_marker(&mut self) -> u64 {
        self.hooks.allocate_focused_shell_marker()
    }

    /// Returns pending focused-shell hook transactions.
    pub(crate) fn focused_shell_hook_transactions(
        &self,
    ) -> &BTreeMap<String, PendingFocusedShellHookTransaction> {
        self.hooks.focused_shell_transactions()
    }

    /// Returns pending focused-shell hook transactions for mutation.
    pub(crate) fn focused_shell_hook_transactions_mut(
        &mut self,
    ) -> &mut BTreeMap<String, PendingFocusedShellHookTransaction> {
        self.hooks.focused_shell_transactions_mut()
    }

    /// Returns pending async program-hook continuations.
    pub(crate) fn pending_program_hook_continuations(
        &self,
    ) -> &std::collections::BTreeSet<PendingProgramHookContinuation> {
        self.hooks.pending_program_continuations()
    }

    /// Returns pending async program-hook continuations for mutation.
    pub(crate) fn pending_program_hook_continuations_mut(
        &mut self,
    ) -> &mut std::collections::BTreeSet<PendingProgramHookContinuation> {
        self.hooks.pending_program_continuations_mut()
    }

    /// Exact prompt owners waiting on their current program hook.
    pub(super) fn retained_prompt_hook_owners(
        &self,
    ) -> &BTreeMap<String, super::hook_pipeline::RetainedPromptHook> {
        &self.hooks.retained_prompt_hooks
    }

    /// Mutable custody for reserved prompts; not a source of launch authority.
    pub(super) fn retained_prompt_hooks(
        &mut self,
    ) -> &mut BTreeMap<String, super::hook_pipeline::RetainedPromptHook> {
        &mut self.hooks.retained_prompt_hooks
    }

    pub(super) fn pending_hook_audit(
        &mut self,
    ) -> &mut Option<Box<super::hooks::PendingHookAudit>> {
        &mut self.hooks.pending_hook_audit
    }

    /// One refused result from the serial worker, retained independently of the turn.
    pub(super) fn audit_refused_program_result(
        &mut self,
    ) -> &mut Option<(super::AsyncHookEvent, Option<crate::MezError>)> {
        self.hooks.audit_refused_program_result()
    }

    pub(super) fn program_hook_launch_authority(
        &mut self,
    ) -> &mut std::sync::Arc<std::sync::atomic::AtomicBool> {
        self.hooks.program_hook_launch_authority()
    }

    /// Returns retained focused-shell hook results.
    pub(crate) fn focused_shell_hook_results(&self) -> &[HookExecutionResult] {
        self.hooks.focused_shell_results()
    }

    /// Returns retained focused-shell hook results for bounded mutation.
    pub(crate) fn focused_shell_hook_results_mut(&mut self) -> &mut Vec<HookExecutionResult> {
        self.hooks.focused_shell_results_mut()
    }
}
