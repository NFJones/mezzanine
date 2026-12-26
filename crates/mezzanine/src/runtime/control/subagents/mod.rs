//! Runtime control helpers for subagent spawning and bucket management.
//!
//! This module owns the subagent-specific control flow that creates child pane
//! processes, chooses subagent bucket placement, applies inherited agent state,
//! queues initial MMP task-status messages, and rolls back partial spawns. The
//! parent `control` module keeps the public dispatch surface while this child
//! module keeps subagent lifecycle details out of the control facade. Immutable
//! parent-history qualification lives in `fork_source`; child allocation,
//! persistence and compensation remain owned by this composition boundary.

use rand::RngExt;

use crate::integrations::agent::subagent::{SUBAGENT_ALIEN_NAMES, SUBAGENT_MACHINE_NAMES};

use super::{
    AuditActor, AuditRecord, ClientRole, Envelope, EventKind, MezError, PaneProcessStart, Path,
    PathBuf, Recipient, Result, RuntimeAutoSizingConfig, RuntimeSessionService, RuntimeSideEffect,
    RuntimeSubagentLineage, RuntimeSubagentModelProfiles, RuntimeSubagentPlacement,
    SUBAGENT_HUMAN_NAMES, SplitDirection, SubagentScopeDeclaration, SubagentSpawnRequest,
    TaskState, TaskStatusPayload, compare_permission_preset_authority, current_unix_seconds,
    json_escape, pane_id_from_runtime_agent_id, runtime_agent_turn_state_json,
    runtime_bridge_initial_spawn_extension_fields, runtime_cooperation_mode_name,
    runtime_pane_by_id, runtime_subagent_placement_mode, runtime_subagent_spawn_request,
    runtime_subagent_state_json,
};
use crate::runtime::config::SubagentNameMode;
use crate::runtime::{RuntimeAgentPromptTurnStart, SandboxConfig};
use crate::security::filesystem::host_resolved_path_scopes;
use mez_agent::{AllowedAction, AllowedActionSet, SubagentApprovalProvenance};

/// Minimum useful width for adding another pane to an existing subagent bucket.
///
/// This is deliberately larger than the layout engine's hard pane minimum so a
/// subagent bucket opens another window instead of creating panes that are too
/// narrow to show command output intelligibly.
const SUBAGENT_BUCKET_MIN_COLUMNS: u16 = 24;

/// Minimum useful height for adding another pane to an existing subagent bucket.
///
/// A small row floor keeps stacked subagents readable while still allowing
/// compact terminals to use top/bottom or grid layouts before opening another
/// subagent bucket window.
const SUBAGENT_BUCKET_MIN_ROWS: u16 = 4;

/// Selects one unused name from a finite corpus or returns the canonical child id.
fn select_subagent_display_name_from_corpus<R: rand::Rng + ?Sized>(
    corpus: &[&str],
    active_names: &std::collections::BTreeSet<String>,
    child_agent_id: &str,
    rng: &mut R,
) -> String {
    let available_names = corpus
        .iter()
        .map(|name| name.to_ascii_lowercase())
        .filter(|name| {
            !active_names
                .iter()
                .any(|active| active.eq_ignore_ascii_case(name))
        })
        .collect::<Vec<_>>();
    if available_names.is_empty() {
        child_agent_id.to_string()
    } else {
        available_names[rng.random_range(0..available_names.len())].clone()
    }
}

/// Immutable worker-owned fork source and actor freshness fences.
mod fork_source;
pub(crate) use fork_source::{RuntimeSubagentForkReadWork, RuntimeSubagentForkSnapshot};
mod ordered_fork;
#[cfg(test)]
pub(crate) use ordered_fork::OrderedForkTestGate;
pub(crate) use ordered_fork::{
    RuntimeOrderedForkDecision, RuntimeOrderedForkPublication, RuntimeOrderedForkWork,
    RuntimePreparedOrderedFork, RuntimeSubagentSpawnProgress,
};

/// Validated setup not yet enrolled as a live child conversation.
#[derive(Debug)]
struct PreparedSubagentSpawn {
    spawn: SubagentSpawnRequest,
    started: PaneProcessStart,
    child_lineage: RuntimeSubagentLineage,
    child_scope: SubagentScopeDeclaration,
    child_allowed_actions: AllowedActionSet,
    cleanup_parent: crate::runtime::agent::RuntimePreparedCleanupParent,
    initial_selection: Option<mez_agent::AutoSizingSelection>,
    parent_project_scope: Option<mez_agent::messaging::ProjectMembership>,
    inherited_sandbox_override: Option<SandboxConfig>,
    inherited_shell_mode: Option<crate::runtime::config::ShellMode>,
    persistent: Option<(String, String)>,
    fork_snapshot: Option<RuntimeSubagentForkSnapshot>,
    role_model_profile: Option<String>,
    budget_claimed: bool,
    routed_root: bool,
}

/// Layout choice for adding one pane to a dedicated subagent bucket window.
#[derive(Debug, Clone, Copy)]
struct RuntimeSubagentBucketLayout {
    /// Self-rebalancing policy to apply before the pane is added.
    policy: mez_mux::layout::LayoutPolicy,
    /// Split direction used for the immediate pane creation operation.
    split_direction: SplitDirection,
}

impl Default for RuntimeSubagentBucketLayout {
    fn default() -> Self {
        Self {
            policy: mez_mux::layout::LayoutPolicy::EvenVertical,
            split_direction: SplitDirection::Vertical,
        }
    }
}

/// Chooses a self-rebalancing layout for a subagent bucket with one more pane.
///
/// The policy prefers side-by-side panes while they remain comfortably wide.
/// When another vertical split would create narrow panes, it chooses the best
/// horizontal or grid layout that still satisfies the useful subagent pane
/// floor. Returning `None` tells the caller to create another bucket window.
fn runtime_subagent_bucket_layout(
    size: mez_mux::layout::Size,
    pane_count: usize,
) -> Option<RuntimeSubagentBucketLayout> {
    if pane_count == 0 {
        return None;
    }
    if pane_count == 1 {
        return Some(RuntimeSubagentBucketLayout::default());
    }

    let vertical = runtime_subagent_layout_candidate(
        mez_mux::layout::LayoutPolicy::EvenVertical,
        size,
        pane_count,
    );
    if vertical
        .as_ref()
        .is_some_and(|candidate| candidate.meets_preferred_size())
    {
        return vertical.map(|candidate| candidate.layout);
    }

    [
        vertical,
        runtime_subagent_layout_candidate(
            mez_mux::layout::LayoutPolicy::EvenHorizontal,
            size,
            pane_count,
        ),
        runtime_subagent_layout_candidate(
            mez_mux::layout::LayoutPolicy::EvenGrid,
            size,
            pane_count,
        ),
    ]
    .into_iter()
    .flatten()
    .max_by_key(|candidate| candidate.score())
    .map(|candidate| candidate.layout)
}

/// Candidate metadata used while scoring subagent bucket layouts.
#[derive(Debug, Clone, Copy)]
struct RuntimeSubagentLayoutCandidate {
    /// Layout that would be applied when this candidate wins.
    layout: RuntimeSubagentBucketLayout,
    /// Smallest pane this candidate would produce.
    minimum_size: mez_mux::layout::Size,
}

/// Initial MMP status metadata for a freshly spawned subagent.
struct RuntimeSubagentInitialTaskStatus<'a> {
    /// Parent agent that should receive the task-status envelope.
    parent_agent_id: &'a str,
    /// Runtime id assigned to the spawned subagent.
    child_agent_id: &'a str,
    /// Human-readable subagent name shown in pane logs.
    child_display_name: &'a str,
    /// Requested subagent role label.
    role: &'a str,
    /// Cooperation mode label attached to the child identity.
    cooperation_mode: &'a str,
    /// Turn id for the child's initial prompt task.
    turn_id: &'a str,
    /// Prompt text used to build visible task summaries.
    task_prompt: &'a str,
}

impl RuntimeSubagentLayoutCandidate {
    /// Returns whether this candidate reaches the preferred terminal pane size.
    fn meets_preferred_size(self) -> bool {
        self.minimum_size.columns >= mez_mux::layout::EVEN_GRID_TARGET_COLUMNS
            && self.minimum_size.rows >= mez_mux::layout::EVEN_GRID_TARGET_ROWS
    }

    /// Scores candidates by preferred fit, then pane utility and simplicity.
    fn score(self) -> (u8, u32, u32, u8) {
        let preferred_axes =
            u8::from(self.minimum_size.columns >= mez_mux::layout::EVEN_GRID_TARGET_COLUMNS)
                + u8::from(self.minimum_size.rows >= mez_mux::layout::EVEN_GRID_TARGET_ROWS);
        let min_ratio = std::cmp::min(
            runtime_ratio_millis(
                self.minimum_size.columns,
                mez_mux::layout::EVEN_GRID_TARGET_COLUMNS,
            ),
            runtime_ratio_millis(
                self.minimum_size.rows,
                mez_mux::layout::EVEN_GRID_TARGET_ROWS,
            ),
        );
        let area =
            u32::from(self.minimum_size.columns).saturating_mul(u32::from(self.minimum_size.rows));
        let simple_axis = u8::from(!matches!(
            self.layout.policy,
            mez_mux::layout::LayoutPolicy::EvenGrid
        ));
        (preferred_axes, min_ratio, area, simple_axis)
    }
}

/// Builds one candidate and rejects layouts that would make unusable panes.
fn runtime_subagent_layout_candidate(
    policy: mez_mux::layout::LayoutPolicy,
    size: mez_mux::layout::Size,
    pane_count: usize,
) -> Option<RuntimeSubagentLayoutCandidate> {
    let minimum_size = mez_mux::layout::even_layout_minimum_pane_size(policy, size, pane_count);
    if minimum_size.columns < SUBAGENT_BUCKET_MIN_COLUMNS
        || minimum_size.rows < SUBAGENT_BUCKET_MIN_ROWS
    {
        return None;
    }
    Some(RuntimeSubagentLayoutCandidate {
        layout: RuntimeSubagentBucketLayout {
            policy,
            split_direction: match policy {
                mez_mux::layout::LayoutPolicy::EvenHorizontal => SplitDirection::Horizontal,
                mez_mux::layout::LayoutPolicy::Tiled
                | mez_mux::layout::LayoutPolicy::EvenVertical
                | mez_mux::layout::LayoutPolicy::EvenGrid => SplitDirection::Vertical,
            },
        },
        minimum_size,
    })
}

/// Returns a fixed-point ratio suitable for integer layout scoring.
fn runtime_ratio_millis(value: u16, target: u16) -> u32 {
    u32::from(value).saturating_mul(1000) / u32::from(target.max(1))
}

impl RuntimeSessionService {
    /// Runs the dispatch runtime agent spawn operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    pub(super) fn dispatch_runtime_agent_spawn(
        &mut self,
        caller_client_id: &mez_core::ids::ClientId,
        params: &str,
    ) -> Result<String> {
        self.require_live()?;
        let caller = self
            .session
            .clients()
            .iter()
            .find(|client| client.id == *caller_client_id)
            .ok_or_else(|| MezError::forbidden("unknown control client"))?;
        if !matches!(caller.role, ClientRole::Primary | ClientRole::Agent) {
            return Err(MezError::forbidden(
                "agent/spawn requires a primary or agent client",
            ));
        }
        // Only an authenticated primary client carries explicit user approval.
        // The model-facing schema never supplies this provenance, so an agent
        // client cannot promote itself by naming the field.
        let approval_provenance = if caller.role == ClientRole::Primary {
            SubagentApprovalProvenance::ExplicitUserApproval
        } else {
            SubagentApprovalProvenance::Requested
        };
        let controller = self
            .session
            .layout_owner_client_id()
            .cloned()
            .ok_or_else(|| MezError::invalid_state("agent/spawn requires an attached primary"))?;
        let spawn = runtime_subagent_spawn_request(params, approval_provenance)?;
        let placement = runtime_subagent_placement_mode(params)?;
        self.spawn_runtime_subagent(&controller, spawn, placement)
    }

    /// Applies a worker-read fork only after current caller authority is checked.
    pub(super) fn dispatch_runtime_agent_spawn_with_fork_snapshot(
        &mut self,
        caller_client_id: &mez_core::ids::ClientId,
        params: &str,
        work: &RuntimeSubagentForkReadWork,
        snapshot: RuntimeSubagentForkSnapshot,
    ) -> Result<String> {
        self.require_live()?;
        let caller = self
            .session
            .clients()
            .iter()
            .find(|client| client.id == *caller_client_id)
            .ok_or_else(|| MezError::forbidden("unknown control client"))?;
        if !matches!(caller.role, ClientRole::Primary | ClientRole::Agent) {
            return Err(MezError::forbidden(
                "agent/spawn requires a primary or agent client",
            ));
        }
        let provenance = if caller.role == ClientRole::Primary {
            SubagentApprovalProvenance::ExplicitUserApproval
        } else {
            SubagentApprovalProvenance::Requested
        };
        let controller = self
            .session
            .layout_owner_client_id()
            .cloned()
            .ok_or_else(|| MezError::invalid_state("agent/spawn requires an attached primary"))?;
        let spawn = runtime_subagent_spawn_request(params, provenance)?;
        let placement = runtime_subagent_placement_mode(params)?;
        if spawn.session_mode != mez_agent::SubagentSessionMode::Fork {
            return Err(MezError::invalid_state(
                "prepared fork does not match spawn mode",
            ));
        }
        self.spawn_runtime_subagent_with_fork_snapshot(
            &controller,
            spawn,
            placement,
            work,
            snapshot,
        )
    }

    /// Returns lineage metadata for an agent id, treating untracked pane agents
    /// as delegation roots.
    fn subagent_lineage_for_agent(&self, agent_id: &str) -> RuntimeSubagentLineage {
        self.subagent_lineage(agent_id)
            .cloned()
            .unwrap_or_else(|| RuntimeSubagentLineage {
                parent_agent_id: String::new(),
                root_agent_id: agent_id.to_string(),
                depth: 0,
                display_name: String::new(),
                terminal: false,
            })
    }

    /// Counts active direct child subagents owned by the given parent agent.
    fn active_direct_subagent_count(&self, parent_agent_id: &str) -> usize {
        self.active_direct_subagent_count_for(parent_agent_id)
    }

    /// Validates configured subagent width/depth limits for the next spawn.
    fn validate_subagent_spawn_capacity(
        &self,
        parent_agent_id: &str,
        routed_root: bool,
    ) -> Result<RuntimeSubagentLineage> {
        let parent_lineage = self.subagent_lineage_for_agent(parent_agent_id);
        if !routed_root && parent_lineage.terminal {
            return Err(MezError::forbidden(format!(
                "terminal subagent profile cannot spawn children for {parent_agent_id}"
            )));
        }
        if !routed_root && parent_lineage.depth >= self.max_subagent_depth() {
            return Err(MezError::forbidden(format!(
                "subagent depth limit reached for {parent_agent_id}: depth {} of {}",
                parent_lineage.depth,
                self.max_subagent_depth()
            )));
        }
        let (limit_name, limit) = if parent_lineage.depth == 0 {
            ("agents.max_root_subagents", self.max_root_subagents())
        } else {
            (
                "agents.max_subagents_per_subagent",
                self.max_subagents_per_subagent(),
            )
        };
        let active = self.active_direct_subagent_count(parent_agent_id);
        if active >= limit {
            return Err(MezError::forbidden(format!(
                "subagent spawn limit reached for {parent_agent_id}: active direct children {active}, {limit_name} {limit}"
            )));
        }
        Ok(RuntimeSubagentLineage {
            parent_agent_id: parent_agent_id.to_string(),
            root_agent_id: if routed_root {
                String::new()
            } else {
                parent_lineage.root_agent_id
            },
            depth: if routed_root {
                0
            } else {
                parent_lineage.depth + 1
            },
            display_name: String::new(),
            terminal: false,
        })
    }

    /// Resolves a display name for one newly-created child agent.
    pub(crate) fn resolve_subagent_display_name(&self, child_agent_id: &str) -> String {
        self.resolve_subagent_display_name_with_rng(child_agent_id, &mut rand::rng())
    }

    /// Resolves a display name using the provided random source.
    fn resolve_subagent_display_name_with_rng<R: rand::Rng + ?Sized>(
        &self,
        child_agent_id: &str,
        rng: &mut R,
    ) -> String {
        let active_names = self
            .active_subagent_display_names()
            .into_iter()
            .collect::<std::collections::BTreeSet<_>>();
        match self.subagent_name_mode() {
            SubagentNameMode::Literal => child_agent_id.to_string(),
            SubagentNameMode::Machine => select_subagent_display_name_from_corpus(
                SUBAGENT_MACHINE_NAMES.as_slice(),
                &active_names,
                child_agent_id,
                rng,
            ),
            SubagentNameMode::Alien => select_subagent_display_name_from_corpus(
                SUBAGENT_ALIEN_NAMES.as_slice(),
                &active_names,
                child_agent_id,
                rng,
            ),
            SubagentNameMode::Human => select_subagent_display_name_from_corpus(
                SUBAGENT_HUMAN_NAMES,
                &active_names,
                child_agent_id,
                rng,
            ),
        }
    }

    /// Creates a child agent pane and prompt turn after caller authorization and
    /// control/MAAP parameter parsing have already succeeded.
    ///
    /// The helper owns the stateful spawn sequence so control requests and MAAP
    /// `spawn_agent` actions share scope inheritance, pane rollback, MMP task
    /// status delivery, lifecycle events, and audit behavior.
    pub(crate) fn spawn_runtime_subagent(
        &mut self,
        controller: &mez_core::ids::ClientId,
        spawn: SubagentSpawnRequest,
        placement: RuntimeSubagentPlacement,
    ) -> Result<String> {
        self.spawn_runtime_subagent_internal(
            Some(controller),
            spawn,
            placement,
            false,
            None,
            None,
            false,
            None,
        )
    }

    /// Installs a worker-checked fork snapshot only if its parent still owns the pane.
    pub(crate) fn spawn_runtime_subagent_with_fork_snapshot(
        &mut self,
        controller: &mez_core::ids::ClientId,
        spawn: SubagentSpawnRequest,
        placement: RuntimeSubagentPlacement,
        work: &RuntimeSubagentForkReadWork,
        snapshot: RuntimeSubagentForkSnapshot,
    ) -> Result<String> {
        work.check_owner(self)?;
        self.spawn_runtime_subagent_internal(
            Some(controller),
            spawn,
            placement,
            false,
            None,
            Some(snapshot),
            false,
            None,
        )
    }

    /// Creates a child subagent for already-authorized session-owned orchestration.
    #[cfg(test)]
    pub(crate) fn spawn_runtime_subagent_session_owned(
        &mut self,
        spawn: SubagentSpawnRequest,
        placement: RuntimeSubagentPlacement,
    ) -> Result<String> {
        self.spawn_runtime_subagent_session_owned_with_claim(spawn, placement, false)
    }

    pub(crate) fn spawn_runtime_subagent_session_owned_with_claim(
        &mut self,
        spawn: SubagentSpawnRequest,
        placement: RuntimeSubagentPlacement,
        budget_claimed: bool,
    ) -> Result<String> {
        self.spawn_runtime_subagent_internal(
            None,
            spawn,
            placement,
            false,
            None,
            None,
            budget_claimed,
            None,
        )
    }

    /// Creates a session-owned child from a worker-checked parent history prefix.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn spawn_runtime_subagent_session_owned_with_fork_snapshot(
        &mut self,
        spawn: SubagentSpawnRequest,
        placement: RuntimeSubagentPlacement,
        work: &RuntimeSubagentForkReadWork,
        snapshot: RuntimeSubagentForkSnapshot,
        persistent: Option<(String, String)>,
        budget_claimed: bool,
        route: Option<(
            &str,
            &crate::runtime::agent_state::RuntimeProviderPersistenceIssuance,
            mez_transcript_store::SubagentForkTargetLease,
        )>,
    ) -> Result<RuntimeSubagentSpawnProgress> {
        if pane_id_from_runtime_agent_id(&spawn.parent_agent_id)
            .is_none_or(|pane| pane.to_string() != work.parent_pane_id)
            || spawn.session_mode != mez_agent::SubagentSessionMode::Fork
        {
            return Err(MezError::invalid_state(
                "prepared fork does not match the requested parent and session mode",
            ));
        }
        work.check_owner(self)?;
        if let Some((turn_id, issuance, lease)) = route {
            let route = issuance
                .fork_spawn_route()
                .ok_or_else(|| MezError::conflict("ordered fork route is unavailable"))?;
            let source_matches = work
                .destination_store()
                .shares_handle_identity(&route.store)
                && work.storage_source().map(|(_, source)| source) == route.source.as_deref();
            let store_matches = self
                .agent_transcript_store()
                .is_some_and(|store| store.shares_handle_identity(&route.store));
            if !budget_claimed
                || !source_matches
                || !store_matches
                || route.source.as_deref().is_some_and(|source| {
                    self.persistence.bookkeeping_pending(source)
                        || self.persistence.bookkeeping_failure(source).is_some()
                })
                || self
                    .persistence
                    .bookkeeping_failure(work.parent_conversation())
                    .is_some()
                || route.store.conversation_uses_shared_namespace(&route.child)
                || self
                    .agent_shell_store()
                    .sessions()
                    .any(|session| session.session_id.eq_ignore_ascii_case(&route.child))
                || self.persistence.bookkeeping_failure(&route.child).is_some()
                || self
                    .persistence
                    .has_pending_transcript_entries(&route.child)
            {
                return Err(MezError::conflict(
                    "ordered fork child destination is not fresh",
                ));
            }
            let child = self.prepare_runtime_subagent_spawn(
                None,
                spawn,
                placement,
                false,
                persistent,
                Some(snapshot),
                budget_claimed,
            )?;
            return self.prepare_ordered_subagent_fork(child, turn_id, issuance, work, lease);
        }
        self.spawn_runtime_subagent_internal(
            None,
            spawn,
            placement,
            false,
            persistent,
            Some(snapshot),
            budget_claimed,
            None,
        )
        .map(RuntimeSubagentSpawnProgress::Complete)
    }

    /// Creates a reusable child owned by one durable parent conversation.
    #[cfg(test)]
    pub(crate) fn spawn_runtime_persistent_subagent_session_owned(
        &mut self,
        spawn: SubagentSpawnRequest,
        placement: RuntimeSubagentPlacement,
        parent_conversation_id: &str,
        objective: &str,
    ) -> Result<String> {
        self.spawn_runtime_persistent_subagent_session_owned_with_claim(
            spawn,
            placement,
            parent_conversation_id,
            objective,
            false,
        )
    }

    pub(crate) fn spawn_runtime_persistent_subagent_session_owned_with_claim(
        &mut self,
        spawn: SubagentSpawnRequest,
        placement: RuntimeSubagentPlacement,
        parent_conversation_id: &str,
        objective: &str,
        budget_claimed: bool,
    ) -> Result<String> {
        let objective = mez_agent::messaging::normalize_objective(objective)?;
        self.spawn_runtime_subagent_internal(
            None,
            spawn,
            placement,
            false,
            Some((parent_conversation_id.to_string(), objective)),
            None,
            budget_claimed,
            None,
        )
    }

    /// Creates a runtime-routed worker as the root of a fresh delegation tree.
    pub(crate) fn spawn_runtime_routed_subagent_session_owned(
        &mut self,
        spawn: SubagentSpawnRequest,
        placement: RuntimeSubagentPlacement,
    ) -> Result<String> {
        self.spawn_runtime_subagent_internal(None, spawn, placement, true, None, None, false, None)
    }

    /// Implements client-authenticated and session-owned subagent creation.
    #[allow(clippy::too_many_arguments)]
    fn spawn_runtime_subagent_internal(
        &mut self,
        controller: Option<&mez_core::ids::ClientId>,
        spawn: SubagentSpawnRequest,
        placement: RuntimeSubagentPlacement,
        routed_root: bool,
        persistent: Option<(String, String)>,
        prepared_fork_snapshot: Option<RuntimeSubagentForkSnapshot>,
        budget_claimed: bool,
        _ordinary: Option<()>,
    ) -> Result<String> {
        let child = self.prepare_runtime_subagent_spawn(
            controller,
            spawn,
            placement,
            routed_root,
            persistent,
            prepared_fork_snapshot,
            budget_claimed,
        )?;
        self.finish_runtime_subagent_spawn(controller, child, None)
    }

    /// Checks delegation authority and allocates a pane, without binding a conversation.
    #[allow(clippy::too_many_arguments)]
    fn prepare_runtime_subagent_spawn(
        &mut self,
        controller: Option<&mez_core::ids::ClientId>,
        mut spawn: SubagentSpawnRequest,
        placement: RuntimeSubagentPlacement,
        routed_root: bool,
        persistent: Option<(String, String)>,
        prepared_fork_snapshot: Option<RuntimeSubagentForkSnapshot>,
        budget_claimed: bool,
    ) -> Result<PreparedSubagentSpawn> {
        let profile = self
            .integration
            .subagent_profiles()
            .get(&spawn.requested_role)
            .cloned()
            .ok_or_else(|| MezError::invalid_args("unsupported subagent role"))?;
        if spawn.cooperation_mode_defaulted
            && let Some(mode) = profile.default_cooperation_mode
        {
            spawn.cooperation_mode = mode;
        }
        if spawn.read_scopes_defaulted
            && let Some(scopes) = &profile.default_read_scopes
        {
            spawn.read_scopes.clone_from(scopes);
            spawn.read_scopes_defaulted = false;
        }
        if spawn.write_scopes_defaulted
            && let Some(scopes) = &profile.default_write_scopes
        {
            spawn.write_scopes.clone_from(scopes);
            spawn.write_scopes_defaulted = false;
        }
        let read_scopes_requested = !spawn.read_scopes_defaulted;
        let write_scopes_requested = !spawn.write_scopes_defaulted;
        let parent_permission_policy = self.permission_policy_for_agent(&spawn.parent_agent_id);
        if let Some(preset) = profile.permission_preset
            && compare_permission_preset_authority(parent_permission_policy.preset, preset)
                == mez_agent::permissions::PermissionAuthorityChange::Broadening
        {
            return Err(MezError::forbidden(
                "subagent profile permission override cannot broaden parent policy",
            ));
        }
        if let Some(instructions) = profile.developer_instructions.as_deref() {
            spawn.task_prompt = format!(
                "{}\n\n[profile developer instructions]\n{}",
                spawn.task_prompt, instructions
            );
        }
        if self.subagent_lineage(&spawn.parent_agent_id).is_some()
            && !self.subagent_lineage_has_live_parent_authority(&spawn.parent_agent_id)
        {
            self.append_subagent_spawn_denial_audit(
                &spawn,
                "restored subagent lineage has no live parent authority for descendant delegation",
            );
            return Err(MezError::forbidden(
                "restored subagent lineage has no live parent authority for descendant delegation",
            ));
        }
        let parent_declaration = self.subagent_scope_declaration(&spawn.parent_agent_id);
        let inherited_sandbox_override =
            self.inherited_sandbox_override_for_child_agent(&spawn.parent_agent_id);
        let inherited_shell_mode =
            self.inherited_shell_mode_for_child_agent(&spawn.parent_agent_id);
        let requested_cooperation_mode = spawn.cooperation_mode;
        // Explicit user approval may only be recorded from genuine, already
        // granted authority: an authenticated primary caller recorded at parse
        // time, or a genuinely inherited approved unrestricted parent. A child's
        // requested mode and synthetic root filesystem bounds never mint it.
        if parent_declaration
            .as_ref()
            .is_some_and(|declaration| declaration.carries_approved_unrestricted_authority())
        {
            spawn.explicit_user_approval = true;
        }
        // Validate the requested or profile-defaulted mode against genuine
        // provenance before any capacity, pane, process, or lineage state exists.
        if requested_cooperation_mode == mez_agent::CooperationMode::Unrestricted
            && !spawn.explicit_user_approval
        {
            self.append_subagent_spawn_denial_audit(
                &spawn,
                "unrestricted subagent writes require explicit user approval",
            );
            return Err(MezError::forbidden(
                "unrestricted subagent writes require explicit user approval",
            ));
        }
        if let Some(declaration) = parent_declaration.as_ref() {
            // A scoped parent's genuine mode is the child's bound; the requested
            // unrestricted mode is only legal above after explicit approval.
            spawn.cooperation_mode =
                if requested_cooperation_mode == mez_agent::CooperationMode::Unrestricted {
                    mez_agent::CooperationMode::Unrestricted
                } else {
                    declaration.cooperation_mode
                };
        }
        // Cooperation and approval are independent of path resolution. Refuse
        // an inherited unrestricted mode before touching any path declarations.
        if spawn.requires_user_approval() && !spawn.explicit_user_approval {
            let message = "unrestricted subagent writes require explicit user approval";
            self.append_subagent_spawn_denial_audit(&spawn, message);
            return Err(MezError::forbidden(message));
        }
        let parent_pane = pane_id_from_runtime_agent_id(&spawn.parent_agent_id)
            .ok_or_else(|| MezError::invalid_args("subagent parent agent id is invalid"))?;
        let scope_mode = crate::runtime::config::filesystem_scope_mode(
            &self.sandbox_config_for_pane(parent_pane.as_str()),
            &parent_permission_policy,
        );
        let child_start_directory = if !scope_mode.filters_paths() {
            // Keep cooperation mode and approval provenance, but do not turn
            // dormant path lists into coordination or execution authority.
            spawn.read_scopes.clear();
            spawn.write_scopes.clear();
            self.agent_effective_working_directory(parent_pane.as_str())
        } else {
            let cwd = self.qualified_subagent_scope_directory(parent_pane.as_str())?;
            let maximum = self.effective_host_path_scopes(
                parent_pane.as_str(),
                &cwd,
                parent_declaration.as_ref(),
            )?;
            let requested = host_resolved_path_scopes(
                &cwd,
                &[],
                &[],
                &spawn
                    .read_scopes
                    .iter()
                    .chain(&spawn.write_scopes)
                    .cloned()
                    .collect::<Vec<_>>(),
            )?;
            let narrow = |inherited: &[String], declared: &[String], explicit| {
                if explicit {
                    let paths = declared
                        .iter()
                        .map(|path| requested.path_evidence[path].canonical_path.clone())
                        .collect::<Vec<_>>();
                    narrow_subagent_scope_paths(inherited, &paths)
                } else {
                    inherited.to_vec()
                }
            };
            spawn.read_scopes = narrow(
                &maximum.read_scopes,
                &spawn.read_scopes,
                read_scopes_requested,
            );
            spawn.write_scopes = narrow(
                &maximum.write_scopes,
                &spawn.write_scopes,
                write_scopes_requested,
            );
            // Every writable projection is also readable. Clip writes to the
            // effective read axis instead of promoting reads past its ceiling.
            spawn.write_scopes =
                narrow_subagent_scope_paths(&spawn.read_scopes, &spawn.write_scopes);
            if spawn.cooperation_mode == mez_agent::CooperationMode::ExploreOnly {
                spawn.write_scopes.clear();
            }
            // A missing output can remain a grant only on the write axis.
            // Dropping that write must not make unrelated existing reads fail.
            let mut reads = Vec::new();
            for path in spawn.read_scopes {
                if spawn.write_scopes.contains(&path) {
                    reads.push(path);
                } else {
                    let evidence = crate::security::filesystem::resolve_host_path(&cwd, &path)?;
                    if evidence.canonical_path != path {
                        return Err(MezError::conflict(
                            "delegated read path changed during scope resolution",
                        ));
                    }
                    if evidence.kind == mez_agent::permissions::ResolvedPathKind::Existing {
                        reads.push(path);
                    }
                }
            }
            spawn.read_scopes = reads;
            Some(cwd)
        };
        if let Err(error) = spawn.validate() {
            // Every spawn denial is audited exactly once, before any child
            // state exists. This covers a scoped parent whose declared mode
            // forces the child to unrestricted without genuine approval
            // provenance, which the explicit requested-mode check above cannot
            // see.
            if error.kind() == mez_agent::SubagentContractErrorKind::Forbidden {
                self.append_subagent_spawn_denial_audit(&spawn, error.message());
            }
            return Err(error.into());
        }
        let mut child_lineage =
            self.validate_subagent_spawn_capacity(&spawn.parent_agent_id, routed_root)?;
        let parent_allowed_actions =
            self.frozen_subagent_parent_allowed_actions(&spawn.parent_agent_id)?;
        // Reserve the original binding before child side effects. Reservation
        // is not authority; only the final successful return commits it.
        let cleanup_parent = self.prepare_fresh_subagent_cleanup_parent(&spawn.parent_agent_id)?;
        let initial_selection = match (
            spawn.initial_model_size.as_deref(),
            spawn.initial_reasoning_effort.as_deref(),
        ) {
            (Some(size), Some(reasoning_effort)) => {
                Some(self.runtime_explicit_auto_sizing_selection_from_catalog(
                    &parent_allowed_actions,
                    size,
                    reasoning_effort,
                )?)
            }
            (None, None) => None,
            _ => {
                return Err(MezError::invalid_args(
                    "subagent initial size and reasoning effort must be provided together",
                ));
            }
        };
        let child_allowed_actions = self.derive_subagent_allowed_actions(
            &spawn.parent_agent_id,
            &profile,
            child_lineage.depth,
        )?;
        let parent_project_scope =
            pane_id_from_runtime_agent_id(&spawn.parent_agent_id).and_then(|pane_id| {
                self.agent_shell_store()
                    .get(pane_id.as_str())
                    .and_then(|session| session.project_scope.clone())
            });
        if let Some(profile_name) = profile.model_profile.as_deref() {
            self.provider_registry().resolve_profile(profile_name)?;
        }
        let fork_snapshot = if spawn.session_mode == mez_agent::SubagentSessionMode::Fork {
            Some(match prepared_fork_snapshot {
                Some(snapshot) => snapshot,
                None => self.capture_subagent_fork_snapshot(&spawn.parent_agent_id)?,
            })
        } else if prepared_fork_snapshot.is_some() {
            return Err(MezError::invalid_state(
                "non-fork spawn received a fork snapshot",
            ));
        } else {
            None
        };
        let requested_window_name = match &placement {
            RuntimeSubagentPlacement::NewWindow { name, .. } => Some(name.as_str()),
            RuntimeSubagentPlacement::NewPane { .. } => None,
        };
        spawn.placement = "new-window".to_string();
        let child_startup_mode =
            inherited_shell_mode.unwrap_or_else(|| self.agent_default_shell_mode());
        let started = self.spawn_subagent_pane_in_parent_group(
            controller,
            &spawn,
            requested_window_name,
            child_start_directory.as_deref(),
            child_startup_mode,
            budget_claimed,
        )?;
        let child_agent_id = format!("agent-{}", started.pane_id);
        let child_display_name = self.resolve_subagent_display_name(&child_agent_id);
        child_lineage.display_name = child_display_name.clone();
        child_lineage.terminal = profile.terminal;
        if routed_root {
            child_lineage.root_agent_id = child_agent_id.clone();
        }
        let current_directory = child_start_directory
            .or_else(|| self.pane_current_working_directory(&started.pane_id))
            .map(|path| path.to_string_lossy().to_string())
            .unwrap_or_else(|| ".".to_string());
        // The child declaration records the provenance that actually authorized
        // its mode so later descendants inherit approval only when it was real.
        let child_scope = SubagentScopeDeclaration {
            cooperation_mode: spawn.cooperation_mode,
            approval_provenance: if spawn.explicit_user_approval {
                SubagentApprovalProvenance::ExplicitUserApproval
            } else {
                SubagentApprovalProvenance::Requested
            },
            current_directory: current_directory.clone(),
            read_scopes: spawn.read_scopes.clone(),
            write_scopes: spawn.write_scopes.clone(),
            permission_preset: profile.permission_preset.or_else(|| {
                parent_declaration
                    .as_ref()
                    .and_then(|declaration| declaration.permission_preset)
            }),
        };
        Ok(PreparedSubagentSpawn {
            spawn,
            started,
            child_lineage,
            child_scope,
            child_allowed_actions,
            cleanup_parent,
            initial_selection,
            parent_project_scope,
            inherited_sandbox_override,
            inherited_shell_mode,
            persistent,
            fork_snapshot,
            role_model_profile: profile.model_profile,
            budget_claimed,
            routed_root,
        })
    }

    /// Installs the child binding and activates it only after ordered publication.
    fn finish_runtime_subagent_spawn(
        &mut self,
        controller: Option<&mez_core::ids::ClientId>,
        child: PreparedSubagentSpawn,
        published: Option<ordered_fork::PublishedForkChild>,
    ) -> Result<String> {
        let PreparedSubagentSpawn {
            spawn,
            started,
            child_lineage,
            child_scope,
            child_allowed_actions,
            cleanup_parent,
            initial_selection,
            parent_project_scope,
            inherited_sandbox_override,
            inherited_shell_mode,
            persistent,
            fork_snapshot,
            role_model_profile,
            budget_claimed,
            routed_root,
        } = child;
        let child_agent_id = format!("agent-{}", started.pane_id);
        let child_display_name = child_lineage.display_name.clone();
        let origin = crate::runtime::PaneCloseLifecycleOrigin::for_spawn(budget_claimed);
        let ordered = published.is_some();
        let cleanup = |service: &mut Self, turn_id: Option<&str>| {
            service.cleanup_failed_subagent_spawn_with_origin(
                controller,
                &started.pane_id,
                &child_agent_id,
                turn_id,
                origin,
                !ordered,
            )
        };
        if let Err(error) = self.apply_subagent_display_titles(
            controller,
            &started.window_id,
            &started.pane_id,
            &child_display_name,
        ) {
            cleanup(self, None);
            return Err(error);
        }
        self.set_subagent_lineage(child_agent_id.clone(), child_lineage);
        self.set_subagent_scope_declaration(child_agent_id.clone(), child_scope.clone());
        if let Some(sandbox_config) = inherited_sandbox_override {
            self.integration
                .set_pane_sandbox_override(&started.pane_id, Some(sandbox_config));
        }
        if let Some(shell_mode) = inherited_shell_mode {
            self.set_agent_shell_mode_override(&started.pane_id, Some(shell_mode));
        }
        self.set_agent_planning_enabled(
            &started.pane_id,
            self.agent_planning_enabled(
                spawn
                    .parent_agent_id
                    .strip_prefix("agent-")
                    .unwrap_or(&spawn.parent_agent_id),
            ),
        );
        let child_conversation_id = (|| -> Result<String> {
            let shell = self.agent_shell_store_mut();
            let default = shell.enter_or_resume(&started.pane_id)?.session_id.clone();
            if let Some(child) = &published {
                shell.bind_subagent_conversation_with_lineage(
                    &started.pane_id,
                    &child.conversation,
                    child.entries,
                    child.prompt_cache_lineage.clone(),
                )?;
                Ok(child.conversation.clone())
            } else {
                Ok(default)
            }
        })()
        .inspect_err(|_| {
            cleanup(self, None);
        })?;
        if let Some(project_scope) = parent_project_scope
            && let Err(error) = self
                .agent_shell_store_mut()
                .install_project_scope(&started.pane_id, project_scope)
        {
            cleanup(self, None);
            return Err(error.into());
        }
        let now_ms = current_unix_seconds().saturating_mul(1000);
        let child_identity = match self.ensure_runtime_message_identity(
            &child_agent_id,
            None,
            &spawn.requested_role,
            &[
                "agent-harness",
                "subagent",
                runtime_cooperation_mode_name(spawn.cooperation_mode),
            ],
            now_ms,
        ) {
            Ok(identity) => identity,
            Err(error) => {
                cleanup(self, None);
                return Err(error);
            }
        };
        let child_batch = match fork_snapshot
            .as_ref()
            .filter(|_| !ordered)
            .map(|snapshot| {
                snapshot.child_batch(
                    &child_conversation_id,
                    &started.pane_id,
                    current_unix_seconds().max(1),
                )
            })
            .transpose()
        {
            Ok(batch) => batch.flatten(),
            Err(error) => {
                cleanup(self, None);
                return Err(error);
            }
        };
        // Child rows are validated contiguous from one, with a zero-boundary
        // inherited prefix. This is a physical row count, never model blocks.
        let child_transcript_entries = child_batch
            .as_ref()
            .map_or(0, |batch| batch.entries().len() as u64);
        let captured_history = child_batch
            .as_ref()
            .filter(|batch| batch.has_initial_authority())
            .map(|batch| {
                fork_source::child_history(
                    &started.pane_id,
                    batch,
                    self.persistence.cloned_transcript_store(),
                )
            })
            .transpose()
            .inspect_err(|_| {
                cleanup(self, None);
            })?;
        let captured_history = published
            .as_ref()
            .and_then(|child| child.history.clone())
            .or(captured_history);
        let child_prompt_cache_lineage_id = fork_snapshot
            .as_ref()
            .map(|snapshot| snapshot.prompt_cache_lineage_id.clone());
        if !ordered
            && let Err(error) = self
                .agent_shell_store_mut()
                .bind_subagent_conversation_with_lineage(
                    &started.pane_id,
                    child_conversation_id.clone(),
                    child_transcript_entries,
                    child_prompt_cache_lineage_id,
                )
        {
            cleanup(self, None);
            return Err(error.into());
        }
        if let Err(error) = self
            .agent_shell_store_mut()
            .restore_allowed_actions(&started.pane_id, child_allowed_actions.clone())
        {
            cleanup(self, None);
            return Err(error.into());
        }
        let budget_inheritance =
            self.capture_runtime_budget_spawn_inheritance(&spawn.parent_agent_id, &started.pane_id);
        if let Err(error) = budget_inheritance {
            cleanup(self, None);
            return Err(error);
        }
        // Routed roots are rebound to ephemeral conversations by their
        // workflow controller. Their depth-zero runtime lineage is transient,
        // so it must not become a durable child contract that restore could
        // later treat as an ordinary delegated authority edge.
        if !routed_root && !ordered {
            let lineage = mez_agent::SubagentSessionLineage {
                parent_agent_id: spawn.parent_agent_id.clone(),
                root_agent_id: self
                    .subagent_lineage(&child_agent_id)
                    .map(|lineage| lineage.root_agent_id.clone())
                    .unwrap_or_else(|| child_agent_id.clone()),
                depth: self
                    .subagent_lineage(&child_agent_id)
                    .map(|lineage| lineage.depth)
                    .unwrap_or(0),
                display_name: child_display_name.clone(),
                terminal: self
                    .subagent_lineage(&child_agent_id)
                    .is_some_and(|lineage| lineage.terminal),
            };
            let contract_result = match (self.persistence.cloned_transcript_store(), &persistent) {
                (Some(store), Some((parent_conversation_id, objective))) => store
                    .save_persistent_subagent_conversation_contract(
                        &child_conversation_id,
                        lineage,
                        child_allowed_actions.clone(),
                        parent_conversation_id,
                        objective,
                        child_scope.clone(),
                    )
                    .map_err(MezError::from),
                (Some(store), None) => store
                    .save_subagent_conversation_contract(
                        &child_conversation_id,
                        lineage,
                        child_allowed_actions.clone(),
                    )
                    .map_err(MezError::from),
                (None, Some(_)) => Err(MezError::invalid_state(
                    "persistent subagent spawn requires transcript persistence",
                )),
                (None, None) => Ok(()),
            };
            if let Err(error) = contract_result {
                cleanup(self, None);
                return Err(error);
            }
        }
        // Restrictive child identity is durable before any initial journal or
        // history can survive failure. Uncertain recovery must never expose an
        // unclassified root conversation with broader default authority.
        let history_result = child_batch
            .as_ref()
            .map_or(Ok(()), |batch| self.persist_subagent_fork_snapshot(batch));
        if let Err(error) = history_result {
            let retained = cleanup(self, None);
            if retained {
                return Err(MezError::new(
                    error.kind(),
                    format!(
                        "initial fork history {child_conversation_id} retained for checked recovery: {}",
                        error.message()
                    ),
                ));
            }
            return Err(error);
        }
        if let Some((parent_conversation_id, objective)) = persistent.as_ref() {
            let message_setup = self
                .control
                .message_service_mut()
                .update_agent_objective(&child_identity.agent_id, Some(objective), now_ms)
                .and_then(|_| {
                    if self
                        .control
                        .message_service()
                        .subscription(&child_identity.agent_id)
                        .is_none()
                    {
                        self.control
                            .message_service_mut()
                            .subscribe_from_retained_start(&child_identity.agent_id)?;
                    }
                    Ok(())
                });
            if let Err(error) = message_setup {
                cleanup(self, None);
                return Err(error.into());
            }
            self.set_persistent_subagent(
                child_agent_id.clone(),
                crate::runtime::RuntimePersistentSubagent {
                    conversation_id: child_conversation_id.clone(),
                    parent_agent_id: spawn.parent_agent_id.clone(),
                    parent_conversation_id: parent_conversation_id.clone(),
                    objective: objective.clone(),
                    close_authority_revoked: false,
                },
            );
        }
        #[cfg(test)]
        if self.take_subagent_spawn_after_fork_persistence_failure_for_tests() {
            cleanup(self, None);
            return Err(MezError::invalid_state(
                "injected subagent failure after fork persistence",
            ));
        }
        // An explicit spawn size/reasoning pair is the child's durable model
        // identity: later turns resolve this agent-scoped profile instead of
        // reverting to the role or inherited parent profile. The generated
        // profile name keeps the selected target profile and the requested
        // reasoning level together, so both survive beyond the initial turn.
        // Without an explicit pair, the previous role-then-parent inheritance
        // order still applies.
        let child_model = match published {
            Some(child) => child.model.map(|name| (name, None)),
            None => self
                .prepare_subagent_model_identity(
                    &spawn.parent_agent_id,
                    initial_selection.as_ref(),
                    role_model_profile,
                )
                .inspect_err(|_| {
                    cleanup(self, None);
                })?,
        };
        if let Some((profile_name, selection)) = child_model {
            if !ordered
                && let Some(store) = self.persistence.cloned_transcript_store()
                && let Err(error) = store.save_conversation_model_identity(
                    &child_conversation_id,
                    &profile_name,
                    selection.as_ref(),
                )
            {
                cleanup(self, None);
                return Err(error.into());
            }
            self.integration
                .model_profile_overrides_mut()
                .agent_profiles
                .insert(child_agent_id.clone(), profile_name);
        }
        if let Some(enabled) = self.inherited_routing_for_child_agent(&spawn.parent_agent_id) {
            self.set_agent_routing_override(&started.pane_id, Some(enabled));
        }
        if let Some(auto_sizing) =
            self.inherited_auto_sizing_for_child_agent(&spawn.parent_agent_id)
        {
            self.set_agent_auto_sizing_override(&started.pane_id, Some(auto_sizing));
        }
        self.activate_spawned_subagent(
            controller,
            spawn,
            started,
            child_display_name,
            child_allowed_actions,
            cleanup_parent,
            initial_selection,
            captured_history,
            budget_claimed,
            ordered,
        )
    }

    /// Captures the durable model identity without writing conversation metadata.
    fn prepare_subagent_model_identity(
        &mut self,
        parent: &str,
        initial_selection: Option<&mez_agent::AutoSizingSelection>,
        role_model_profile: Option<String>,
    ) -> Result<Option<ordered_fork::ForkModelIdentity>> {
        let profile_name = match initial_selection {
            Some(selection) => Some(self.insert_runtime_generated_model_profile(
                &selection.selected_profile_name,
                selection.selected_profile.clone(),
            )?),
            None => {
                role_model_profile.or_else(|| self.inherited_model_profile_for_child_agent(parent))
            }
        };
        Ok(profile_name.map(|profile_name| {
            // Only a name this process registered from a runtime selection carries
            // a selection. A configured profile must keep resolving from
            // configuration, so removing it later degrades to the documented
            // fallback instead of being re-materialized from a stale capture. The
            // marker covers an inherited generated name too, which the previous
            // branch-based rule captured without its selection.
            let runtime_generated = self
                .integration
                .model_profile_overrides()
                .runtime_generated_profiles
                .contains(&profile_name);
            let selection = if runtime_generated {
                self.provider_registry()
                    .profile(&profile_name)
                    .map(
                        |profile| crate::storage::transcript::AgentModelProfileSelection {
                            provider: profile.provider.clone(),
                            model: profile.model.clone(),
                            reasoning_profile: profile.reasoning_profile.clone(),
                            latency_preference: profile.latency_preference.clone(),
                            provider_options: profile.provider_options.clone(),
                            capabilities: profile
                                .provider_options
                                .get("model_capabilities")
                                .map(|value| value.split(',').map(ToOwned::to_owned).collect()),
                            model_capabilities: Some(profile.model_capabilities.clone()),
                            multimodal_required: Some(profile.multimodal_required),
                            safety_tier: profile.safety_tier.clone(),
                        },
                    )
            } else {
                None
            };
            (profile_name, selection)
        }))
    }

    /// Starts presentation and the optional initial task for the admitted child.
    #[allow(clippy::too_many_arguments)]
    fn activate_spawned_subagent(
        &mut self,
        controller: Option<&mez_core::ids::ClientId>,
        spawn: SubagentSpawnRequest,
        started: PaneProcessStart,
        child_display_name: String,
        child_allowed_actions: AllowedActionSet,
        cleanup_parent: crate::runtime::agent::RuntimePreparedCleanupParent,
        initial_selection: Option<mez_agent::AutoSizingSelection>,
        captured_history: Option<super::RuntimeAgentTranscriptContext>,
        budget_claimed: bool,
        ordered: bool,
    ) -> Result<String> {
        let child_agent_id = format!("agent-{}", started.pane_id);
        let origin = crate::runtime::PaneCloseLifecycleOrigin::for_spawn(budget_claimed);
        let cleanup = |service: &mut Self, turn_id: Option<&str>| {
            service.cleanup_failed_subagent_spawn_with_origin(
                controller,
                &started.pane_id,
                &child_agent_id,
                turn_id,
                origin,
                !ordered,
            )
        };
        if let Err(error) = self.enter_runtime_owned_agent_mode_for_pane(&started.pane_id, origin) {
            cleanup(self, None);
            return Err(error);
        }
        let child_allowed_action_names =
            serde_json::to_string(&child_allowed_actions.action_type_names()).map_err(|error| {
                MezError::invalid_state(format!(
                    "subagent action catalog diagnostics JSON encoding failed: {error}"
                ))
            })?;
        let child_action_schema_digest =
            mez_agent::provider_neutral_schema_digest(&child_allowed_actions);
        if spawn.skip_initial_turn {
            if let Err(error) = self.append_lifecycle_event(
                EventKind::AgentStatus,
                format!(
                    r#"{{"parent_agent_id":"{}","child_agent_id":"{}","child_display_name":"{}","pane_id":"{}","role":"{}","cooperation_mode":"{}","session":"{}","turn_id":null,"allowed_actions":{},"action_schema_digest":"{}"}}"#,
                    json_escape(&spawn.parent_agent_id),
                    json_escape(&child_agent_id),
                    json_escape(&child_display_name),
                    json_escape(&started.pane_id),
                    json_escape(&spawn.requested_role),
                    runtime_cooperation_mode_name(spawn.cooperation_mode),
                    spawn.session_mode.as_str(),
                    child_allowed_action_names,
                    json_escape(&child_action_schema_digest),
                ),
            ) {
                cleanup(self, None);
                return Err(error);
            }
            if let Err(error) = self.append_subagent_spawn_audit(
                &spawn,
                &child_agent_id,
                &started.pane_id,
                &child_allowed_actions,
            ) {
                cleanup(self, None);
                return Err(error);
            }
            let (window, pane) = match runtime_pane_by_id(&self.session, started.pane_id.as_str()) {
                Ok(result) => result,
                Err(error) => {
                    cleanup(self, None);
                    return Err(error);
                }
            };
            let response = format!(
                r#"{{"agent":{},"pane":{},"turn":null,"allowed_actions":{},"action_schema_digest":"{}"}}"#,
                runtime_subagent_state_json(
                    &self.session,
                    pane,
                    &child_agent_id,
                    &child_display_name,
                    &spawn,
                    None as Option<&RuntimeAgentPromptTurnStart>,
                    RuntimeSubagentModelProfiles {
                        model_profile: self
                            .integration
                            .model_profile_overrides()
                            .agent_profiles
                            .get(child_agent_id.as_str())
                            .map(String::as_str),
                        initial_model_profile: initial_selection
                            .as_ref()
                            .map(|selection| selection.selected_profile_name.as_str()),
                    },
                ),
                self.runtime_control_pane_state_json(window, pane),
                child_allowed_action_names,
                json_escape(&child_action_schema_digest),
            );
            if let Err(error) =
                self.commit_fresh_subagent_cleanup_ownership(cleanup_parent, &child_agent_id)
            {
                cleanup(self, None);
                return Err(error);
            }
            return Ok(response);
        }
        if let Err(error) =
            self.append_agent_parent_prompt_to_terminal_buffer(&started.pane_id, &spawn.task_prompt)
        {
            cleanup(self, None);
            return Err(error);
        }
        let initial_model_profile = initial_selection
            .as_ref()
            .map(|selection| selection.selected_profile_name.clone());
        let started_turn = self.start_spawned_agent_prompt_turn(
            &started.pane_id,
            &spawn.task_prompt,
            runtime_cooperation_mode_name(spawn.cooperation_mode).to_string(),
            initial_selection,
            captured_history,
            budget_claimed,
        );
        let turn = match started_turn {
            Ok(turn) => turn,
            Err(error) => {
                cleanup(self, None);
                return Err(error);
            }
        };
        if let Err(error) =
            self.enqueue_subagent_initial_task_status(RuntimeSubagentInitialTaskStatus {
                parent_agent_id: &spawn.parent_agent_id,
                child_agent_id: &child_agent_id,
                child_display_name: &child_display_name,
                role: &spawn.requested_role,
                cooperation_mode: runtime_cooperation_mode_name(spawn.cooperation_mode),
                turn_id: &turn.turn_id,
                task_prompt: &spawn.task_prompt,
            })
        {
            cleanup(self, Some(&turn.turn_id));
            return Err(error);
        }
        self.set_subagent_task_parent(turn.turn_id.clone(), spawn.parent_agent_id.clone());
        if let Err(error) = self.append_lifecycle_event(
            EventKind::AgentStatus,
            format!(
                r#"{{"parent_agent_id":"{}","child_agent_id":"{}","child_display_name":"{}","pane_id":"{}","role":"{}","cooperation_mode":"{}","session":"{}","turn_id":"{}","allowed_actions":{},"action_schema_digest":"{}"}}"#,
                json_escape(&spawn.parent_agent_id),
                json_escape(&child_agent_id),
                json_escape(&child_display_name),
                json_escape(&started.pane_id),
                json_escape(&spawn.requested_role),
                runtime_cooperation_mode_name(spawn.cooperation_mode),
                spawn.session_mode.as_str(),
                json_escape(&turn.turn_id),
                child_allowed_action_names,
                json_escape(&child_action_schema_digest),
            ),
        ) {
            cleanup(self, Some(&turn.turn_id));
            return Err(error);
        }
        if let Err(error) = self.append_subagent_spawn_audit(
            &spawn,
            &child_agent_id,
            &started.pane_id,
            &child_allowed_actions,
        ) {
            cleanup(self, Some(&turn.turn_id));
            return Err(error);
        }
        let (window, pane) = match runtime_pane_by_id(&self.session, started.pane_id.as_str()) {
            Ok(result) => result,
            Err(error) => {
                cleanup(self, Some(&turn.turn_id));
                return Err(error);
            }
        };
        let response = format!(
            r#"{{"agent":{},"pane":{},"turn":{},"allowed_actions":{},"action_schema_digest":"{}"}}"#,
            runtime_subagent_state_json(
                &self.session,
                pane,
                &child_agent_id,
                &child_display_name,
                &spawn,
                Some(&turn),
                RuntimeSubagentModelProfiles {
                    model_profile: self
                        .integration
                        .model_profile_overrides()
                        .agent_profiles
                        .get(child_agent_id.as_str())
                        .map(String::as_str),
                    initial_model_profile: initial_model_profile.as_deref(),
                },
            ),
            self.runtime_control_pane_state_json(window, pane),
            runtime_agent_turn_state_json(&turn),
            child_allowed_action_names,
            json_escape(&child_action_schema_digest),
        );
        if let Err(error) =
            self.commit_fresh_subagent_cleanup_ownership(cleanup_parent, &child_agent_id)
        {
            cleanup(self, Some(&turn.turn_id));
            return Err(error);
        }
        Ok(response)
    }

    /// Creates or reuses an unfocused subagent window in the parent's group.
    ///
    /// Subagents are isolated from the controller pane by always running in
    /// windows marked as subagent buckets. Each bucket uses a self-rebalancing
    /// even layout chosen from its geometry and accepts panes until the
    /// configured per-window limit or useful pane-size floor is reached, at
    /// which point a new bucket window is created in the same group.
    fn spawn_subagent_pane_in_parent_group(
        &mut self,
        controller: Option<&mez_core::ids::ClientId>,
        spawn: &SubagentSpawnRequest,
        requested_window_name: Option<&str>,
        start_directory: Option<&Path>,
        startup_mode: crate::runtime::config::ShellMode,
        budget_claimed: bool,
    ) -> Result<PaneProcessStart> {
        self.prune_subagent_window_ids();
        let group_id = self.subagent_parent_group_id(&spawn.parent_agent_id)?;
        if let Some((window_id, layout)) = self.available_subagent_window_in_group(&group_id) {
            if let Some(controller) = controller {
                self.session
                    .set_window_layout_policy(controller, &window_id, layout.policy)?;
                return self.split_pane_in_window_with_process(
                    controller,
                    &window_id,
                    layout.split_direction,
                    true,
                    start_directory,
                    crate::runtime::processes::RuntimePaneProcessPurpose::AgentOwned {
                        shell_mode: startup_mode,
                    },
                );
            }
            self.session
                .set_window_layout_policy_session_owned(&window_id, layout.policy)?;
            return self.split_pane_in_window_with_process_session_owned(
                &window_id,
                layout.split_direction,
                true,
                start_directory,
                crate::runtime::processes::RuntimePaneProcessPurpose::AgentOwned {
                    shell_mode: startup_mode,
                },
                budget_claimed,
            );
        }

        let layout =
            runtime_subagent_bucket_layout(self.session.authoritative_size, 1).unwrap_or_default();
        let generated_window_name = requested_window_name
            .filter(|name| !name.trim().is_empty() && *name != "agent")
            .map(ToOwned::to_owned)
            .is_none();
        let name = requested_window_name
            .filter(|name| !name.trim().is_empty() && *name != "agent")
            .map(ToOwned::to_owned)
            .unwrap_or_else(|| self.next_subagent_window_name(&group_id));
        let started = if let Some(controller) = controller {
            self.create_unfocused_window_in_group_with_pane_process(
                controller,
                &group_id,
                name,
                layout.policy,
                start_directory,
                crate::runtime::processes::RuntimePaneProcessPurpose::AgentOwned {
                    shell_mode: startup_mode,
                },
            )?
        } else {
            self.create_unfocused_window_in_group_with_pane_process_session_owned(
                &group_id,
                name,
                layout.policy,
                start_directory,
                crate::runtime::processes::RuntimePaneProcessPurpose::AgentOwned {
                    shell_mode: startup_mode,
                },
                budget_claimed,
            )?
        };
        if generated_window_name {
            if let Some(controller) = controller {
                self.session
                    .mark_window_name_generated(controller, &started.window_id)?;
            } else {
                self.session
                    .mark_window_name_generated_session_owned(&started.window_id)?;
            }
        }
        self.mark_subagent_window(started.window_id.to_string());
        Ok(started)
    }

    /// Applies human-readable display titles to the spawned pane and bucket.
    fn apply_subagent_display_titles(
        &mut self,
        controller: Option<&mez_core::ids::ClientId>,
        window_id: &str,
        pane_id: &str,
        display_name: &str,
    ) -> Result<()> {
        self.session
            .set_pane_title_explicit(pane_id, display_name)?;
        self.mark_subagent_window(window_id.to_string());
        self.refresh_subagent_window_names_internal(controller)
    }

    /// Refreshes generated names for all live subagent bucket windows.
    pub(crate) fn refresh_subagent_window_names(
        &mut self,
        controller: &mez_core::ids::ClientId,
    ) -> Result<()> {
        self.refresh_subagent_window_names_internal(Some(controller))
    }

    /// Refreshes generated subagent window names for session-owned orchestration.
    fn refresh_subagent_window_names_internal(
        &mut self,
        controller: Option<&mez_core::ids::ClientId>,
    ) -> Result<()> {
        self.prune_subagent_window_ids();
        let window_ids = self.subagent_window_ids();
        for window_id in window_ids {
            let Some(name) = self.subagent_bucket_window_display_name(&window_id) else {
                continue;
            };
            if self.session.windows().iter().any(|window| {
                window.id.as_str() == window_id
                    && (window.has_explicit_name() || window.name == name)
            }) {
                continue;
            }
            if let Some(controller) = controller {
                self.session
                    .rename_window_generated(controller, window_id.as_str(), name)?;
            } else {
                self.session
                    .rename_window_generated_session_owned(window_id.as_str(), name)?;
            }
        }
        Ok(())
    }

    /// Repairs generated bucket titles after a pane has left session membership.
    ///
    /// Removal reconciliation may no longer have the pane's former window id,
    /// so reuse the bounded reserved-bucket scan. Only changed generated names
    /// are committed; deleted windows are pruned and explicit names preserved.
    /// Session-owned rename needs no attached controller. This is presentation
    /// repair only: callers must not repeat committed close effects on failure.
    /// Rename has no external I/O: errors indicate an internal window lookup
    /// invariant violation, not failure of the already committed pane removal.
    pub(crate) fn refresh_subagent_window_names_after_pane_removal(&mut self) -> Result<()> {
        self.refresh_subagent_window_names_internal(None)
    }

    /// Builds a compact window name from the display names of its subagent panes.
    fn subagent_bucket_window_display_name(&self, window_id: &str) -> Option<String> {
        let window = self
            .session
            .windows()
            .iter()
            .find(|window| window.id.as_str() == window_id)?;
        let pane_names = window
            .panes()
            .iter()
            .filter_map(|pane| {
                let agent_id = format!("agent-{}", pane.id);
                self.subagent_lineage(&agent_id)
                    .map(|lineage| lineage.display_name.trim())
                    .filter(|display_name| !display_name.is_empty())
                    .or_else(|| {
                        let title = pane.title.trim();
                        (!title.is_empty() && title != "shell").then_some(title)
                    })
            })
            .collect::<Vec<_>>();
        if pane_names.is_empty() {
            return Some("subagents".to_string());
        }
        let visible = pane_names.iter().take(3).copied().collect::<Vec<_>>();
        let mut name = visible.join("/");
        if pane_names.len() > visible.len() {
            name.push_str(&format!("+{}", pane_names.len() - visible.len()));
        }
        Some(name)
    }

    /// A local child cannot inherit a foreign pane's path names as host grants.
    /// Use owned native navigation or the live pane root's cwd, never cached
    /// foreground metadata. Resolve without injecting input or probing a backend.
    fn qualified_subagent_scope_directory(&self, pane: &str) -> Result<PathBuf> {
        let pid = self
            .primary_pid_for_live_pane_process(pane)
            .ok_or_else(|| {
                MezError::conflict("confined delegation requires a live parent pane process")
            })?;
        let lifetime = mez_mux::process::process_start_token_for_pid(pid).ok_or_else(|| {
            MezError::conflict("confined delegation requires a qualified parent process lifetime")
        })?;
        if self.pane_has_foreign_shell_boundary(pane)
            || (self.effective_agent_shell_mode_for_pane(pane)
                != crate::runtime::config::ShellMode::Native
                && !self
                    .pane_foreground_process_group_observation(pane)
                    .0
                    .is_some_and(|group| {
                        group == pid || group == self.pane_primary_process_group_id(pane, pid)
                    }))
        {
            return Err(MezError::conflict(
                "cannot delegate local filesystem grants from a foreign or unqualified pane",
            ));
        }
        #[cfg(target_os = "linux")]
        {
            use std::os::unix::fs::MetadataExt;
            // Matching the mount namespace alone does not exclude chroot.
            for entry in ["ns/mnt", "root"] {
                let identity = |owner: &str| -> std::io::Result<_> {
                    let metadata = std::fs::metadata(format!("/proc/{owner}/{entry}"))?;
                    Ok((metadata.dev(), metadata.ino()))
                };
                if !matches!((identity("self"), identity(&pid.to_string())), (Ok(host), Ok(parent)) if host == parent)
                {
                    return Err(MezError::conflict(
                        "parent pane filesystem does not match the local delegation resolver",
                    ));
                }
            }
        }
        let cwd = self
            .native_agent_working_directory(pane)
            .map(Path::to_path_buf)
            .or_else(|| mez_mux::process::current_working_directory_for_pid(pid))
            .ok_or_else(|| MezError::conflict("parent pane working directory is unavailable"))?;
        let physical = cwd.canonicalize().map_err(|error| {
            MezError::conflict(format!(
                "cannot resolve parent pane working directory: {error}"
            ))
        })?;
        if !physical.is_dir()
            || self.primary_pid_for_live_pane_process(pane) != Some(pid)
            || mez_mux::process::process_start_token_for_pid(pid) != Some(lifetime)
        {
            return Err(MezError::conflict(
                "parent pane source changed during delegation",
            ));
        }
        Ok(physical)
    }

    /// Derives the immutable child action catalog from the parent's frozen
    /// session catalog before any child pane or process is allocated.
    fn derive_subagent_allowed_actions(
        &mut self,
        parent_agent_id: &str,
        profile: &mez_agent::SubagentProfile,
        child_depth: usize,
    ) -> Result<AllowedActionSet> {
        let parent = self.frozen_subagent_parent_allowed_actions(parent_agent_id)?;
        let mut child = parent.clone();
        if let Some(ceiling) = profile.intrinsic_action_ceiling.as_ref() {
            child = child.restricted_to(ceiling.iter().copied());
        }
        if let Some(restriction) = profile.allowed_actions.as_ref() {
            let requested = AllowedActionSet::from_actions(restriction.iter().copied());
            if !parent.contains_set(&requested) {
                return Err(MezError::forbidden(format!(
                    "subagent profile allowed_actions broadens frozen parent catalog: parent_actions={} requested_actions={} schema_digest={}",
                    parent.action_type_names().join(","),
                    requested.action_type_names().join(","),
                    mez_agent::provider_neutral_schema_digest(&parent),
                )));
            }
            child = parent.restricted_to(restriction.iter().copied());
        }
        if profile.terminal || child_depth >= self.max_subagent_depth() {
            child.remove(AllowedAction::SpawnAgent);
        }
        if child.actions.is_empty() {
            return Err(MezError::forbidden(format!(
                "subagent action catalog is empty after restrictions: parent_actions={} schema_digest={}",
                parent.action_type_names().join(","),
                mez_agent::provider_neutral_schema_digest(&parent),
            )));
        }
        Ok(child)
    }

    /// Returns the parent session's immutable catalog used to validate a
    /// spawn request before child-specific restrictions prune its metadata.
    fn frozen_subagent_parent_allowed_actions(
        &mut self,
        parent_agent_id: &str,
    ) -> Result<AllowedActionSet> {
        let parent_pane_id = pane_id_from_runtime_agent_id(parent_agent_id)
            .ok_or_else(|| MezError::invalid_args("subagent parent agent id is invalid"))?;
        if self
            .agent_shell_store()
            .get(parent_pane_id.as_str())
            .is_none()
        {
            if runtime_pane_by_id(&self.session, parent_pane_id.as_str()).is_err() {
                return Err(MezError::invalid_state(
                    "subagent parent session is unavailable",
                ));
            }
            self.agent_shell_store_mut()
                .ensure_session(parent_pane_id.as_str())?;
        }
        self.capture_agent_session_allowed_actions_for_pane(parent_pane_id.as_str())?;
        let parent = self
            .agent_shell_store()
            .get(parent_pane_id.as_str())
            .ok_or_else(|| MezError::invalid_state("subagent parent session is unavailable"))?
            .allowed_actions
            .clone()
            .ok_or_else(|| {
                MezError::invalid_state("subagent parent frozen action catalog is unavailable")
            })?;
        Ok(parent)
    }

    /// Records a denied subagent spawn without allocating any child state.
    ///
    /// Authority denials are audited at the decision point, before any pane,
    /// process, or lineage state can exist. A failed audit write must not
    /// relabel the denial as a different error kind, so the record is best
    /// effort.
    fn append_subagent_spawn_denial_audit(
        &mut self,
        spawn: &SubagentSpawnRequest,
        diagnostic: &str,
    ) {
        let Some(audit_log) = self.persistence.audit_log_mut() else {
            return;
        };
        let record = AuditRecord::subagent_spawn_denied(
            self.session.id.to_string(),
            AuditActor {
                kind: "agent".to_string(),
                id: spawn.parent_agent_id.clone(),
            },
            spawn.parent_agent_id.clone(),
            spawn.requested_role.clone(),
            runtime_cooperation_mode_name(spawn.cooperation_mode),
            "denied",
        )
        .with_metadata("diagnostic", diagnostic.to_string());
        let _ = audit_log.append(record);
    }

    /// Returns the routing preference a child agent should inherit.
    pub(crate) fn inherited_routing_for_child_agent(&self, parent_agent_id: &str) -> Option<bool> {
        let parent_pane_id = pane_id_from_runtime_agent_id(parent_agent_id)?;
        Some(self.agent_routing_enabled_for_pane(parent_pane_id.as_str()))
    }

    /// Returns the auto-sizing configuration a child agent should inherit.
    pub(crate) fn inherited_auto_sizing_for_child_agent(
        &self,
        parent_agent_id: &str,
    ) -> Option<RuntimeAutoSizingConfig> {
        let parent_pane_id = pane_id_from_runtime_agent_id(parent_agent_id)?;
        Some(
            self.runtime_auto_sizing_config_for_pane(parent_pane_id.as_str())
                .clone(),
        )
    }

    /// Returns the parent's explicit sandbox backend for a newly spawned child.
    ///
    /// Global sandbox configuration is deliberately not copied so both panes
    /// continue following future global changes. An exact-pane override is
    /// copied as a child-local snapshot before the child enters agent mode.
    pub(crate) fn inherited_sandbox_override_for_child_agent(
        &self,
        parent_agent_id: &str,
    ) -> Option<SandboxConfig> {
        let parent_pane_id = pane_id_from_runtime_agent_id(parent_agent_id)?;
        self.pane_has_sandbox_override(parent_pane_id.as_str())
            .then(|| self.sandbox_config_for_pane(parent_pane_id.as_str()))
    }

    /// Returns the parent's explicit shell mode for a newly spawned child.
    ///
    /// Global shell mode configuration is deliberately not copied so both
    /// panes continue following future global changes. An exact pane-local
    /// override is copied as a child-local snapshot before the child enters
    /// agent mode.
    pub(crate) fn inherited_shell_mode_for_child_agent(
        &self,
        parent_agent_id: &str,
    ) -> Option<crate::runtime::config::ShellMode> {
        let parent_pane_id = pane_id_from_runtime_agent_id(parent_agent_id)?;
        self.agent_shell_mode_override(parent_pane_id.as_str())
    }

    /// Returns the effective local action executor a child agent should inherit.
    /// Removes subagent bucket ids whose windows no longer exist.
    fn prune_subagent_window_ids(&mut self) {
        let live_windows = self
            .session
            .windows()
            .iter()
            .map(|window| window.id.to_string())
            .collect::<std::collections::BTreeSet<_>>();
        self.retain_live_subagent_windows(&live_windows);
    }

    /// Resolves the window group that should own a child subagent window.
    fn subagent_parent_group_id(
        &self,
        parent_agent_id: &str,
    ) -> Result<mez_core::ids::WindowGroupId> {
        if let Some(parent_pane_id) = pane_id_from_runtime_agent_id(parent_agent_id)
            && let Ok((parent_window, _)) =
                runtime_pane_by_id(&self.session, parent_pane_id.as_str())
            && let Some(group) = self.session.window_groups().iter().find(|group| {
                group
                    .window_ids
                    .iter()
                    .any(|window_id| window_id == &parent_window.id)
            })
        {
            return Ok(group.id.clone());
        }
        self.session
            .active_group()
            .map(|group| group.id.clone())
            .ok_or_else(|| MezError::invalid_state("session has no active window group"))
    }

    /// Finds a subagent bucket window in a group that still has usable capacity.
    fn available_subagent_window_in_group(
        &self,
        group_id: &mez_core::ids::WindowGroupId,
    ) -> Option<(mez_core::ids::WindowId, RuntimeSubagentBucketLayout)> {
        let group = self
            .session
            .window_groups()
            .iter()
            .find(|group| &group.id == group_id)?;
        group.window_ids.iter().find_map(|window_id| {
            self.is_subagent_window(window_id.as_str())
                .then(|| {
                    self.session
                        .windows()
                        .iter()
                        .find(|window| &window.id == window_id)
                })
                .flatten()
                .and_then(|window| {
                    let next_pane_count = window.panes().len().saturating_add(1);
                    (next_pane_count <= self.max_subagent_panes_per_window())
                        .then(|| runtime_subagent_bucket_layout(window.size, next_pane_count))
                        .flatten()
                        .map(|layout| (window.id.clone(), layout))
                })
        })
    }

    /// Builds a generated name for the next subagent bucket in a group.
    fn next_subagent_window_name(&self, group_id: &mez_core::ids::WindowGroupId) -> String {
        let count = self
            .session
            .window_groups()
            .iter()
            .find(|group| &group.id == group_id)
            .map(|group| {
                group
                    .window_ids
                    .iter()
                    .filter(|window_id| self.is_subagent_window(window_id.as_str()))
                    .count()
            })
            .unwrap_or(0);
        if count == 0 {
            "subagents".to_string()
        } else {
            format!("subagents {}", count + 1)
        }
    }

    /// Rolls back the pane, model override, turn state, and write scope created
    /// before a subagent spawn setup step failed. Returns true when receipt
    /// ownership requires preserving history instead of claiming its removal.
    pub(crate) fn cleanup_failed_subagent_spawn(
        &mut self,
        controller: Option<&mez_core::ids::ClientId>,
        pane_id: &str,
        child_agent_id: &str,
        turn_id: Option<&str>,
    ) -> bool {
        self.cleanup_failed_subagent_spawn_with_origin(
            controller,
            pane_id,
            child_agent_id,
            turn_id,
            crate::runtime::PaneCloseLifecycleOrigin::Ordinary,
            true,
        )
    }

    /// Compensation may retire issued work, but its origin does not claim observers.
    fn cleanup_failed_subagent_spawn_with_origin(
        &mut self,
        controller: Option<&mez_core::ids::ClientId>,
        pane_id: &str,
        child_agent_id: &str,
        turn_id: Option<&str>,
        origin: crate::runtime::PaneCloseLifecycleOrigin,
        delete_by_binding: bool,
    ) -> bool {
        let pane_ids = vec![pane_id.to_string()];
        let _ = self.fail_agent_turns_for_close(&pane_ids, "subagent spawn setup failed", origin);
        if let Some(turn_id) = turn_id {
            self.remove_subagent_task_parent(turn_id);
            self.clear_joined_subagent_dependencies_for_turn(turn_id);
        }
        let child_conversation_id = self
            .agent_shell_store()
            .get(pane_id)
            .map(|session| session.session_id.clone());
        if let Some(agent_id) = mez_core::ids::AgentId::opaque(child_agent_id.to_string())
            && let Err(error) = self.retire_runtime_message_identity_after_native_commits(&agent_id)
        {
            let _ = self.append_agent_error_text_to_terminal_buffer(
                pane_id,
                &format!(
                    "native message retirement retained unresolved custody: {}",
                    error.message()
                ),
            );
        }
        self.remove_subagent_authority_state(child_agent_id);
        self.prune_unreferenced_local_cleanup_parents();
        self.deregister_macro_managed_subagent(child_agent_id);
        self.integration
            .model_profile_overrides_mut()
            .agent_profiles
            .remove(child_agent_id);
        self.integration
            .model_profile_overrides_mut()
            .subagent_profiles
            .remove(child_agent_id);
        if let Some(conversation_id) = child_conversation_id.as_deref() {
            self.persistence
                .cancel_queued_transcript_entries_for_conversation(conversation_id);
        }
        let mut retained_history = false;
        if delete_by_binding
            && let (Some(store), Some(conversation_id)) = (
                self.persistence.cloned_transcript_store(),
                child_conversation_id,
            )
        {
            match store.has_unsettled_append_receipts(&conversation_id) {
                Ok(false) => {
                    let _ = store.delete(&conversation_id);
                }
                Ok(true) | Err(_) => {
                    retained_history = true;
                    self.report_retained_failed_subagent_history(&conversation_id);
                }
            }
        }
        if let Some(controller) = controller {
            let _ = self.dispatch_runtime_pane_close(
                controller,
                &format!(r#"{{"pane_id":"{}","force":true}}"#, json_escape(pane_id)),
            );
        } else {
            let focus_before = self.capture_zen_focus_snapshots();
            let Ok(transition) = self.session.kill_pane_session_owned(Some(pane_id), true) else {
                return retained_history;
            };
            let Some(pane) = transition.pane else {
                return retained_history;
            };
            let removed_pane_id = pane.id.to_string();
            let _ = self.stop_active_pane_pipe(&removed_pane_id);
            let _ = self.terminate_runtime_pane_process(&removed_pane_id, true);
            let _ = self.cleanup_removed_pane_runtime_state_with_origin(&removed_pane_id, origin);
            let _ =
                self.sync_pane_resize_effects_with_lifecycle_origin(&transition.effects, origin);
            self.reconcile_zen_focus_snapshots(focus_before);
        }
        retained_history
    }

    /// Reports retention without implying that uncertain history committed.
    fn report_retained_failed_subagent_history(&mut self, conversation_id: &str) {
        let _ = self.append_runtime_diagnostic_event(
            serde_json::json!({
                "operation":"failed-subagent-history-cleanup","conversation_id":conversation_id,
                "state":"retained-for-checked-recovery",
            })
            .to_string(),
        );
    }

    /// Persists one independently owned child archive and optional initial
    /// authority. Deferred publication keeps the complete payload as its owner;
    /// synchronous callers use the same admission and exact settlement contract.
    fn persist_subagent_fork_snapshot(
        &mut self,
        batch: &crate::storage::transcript::TranscriptAppendBatch,
    ) -> Result<()> {
        let store = self.persistence.cloned_transcript_store().ok_or_else(|| {
            MezError::invalid_state(
                "forked subagent sessions require the child durable transcript store",
            )
        })?;
        if batch.has_initial_authority() {
            if self.persistence.transcript_uses_adapter() {
                self.persistence
                    .queue_transcript(RuntimeSideEffect::PersistInitialTranscript {
                        path: store.transcript_path(batch.conversation_id())?,
                        store,
                        batch: batch.clone(),
                    });
            } else {
                store.accept_transcript_append_receipt(batch, 1)?;
                store.settle_transcript_append_receipt(batch, 1)?;
            }
        } else if self.persistence.transcript_uses_adapter() {
            self.persistence
                .queue_transcript(RuntimeSideEffect::PersistTranscriptEntries {
                    path: store.transcript_path(batch.conversation_id())?,
                    store,
                    batch: if batch.row_accounting().is_some() {
                        batch.clone()
                    } else {
                        crate::storage::transcript::TranscriptAppendBatch::owned_rows(
                            batch.entries().to_vec(),
                        )?
                    },
                });
        } else {
            self.append_transcript_with_admission_observation(&store, batch.entries(), false)?;
        }
        Ok(())
    }

    /// Queues the first MMP task-status update for a newly spawned subagent.
    ///
    /// The parent subscription is created before the status envelope is accepted
    /// so a later `mmp.receive` call can observe this initial running state
    /// instead of starting after it.
    fn enqueue_subagent_initial_task_status(
        &mut self,
        initial_status: RuntimeSubagentInitialTaskStatus<'_>,
    ) -> Result<()> {
        let now_ms = current_unix_seconds().saturating_mul(1000);
        let parent_identity = self.ensure_runtime_message_identity(
            initial_status.parent_agent_id,
            None,
            "agent",
            &[],
            now_ms,
        )?;
        if self
            .control
            .message_service()
            .subscription(&parent_identity.agent_id)
            .is_none()
        {
            self.control
                .message_service_mut()
                .subscribe(&parent_identity.agent_id)?;
        }
        let child_pane_id = pane_id_from_runtime_agent_id(initial_status.child_agent_id)
            .ok_or_else(|| MezError::invalid_args("subagent pane id is invalid for MMP"))?;
        let child_pane_label = child_pane_id.to_string();
        let child_identity = self.ensure_runtime_message_identity(
            initial_status.child_agent_id,
            Some(child_pane_id.clone()),
            initial_status.role,
            &["agent-harness", "subagent", initial_status.cooperation_mode],
            now_ms,
        )?;
        let persistent_objective = self
            .persistent_subagent(initial_status.child_agent_id)
            .map(|persistent| persistent.objective.clone());
        let task_objective = Self::runtime_agent_objective_from_prompt(initial_status.task_prompt);
        self.publish_prepared_runtime_agent_objective(
            initial_status.child_agent_id,
            persistent_objective
                .as_deref()
                .or(task_objective.as_deref()),
        );
        let state = self
            .agent_turn_ledger()
            .turns()
            .iter()
            .find(|turn| turn.turn_id == initial_status.turn_id)
            .map(|turn| match turn.state {
                crate::runtime::AgentTurnState::Queued => TaskState::Queued,
                _ => TaskState::Running,
            })
            .unwrap_or(TaskState::Queued);
        let task_status = TaskStatusPayload {
            task_id: initial_status.turn_id.to_string(),
            state,
            progress_percent: Some(0),
            summary: if state == TaskState::Queued {
                "subagent task queued for agent surface startup".to_string()
            } else {
                "subagent task started".to_string()
            },
        };
        // Mark the initial runtime-authored bridge notification so downstream
        // lifecycle consumers can preserve its spawn provenance.
        let mut extension_fields = runtime_bridge_initial_spawn_extension_fields();
        extension_fields.push((
            "subagent_display_name".to_string(),
            format!(r#""{}""#, json_escape(initial_status.child_display_name)),
        ));
        let message_sequence = self.control.message_service().next_message_sequence();
        let envelope = Envelope {
            protocol: "mmp/1",
            id: format!(
                "{}:task_status:{}:{}",
                initial_status.turn_id,
                if state == TaskState::Queued {
                    "queued"
                } else {
                    "started"
                },
                message_sequence,
            ),
            message_type: "task_status".to_string(),
            time: format!("runtime:{now_ms}"),
            sender: child_identity.clone(),
            recipient: Recipient::Agent(parent_identity.agent_id),
            correlation_id: Some(initial_status.turn_id.to_string()),
            ttl_ms: None,
            content_type: "application/json".to_string(),
            payload: task_status.to_json(),
            extension_fields,
        };
        let child_turn = self
            .agent_turn_ledger()
            .turn(initial_status.turn_id)
            .cloned()
            .ok_or_else(|| MezError::invalid_state("initial bridge child turn unavailable"))?;
        if self.accept_runtime_bridge_message(&child_turn, envelope, now_ms)? {
            self.deliver_pending_runtime_agent_messages(now_ms)?;
        }
        self.append_subagent_parent_status_line(
            initial_status.parent_agent_id,
            &format!(
                "subagent {} ({}) started in pane {} ({}, {}): {}",
                initial_status.child_display_name,
                initial_status.child_agent_id,
                child_pane_label,
                initial_status.role,
                initial_status.cooperation_mode,
                Self::runtime_subagent_task_summary(initial_status.task_prompt)
            ),
        )?;
        Ok(())
    }

    /// Produces a short single-line summary for visible subagent spawn logs.
    fn runtime_subagent_task_summary(task_prompt: &str) -> String {
        /// Maximum characters retained in parent-pane spawn summaries.
        const MAX_SUBAGENT_TASK_SUMMARY_CHARS: usize = 120;
        let collapsed = task_prompt.split_whitespace().collect::<Vec<_>>().join(" ");
        if collapsed.is_empty() {
            return "task not specified".to_string();
        }
        let mut summary = String::new();
        let mut chars = collapsed.chars();
        for _ in 0..MAX_SUBAGENT_TASK_SUMMARY_CHARS {
            let Some(ch) = chars.next() else {
                return summary;
            };
            summary.push(ch);
        }
        if chars.next().is_some() {
            summary.push_str("...");
        }
        summary
    }
}

/// Intersects one axis of two already physically resolved authority sets.
fn narrow_subagent_scope_paths(maximum: &[String], requested: &[String]) -> Vec<String> {
    let mut narrowed = Vec::new();
    for requested_path in requested {
        for maximum_path in maximum {
            let selected = if Path::new(requested_path).starts_with(maximum_path) {
                Some(requested_path)
            } else if Path::new(maximum_path).starts_with(requested_path) {
                Some(maximum_path)
            } else {
                None
            };
            if let Some(selected) = selected
                && !narrowed.contains(selected)
            {
                narrowed.push(selected.clone());
            }
        }
    }
    narrowed
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use rand::SeedableRng;

    use super::select_subagent_display_name_from_corpus;

    /// Exhausting one category must not borrow available names from another.
    /// Shared primary reservations are case-insensitive and the fallback remains
    /// the exact canonical ID, without numeric suffixes or cross-category spill.
    #[test]
    fn category_exhaustion_preserves_exact_identity_without_spillover() {
        use crate::integrations::agent::subagent::{SUBAGENT_ALIEN_NAMES, SUBAGENT_MACHINE_NAMES};
        use crate::runtime::config::SubagentNameMode;
        for (mode, corpus, other_mode, other) in [
            (
                SubagentNameMode::Machine,
                SUBAGENT_MACHINE_NAMES.as_slice(),
                SubagentNameMode::Alien,
                SUBAGENT_ALIEN_NAMES.as_slice(),
            ),
            (
                SubagentNameMode::Alien,
                SUBAGENT_ALIEN_NAMES.as_slice(),
                SubagentNameMode::Machine,
                SUBAGENT_MACHINE_NAMES.as_slice(),
            ),
        ] {
            let mut service = crate::test_support::runtime::RuntimeServiceFixture::new().build();
            for (index, name) in corpus.iter().enumerate() {
                service.reserve_primary_agent_name(
                    &format!("saved-{index}"),
                    &name.to_ascii_uppercase(),
                );
            }
            service.set_subagent_name_mode(mode);
            assert_eq!(
                service.resolve_subagent_display_name("agent-%27"),
                "agent-%27"
            );
            service.set_subagent_name_mode(other_mode);
            let selected = service.resolve_subagent_display_name("agent-%28");
            assert!(
                other
                    .iter()
                    .any(|name| name.to_ascii_lowercase() == selected)
            );
        }
    }

    #[test]
    /// Verifies corpus allocation excludes names held by active subagents while
    /// remaining deterministic when the caller supplies an identically seeded RNG.
    ///
    /// Active display names are lineage-owned and are released when their child
    /// exits, so the finite-corpus selector must filter them without introducing
    /// any secondary counter or non-deterministic state outside its RNG input.
    fn corpus_selection_excludes_active_names_and_is_seeded_deterministic() {
        let corpus = ["Aster", "Beryl", "Cinder"];
        let active_names = BTreeSet::from(["aStEr".to_string()]);
        let mut first_rng = rand::rngs::StdRng::seed_from_u64(41);
        let mut second_rng = rand::rngs::StdRng::seed_from_u64(41);

        let first = select_subagent_display_name_from_corpus(
            &corpus,
            &active_names,
            "agent-%2",
            &mut first_rng,
        );
        let second = select_subagent_display_name_from_corpus(
            &corpus,
            &active_names,
            "agent-%2",
            &mut second_rng,
        );

        assert_ne!(first, "aster");
        assert!(corpus.iter().any(|name| name.to_ascii_lowercase() == first));
        assert_eq!(first, first.to_ascii_lowercase());
        assert_eq!(first, second);
    }

    #[test]
    /// Verifies an exhausted finite corpus returns the exact canonical child id
    /// rather than synthesizing a numbered display name.
    ///
    /// Literal fallback preserves the runtime identity already assigned after
    /// pane creation, including percent signs, and therefore cannot collide with
    /// a separate allocator sequence or predict a future pane identifier.
    fn exhausted_corpus_returns_exact_canonical_child_id() {
        let corpus = ["Aster", "Beryl"];
        let active_names = BTreeSet::from(["Aster".to_string(), "Beryl".to_string()]);
        let mut rng = rand::rngs::StdRng::seed_from_u64(9);

        assert_eq!(
            select_subagent_display_name_from_corpus(&corpus, &active_names, "agent-%27", &mut rng,),
            "agent-%27"
        );
    }

    /// Mixed-case legacy names and duplicate corpus entries cannot reallocate
    /// an active display; exhaustion preserves the canonical child identity.
    #[test]
    fn normalized_corpus_collisions_fall_back_to_child_id() {
        let corpus = ["Aster", "ASTER", "Beryl"];
        let active_names = BTreeSet::from(["aStEr".to_string(), "BERYL".to_string()]);
        let mut rng = rand::rngs::StdRng::seed_from_u64(41);
        assert_eq!(
            select_subagent_display_name_from_corpus(&corpus, &active_names, "agent-%42", &mut rng),
            "agent-%42"
        );
    }
}
