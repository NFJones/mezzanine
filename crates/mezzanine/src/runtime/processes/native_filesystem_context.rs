//! Shell-independent source binding for native filesystem work.
//!
//! The actor freezes pane/conversation/navigation/mode/root and policy inputs.
//! Blocking preparation captures physical directory and credential witnesses;
//! those witnesses never select an executable or infer a shell environment.
//! Source equality is not permission or worker admission: the eventual dispatch
//! owner must also validate its exact action/attempt and current grants.

use std::path::PathBuf;
use std::sync::Arc;

use mez_agent::permissions::PathScopes;
use mez_agent::{AgentNativeWorkingDirectory, AgentTurnRecord, SubagentScopeDeclaration};
use mez_mux::process::{current_working_directory_for_pid, process_start_token_for_pid};

use crate::error::{MezError, Result};
use crate::runtime::RuntimeSessionService;
use crate::runtime::config::{ResourceAuthorityConfig, SandboxConfig, ShellMode};
use crate::security::filesystem::capability::NativeFilesystemRoot;

/// Immutable actor source data, deliberately without executable/environment data.
#[derive(Clone)]
pub(crate) struct NativeFilesystemContext {
    /// Exact issuing turn, independent of presentation-pane conversation IDs.
    turn: String,
    /// Exact logical owner of the issuing turn.
    agent: String,
    /// Original turn conversation, which routed work may retain separately.
    conversation: String,
    /// Presentation/root pane used by this native execution owner.
    pane: String,
    /// Exact agent-shell incarnation currently attached to that pane.
    session: String,
    /// Kernel root lifetime, never a PID alone.
    root: (u32, u64),
    /// Observed process cwd; navigation never changes this value.
    process_directory: PathBuf,
    /// Selected operation cwd, including current owned `/cd` intent.
    operation_directory: PathBuf,
    /// Navigation generation prevents directory A/B/A ownership refresh.
    navigation: u64,
    /// Exact selected directory owner, including qualified same-pane loop data.
    selected_directory: Option<AgentNativeWorkingDirectory>,
    /// Pane-local mode allocation prevents Native/Pane/Native refresh.
    pane_mode: Arc<()>,
    /// Default-mode allocation is independent of local overrides.
    default_mode: Arc<()>,
    /// Applied configuration identity at source capture.
    config_generation: u64,
    /// Effective pane backend and approval mode at original selection.
    sandbox: SandboxConfig,
    approval_mode: mez_agent::ApprovalPolicy,
    /// Captured configured resource provenance, not a computed grant.
    resources: Option<ResourceAuthorityConfig>,
    /// Captured inherited child restriction; replacement cannot widen it.
    child: Option<SubagentScopeDeclaration>,
}

impl NativeFilesystemContext {
    /// Returns the operation directory captured from the owned native source.
    pub(crate) fn operation_directory(&self) -> &std::path::Path {
        &self.operation_directory
    }

    /// Compares immutable mutation-source metadata for duplicate success guards.
    /// Retaining both contexts pins mode allocations against ABA. Equality grants
    /// no read/write permission and performs no filesystem or shell inference.
    pub(crate) fn same_mutation_context(&self, other: &Self) -> bool {
        self.turn == other.turn
            && self.agent == other.agent
            && self.conversation == other.conversation
            && self.pane == other.pane
            && self.session == other.session
            && self.root == other.root
            && self.process_directory == other.process_directory
            && self.operation_directory == other.operation_directory
            && self.navigation == other.navigation
            && self.selected_directory == other.selected_directory
            && Arc::ptr_eq(&self.pane_mode, &other.pane_mode)
            && Arc::ptr_eq(&self.default_mode, &other.default_mode)
            && self.config_generation == other.config_generation
            && self.sandbox == other.sandbox
            && self.approval_mode == other.approval_mode
            && self.resources == other.resources
            && self.child == other.child
    }
    /// Captures physical process/operation cwd witnesses on a blocking worker.
    /// This does not authorize file access or publish the prepared root.
    pub(crate) fn capture_root(&self) -> Result<NativeFilesystemRoot> {
        let root =
            NativeFilesystemRoot::capture_at(self.root.0, self.root.1, &self.operation_directory)?;
        if root.process_cwd() != self.process_directory || root.cwd() != self.operation_directory {
            return Err(MezError::conflict(
                "native filesystem source directories changed during preparation",
            ));
        }
        Ok(root)
    }
}

impl RuntimeSessionService {
    /// Captures current native source ownership without shell or environment
    /// discovery. This source token is data, not action or mutation admission.
    pub(crate) fn capture_native_filesystem_context(
        &mut self,
        turn: &AgentTurnRecord,
    ) -> Result<NativeFilesystemContext> {
        if self.effective_agent_shell_mode_for_pane(&turn.pane_id) != ShellMode::Native {
            return Err(MezError::conflict(
                "native filesystem source is not in native mode",
            ));
        }
        let root = self.native_filesystem_root_source(&turn.pane_id)?;
        let process_directory = current_working_directory_for_pid(root.0)
            .ok_or_else(|| MezError::invalid_state("native filesystem source cwd unavailable"))?;
        let selected_directory = self.native_agent_directory_snapshot(&turn.pane_id).cloned();
        let operation_directory = selected_directory.as_ref().map_or_else(
            || process_directory.clone(),
            |directory| directory.directory().to_path_buf(),
        );
        let session = self.agent_shell_store().get(&turn.pane_id).ok_or_else(|| {
            MezError::invalid_state("native filesystem source session unavailable")
        })?;
        let session_id = session.session_id.clone();
        let navigation = session.native_working_directory_generation();
        let (pane_mode, default_mode) = self.agent.native_directory_mode_epoch(&turn.pane_id);
        if self.native_filesystem_root_source(&turn.pane_id)? != root {
            return Err(MezError::conflict(
                "native filesystem root changed during source capture",
            ));
        }
        let sandbox = self.sandbox_config_for_pane(&turn.pane_id);
        let policy = self.permission_policy_for_turn(turn);
        let filter = crate::runtime::config::sandbox_applies_to_policy(&sandbox, &policy);
        Ok(NativeFilesystemContext {
            turn: turn.turn_id.clone(),
            agent: turn.agent_id.clone(),
            conversation: turn.conversation_id.clone(),
            pane: turn.pane_id.clone(),
            session: session_id,
            root,
            process_directory,
            operation_directory,
            navigation,
            selected_directory,
            pane_mode,
            default_mode,
            config_generation: self.session.config_generation,
            sandbox,
            approval_mode: policy.approval_policy,
            resources: filter.then(|| self.configured_permissions().resources.clone()),
            child: self.native_patch_child_source(turn, filter),
        })
    }

    /// Checks exact source identity without rebasing a queued operation. Callers
    /// must separately validate live action/attempt custody and resolve current
    /// grants before using a prepared filesystem root.
    pub(crate) fn native_filesystem_context_is_current(
        &self,
        turn: &AgentTurnRecord,
        source: &NativeFilesystemContext,
    ) -> Result<bool> {
        if !self.native_patch_sandbox_is_current(turn, source) {
            return Ok(false);
        }
        let Some(session) = self.agent_shell_store().get(&source.pane) else {
            return Ok(false);
        };
        if turn.turn_id != source.turn
            || turn.agent_id != source.agent
            || turn.conversation_id != source.conversation
            || turn.pane_id != source.pane
            || session.session_id != source.session
            || session.native_working_directory_generation() != source.navigation
            || self.native_agent_directory_snapshot(&source.pane)
                != source.selected_directory.as_ref()
            || self.effective_agent_shell_mode_for_pane(&source.pane) != ShellMode::Native
            || !self.agent.native_directory_mode_is_current(
                &source.pane,
                &source.pane_mode,
                &source.default_mode,
            )
            || self.session.config_generation != source.config_generation
            || self.native_filesystem_root_source(&source.pane)? != source.root
        {
            return Ok(false);
        }
        let Some(process_directory) = current_working_directory_for_pid(source.root.0) else {
            return Ok(false);
        };
        let operation_directory = self
            .native_agent_working_directory(&source.pane)
            .unwrap_or(&process_directory);
        Ok(process_directory == source.process_directory
            && operation_directory == source.operation_directory)
    }

    /// Resolves current grants only for unchanged source data. Exact action and
    /// commit-lease admission remain with the native dispatch owner; this helper
    /// cannot turn a source token or prepared root into mutation authority.
    #[cfg(test)]
    pub(crate) fn native_filesystem_scopes_for_context(
        &mut self,
        turn: &AgentTurnRecord,
        source: &NativeFilesystemContext,
    ) -> Result<Option<PathScopes>> {
        if !self.native_filesystem_context_is_current(turn, source)? {
            return Err(MezError::conflict(
                "native filesystem source changed before authorization",
            ));
        }
        let scopes = self.native_filesystem_scopes_for_turn(turn, &source.operation_directory)?;
        if !self.native_filesystem_context_is_current(turn, source)? {
            return Err(MezError::conflict(
                "native filesystem source changed during authorization",
            ));
        }
        Ok(scopes)
    }

    /// Resolves current grants for a genuinely registered original action.
    /// Unlike queued source data alone, this opaque registration survives a
    /// later pane projection. It does not confer an atomic commit lease, and
    /// cancellation or changed root/mode/policy/child authority still rejects.
    pub(crate) fn native_filesystem_scopes_for_registered_owner(
        &mut self,
        owner: &crate::runtime::agent::native_filesystem::NativeFilesystemRegisteredSource,
    ) -> Result<Option<PathScopes>> {
        let turn = owner.turn();
        let source = owner.source();
        if !self.native_filesystem_registered_source_is_current(owner)
            || !self.native_filesystem_registered_environment_current(turn, source)?
        {
            return Err(MezError::conflict(
                "native filesystem registered source changed before scope resolution",
            ));
        }
        let scopes = self.native_patch_path_boundary(turn, &source.operation_directory)?;
        if !self.native_filesystem_registered_source_is_current(owner)
            || !self.native_filesystem_registered_environment_current(turn, source)?
        {
            return Err(MezError::conflict(
                "native filesystem registered source changed during scope resolution",
            ));
        }
        Ok(scopes)
    }

    /// Revalidates actual environmental authority for an already registered
    /// owner. Frozen operation cwd comes from that original slot, never a later
    /// presentation. Navigation cannot adopt new intent while such work owns
    /// the pane; lifecycle cancellation remains an independent mandatory fence.
    fn native_filesystem_registered_environment_current(
        &self,
        turn: &AgentTurnRecord,
        source: &NativeFilesystemContext,
    ) -> Result<bool> {
        if !self.native_patch_sandbox_is_current(turn, source)
            || turn.turn_id != source.turn
            || turn.agent_id != source.agent
            || turn.conversation_id != source.conversation
            || turn.pane_id != source.pane
            || self.effective_agent_shell_mode_for_pane(&source.pane) != ShellMode::Native
            || !self.agent.native_directory_mode_is_current(
                &source.pane,
                &source.pane_mode,
                &source.default_mode,
            )
            || self.session.config_generation != source.config_generation
            || self.native_filesystem_root_source(&source.pane)? != source.root
        {
            return Ok(false);
        }
        Ok(current_working_directory_for_pid(source.root.0).as_ref()
            == Some(&source.process_directory))
    }

    /// Refuses reusing a prepared or approved source under a different backend
    /// or approval mode, including transitions to and from host access.
    fn native_patch_sandbox_is_current(
        &self,
        turn: &AgentTurnRecord,
        source: &NativeFilesystemContext,
    ) -> bool {
        let sandbox = self.sandbox_config_for_pane(&source.pane);
        let policy = self.permission_policy_for_turn(turn);
        let filter = crate::runtime::config::sandbox_applies_to_policy(&sandbox, &policy);
        sandbox == source.sandbox
            && policy.approval_policy == source.approval_mode
            && filter.then_some(&self.configured_permissions().resources)
                == source.resources.as_ref()
            && self.native_patch_child_source(turn, filter) == source.child
    }

    /// Captures cooperation and preset separately from the dormant path axes.
    fn native_patch_child_source(
        &self,
        turn: &AgentTurnRecord,
        filter: bool,
    ) -> Option<SubagentScopeDeclaration> {
        let mut child = self.subagent_scope_declaration(&turn.agent_id)?;
        if !filter {
            child.current_directory.clear();
            child.read_scopes.clear();
            child.write_scopes.clear();
        }
        Some(child)
    }

    /// Reads the live owned pane root lifetime without executable inference.
    fn native_filesystem_root_source(&self, pane: &str) -> Result<(u32, u64)> {
        let pid = self
            .primary_pid_for_live_pane_process(pane)
            .ok_or_else(|| MezError::invalid_state("native filesystem pane root unavailable"))?;
        let token = process_start_token_for_pid(pid).ok_or_else(|| {
            MezError::invalid_state("native filesystem pane root lifetime unavailable")
        })?;
        Ok((pid, token))
    }
}
