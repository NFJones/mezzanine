//! Runtime agent shell dispatch and readiness helpers.
//!
//! This module owns pane readiness state, shell action transaction dispatch,
//! scoped path/permission helpers, and provider-continuation wakeups tied to
//! shell readiness. It is shared by action execution, process observation, and
//! command/control paths. Scope selection distinguishes bounded controller
//! catalog contributions from explicit user declarations before applying deepest
//! project trust; all native consumers share that data-only selection rule.

use super::{
    AgentAction, AgentActionPayload, AgentTurnRecord, AgentTurnState, ApplyPatchTransactionPhase,
    MezError, PaneReadinessState, PathScopes, PermissionPolicy, ReadinessOverrideRevocation,
    Result, RunningShellTransactionKind, RunningShellTransactionRef, RuntimeSessionService,
    ShellTransaction, ShellTransactionOutputTransport, SubagentScopeDeclaration,
    apply_patch_transaction_phase, current_unix_millis, local_action_plan,
    runtime_agent_shell_status, runtime_agent_terminal_preview,
    runtime_execution_ready_for_provider_continuation, runtime_marker_for_action,
    runtime_pane_readiness_state_name,
};
use crate::runtime::config::ShellMode;
use crate::runtime::processes::{NativeLaunchEnvironmentRole, NativeShellContext};
use crate::runtime::{
    RUNTIME_APPLY_PATCH_SNAPSHOT_OBSERVATION_LIMIT_BYTES, RuntimeNativeShellDispatch, SandboxConfig,
};
use crate::security::project::{
    ProjectTrustProvenance, TrustDecision, resolve_project_trust_provenance,
};
use mez_agent::PermissionPreset;
use mez_agent::permissions::{
    PermissionAuthorityChange, PermissionEvaluation, compare_permission_preset_authority,
};
use mez_agent::{
    LocalProgramDialect, SHELL_OUTPUT_BASE64_MAX_RAW_BYTES, ShellChildArgument, ShellChildLaunch,
    ShellClassification, ShellExecutionRequest,
};
use std::path::{Path, PathBuf};

/// Effective primary filesystem authority and its user-visible provenance.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RuntimePrimaryPathScopeStatus {
    /// Effective read authority before pane-shell canonicalization.
    pub(crate) read_scopes: Vec<String>,
    /// Effective write authority before pane-shell canonicalization.
    pub(crate) write_scopes: Vec<String>,
    /// Stable provenance: explicit user, trusted project, managed catalog only,
    /// no grant, or the deepest stored negative project decision.
    pub(crate) provenance: &'static str,
    /// Selected trusted root when project trust supplied the authority.
    pub(crate) trusted_project_root: Option<String>,
    /// Deepest negative project-trust root when a stored decision withheld
    /// implicit authority, distinct from a mere absence of any decision.
    pub(crate) denied_project_root: Option<String>,
}

impl RuntimePrimaryPathScopeStatus {
    /// Selects explicit declarations or deepest project trust, retaining
    /// additive catalog grants without confusing their provenance with user
    /// policy. Callers supply their own qualified cwd's trust result, keeping
    /// agent navigation separate from actual-pane status-provider context.
    pub(crate) fn from_resources_and_trust(
        resources: &crate::runtime::config::ResourceAuthorityConfig,
        trust: Option<ProjectTrustProvenance>,
    ) -> Self {
        let mut status = Self {
            read_scopes: resources.read_scopes.clone(),
            write_scopes: resources.write_scopes.clone(),
            provenance: if resources.read_scopes.is_empty() && resources.write_scopes.is_empty() {
                "none"
            } else {
                "managed-catalog"
            },
            trusted_project_root: None,
            denied_project_root: None,
        };
        if resources.has_user_path_scope_declarations() {
            status.provenance = "explicit";
            return status;
        }
        let Some(trust) = trust else { return status };
        if let ProjectTrustProvenance::TrustedRoot(root) = &trust {
            let Some(root) = root.to_str() else {
                status.provenance = "unavailable-project-path";
                return status;
            };
            let root = root.to_string();
            if !status.read_scopes.contains(&root) {
                status.read_scopes.push(root.clone());
            }
            if !status.write_scopes.contains(&root) {
                status.write_scopes.push(root.clone());
            }
            status.provenance = "trusted-project";
            status.trusted_project_root = Some(root);
        } else if let Some(provenance) = trust.withheld_provenance() {
            status.provenance = provenance;
            status.denied_project_root = trust
                .governing_root()
                .and_then(Path::to_str)
                .map(str::to_string);
        }
        status
    }
}

/// Identifies where one effective pane permission field was resolved.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RuntimePermissionFieldSource {
    /// Stable source name for user-visible policy diagnostics.
    pub(crate) source: &'static str,
    /// Pane that owns the selected override, when the source is pane-owned.
    pub(crate) owner_pane_id: Option<String>,
}

/// Carries one pane's effective policy and independent field provenance.
#[derive(Debug, Clone)]
pub(crate) struct RuntimePanePermissionPolicyStatus {
    /// Effective permission policy after sparse ancestor resolution.
    pub(crate) policy: PermissionPolicy,
    /// Provenance for the effective permission preset.
    pub(crate) preset_source: RuntimePermissionFieldSource,
    /// Provenance for the effective approval policy.
    pub(crate) approval_policy_source: RuntimePermissionFieldSource,
}

/// Returns the bounded raw-output ceiling for one generated shell transaction.
///
/// Apply-patch read phases carry complete file snapshots required by Rust-side
/// planning. Ordinary actions retain the smaller model-visible output bound.
pub(crate) fn shell_transaction_output_max_raw_bytes(command: &str) -> usize {
    if apply_patch_transaction_phase(command) == Some(ApplyPatchTransactionPhase::Read) {
        RUNTIME_APPLY_PATCH_SNAPSHOT_OBSERVATION_LIMIT_BYTES
    } else {
        SHELL_OUTPUT_BASE64_MAX_RAW_BYTES
    }
}

/// Builds the exact resolver request needed for complete per-action filesystem
/// effects.
fn bubblewrap_action_path_resolution_request(
    evaluation: &PermissionEvaluation,
) -> Result<Option<mez_agent::shell::PanePathResolutionRequest>> {
    let mut additional_paths = std::collections::BTreeSet::new();
    if let Some(effects) = evaluation.confinement_effects.as_ref() {
        additional_paths.extend(
            effects
                .reads
                .iter()
                .chain(&effects.writes)
                .chain(&effects.creates)
                .chain(&effects.deletes)
                .chain(&effects.touches)
                .cloned(),
        );
    }
    if additional_paths.is_empty() {
        return Ok(None);
    }
    mez_agent::shell::PanePathResolutionRequest::new(
        Vec::new(),
        Vec::new(),
        additional_paths.into_iter().collect(),
    )
    .map(Some)
    .map_err(|error| MezError::invalid_args(error.message()))
}

/// Per-action inputs required to render and track one pane shell transaction.
pub(super) struct ShellActionDispatch<'a> {
    /// Original command retained for execution, preview, and audit identity.
    pub(super) command: &'a str,
    /// Validated response owner for ordered executor logs; direct test dispatch has none.
    pub(super) execution: Option<&'a super::AgentTurnExecution>,
    /// Whether validated streaming already installed this exact command preview.
    pub(super) preview_already_presented: bool,
    /// Optional separately streamed data associated with the command plan.
    pub(super) input_sidecar: Option<&'a str>,
    /// Interpreter grammar required by the command source.
    pub(super) program_dialect: LocalProgramDialect,
    /// Whether the command intentionally mutates the persistent pane shell.
    pub(super) stateful: bool,
    /// Whether the command requires interactive terminal behavior.
    pub(super) interactive: bool,
    /// Optional action-specific execution timeout.
    pub(super) timeout_ms: Option<u64>,
    /// Structured authorization result retained for sandbox compilation.
    pub(super) permission_evaluation: Option<&'a PermissionEvaluation>,
}

/// Result of preparing and dispatching one shell-backed action.
pub(super) enum ShellActionDispatchOutcome {
    /// The pane accepted a concrete shell transaction.
    Dispatched,
    /// The wrapper was handed off, but required audit failed. The transaction
    /// still owns the result; this is never a pre-dispatch failure.
    PaneTransferAuditRefused(MezError),
    /// Staged budget assembly has no exact writer claim for this pane transfer.
    BudgetPaneTransferDeferred,
    /// A sandbox could not represent an otherwise prompt-eligible action, so
    /// the caller may offer one exact approval-gated unsandboxed retry.
    SandboxFallbackEligible {
        /// Exact backend that could not represent the approved requirements.
        backend: crate::runtime::SandboxBackend,
        /// Fresh transaction identity retained for audit and approval facts.
        marker: String,
        /// Typed, redacted preparation evidence.
        proof: String,
    },
    /// Native execution was registered for an external worker.
    NativeDispatched,
}

/// Staged handoff disposition. Issued variants retain the original transaction
/// as the sole owner of settlement and must never be dispatched again.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum BudgetPaneWorkloadTransfer {
    /// The permit no longer qualifies; no work was handed off.
    Deferred,
    /// A local transfer error was retained before input was queued.
    UnissuedRefused,
    /// The wrapper was queued and required dispatch audit did not refuse it.
    Issued,
    /// The wrapper was queued before required dispatch audit refused it.
    IssuedAuditRefused,
}

/// Cached workload evidence only. Selecting it grants no authority and
/// neither creates a managed home nor holds a pane input lease.
struct BubblewrapWorkloadEvidence {
    cache_key: crate::security::sandbox::BubblewrapCapabilityCacheKey,
    capability: crate::security::sandbox::BubblewrapCapability,
    environment: mez_agent::shell::PaneEnvironmentEvidence,
    identity: crate::security::sandbox::ResolvedSandboxIdentity,
    child_shell_path: String,
}

/// Comparable evidence for one retained pane action. A candidate owns no
/// resources, writer reservation, or right to send input. Its contents are
/// private because the launch plan and typed action may include sensitive data.
#[derive(PartialEq, Eq)]
pub(crate) struct BudgetPaneWorkloadCandidate {
    turn: AgentTurnRecord,
    occurrence: crate::runtime::service_state::BudgetCapabilityProbeOwner,
    endpoint: crate::runtime::PaneProcessInstance,
    shell_identity: crate::runtime::processes::RuntimePaneShellExecutionIdentity,
    plan: mez_agent::LocalActionPlan,
    evaluation: PermissionEvaluation,
    policy_only_scopes: Option<PathScopes>,
    confinement: Option<Box<BudgetBubblewrapWorkload>>,
    patch: Option<Box<BudgetPanePatchPhase>>,
    approval: Option<super::approvals::BudgetPaneApprovalOccurrence>,
    config_generation: u64,
}

/// Phase and read provenance consumed only by the staged pane writer.
#[derive(PartialEq, Eq)]
struct BudgetPanePatchPhase {
    boundary: super::ApplyPatchPathBoundary,
    origin: Box<crate::runtime::service_state::RuntimeBudgetPanePatchOrigin>,
    initial_target: Option<String>,
}

/// Additional confinement evidence required by the Bubblewrap lane.
#[derive(PartialEq, Eq)]
struct BudgetBubblewrapWorkload {
    config: crate::runtime::config::BubblewrapConfig,
    capability_key: crate::security::sandbox::BubblewrapCapabilityCacheKey,
    network_policy: crate::runtime::config::NetworkPolicy,
    maximum_authority: PathScopes,
    launch_plan: crate::security::sandbox::SandboxLaunchPlan,
}

impl std::fmt::Debug for BudgetPaneWorkloadCandidate {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BudgetPaneWorkloadCandidate")
            .finish_non_exhaustive()
    }
}

impl BudgetPaneWorkloadCandidate {
    pub(super) fn action_id(&self) -> &str {
        &self.occurrence.action.id
    }

    pub(super) fn endpoint(&self) -> &crate::runtime::PaneProcessInstance {
        &self.endpoint
    }

    #[cfg(test)]
    pub(crate) fn launch_plan_for_tests(&self) -> &crate::security::sandbox::SandboxLaunchPlan {
        &self.confinement.as_ref().unwrap().launch_plan
    }
}

/// Policy and launch shape supplied to the compiler independently of resource custody.
struct BubblewrapPaneWorkloadPolicy<'a> {
    config: &'a crate::runtime::config::BubblewrapConfig,
    network_policy: crate::runtime::config::NetworkPolicy,
    maximum_authority: &'a PathScopes,
    evaluation: &'a PermissionEvaluation,
    preserve_maximum_authority: bool,
    pane_home_directory: Option<&'a Path>,
    stateful: bool,
    interactive: bool,
}

impl BubblewrapWorkloadEvidence {
    /// Compiles captured evidence and a home layout without acquiring a home,
    /// validating mounts on disk, or granting any input transfer authority.
    fn compile(
        self,
        policy: BubblewrapPaneWorkloadPolicy<'_>,
        managed_home: Option<&crate::security::sandbox::BubblewrapManagedHome>,
    ) -> std::result::Result<
        crate::security::sandbox::SandboxLaunchPlan,
        crate::security::sandbox::SandboxCompileError,
    > {
        use crate::security::sandbox::{
            BUBBLEWRAP_COMMAND_FILE_HOST_PLACEHOLDER, BubblewrapCompileRequest,
            SandboxCompileRequest, compile_sandbox_launch_plan,
        };
        compile_sandbox_launch_plan(SandboxCompileRequest::Bubblewrap(
            BubblewrapCompileRequest {
                config: policy.config,
                identity: self.identity,
                capability: self.capability,
                pane_environment_signature: &self.cache_key.pane_environment_signature,
                environment_evidence: &self.environment,
                network_policy: policy.network_policy,
                maximum_authority: policy.maximum_authority,
                permission_evaluation: policy.evaluation,
                preserve_maximum_authority: policy.preserve_maximum_authority,
                child_shell_path: &self.child_shell_path,
                command_file_host_path: BUBBLEWRAP_COMMAND_FILE_HOST_PLACEHOLDER,
                managed_home,
                pane_home_directory: policy.pane_home_directory,
                stateful: policy.stateful,
                interactive: policy.interactive,
            },
        ))
    }
}

/// Rendered bytes only; registration, resource custody and delivery are separate.
struct RenderedPaneShellInput {
    wrapper: String,
    transaction_input: mez_agent::ShellTransactionInput,
    receiver_payload: Option<mez_mux::process::ShellInputDelivery>,
    payload_len: usize,
}

/// Preserve the compiled arguments and materialize only the command-file slot.
fn bubblewrap_pane_child_launch(
    launch_plan: crate::security::sandbox::SandboxLaunchPlan,
) -> Result<ShellChildLaunch> {
    let command_file_index = launch_plan.command_file_argument_index;
    if launch_plan
        .arguments
        .get(command_file_index)
        .map(String::as_str)
        != Some(crate::security::sandbox::BUBBLEWRAP_COMMAND_FILE_HOST_PLACEHOLDER)
    {
        return Err(MezError::invalid_state(
            "pane launch plan has no command-file placeholder at its bind source",
        ));
    }
    let arguments = launch_plan
        .arguments
        .into_iter()
        .enumerate()
        .map(|(index, argument)| {
            if index == command_file_index {
                ShellChildArgument::MaterializedCommandFile
            } else {
                ShellChildArgument::Literal(argument)
            }
        })
        .collect();
    Ok(ShellChildLaunch::new(launch_plan.executable, arguments)?
        .with_status_fd(crate::security::sandbox::BUBBLEWRAP_STATUS_FD)?)
}

/// Identity attached to the marker at render time, not reconstructed from the
/// transfer caller. Exact typed-slot authorization is a separate boundary.
struct PaneShellTransferOwner {
    turn_id: String,
    agent_id: String,
    pane_id: String,
    conversation_id: String,
    action_id: String,
}

impl PaneShellTransferOwner {
    fn capture(turn: &AgentTurnRecord, action: &AgentAction) -> Self {
        Self {
            turn_id: turn.turn_id.clone(),
            agent_id: turn.agent_id.clone(),
            pane_id: turn.pane_id.clone(),
            conversation_id: turn.conversation_id.clone(),
            action_id: action.id.clone(),
        }
    }

    fn matches(&self, turn: &AgentTurnRecord, action: &AgentAction) -> bool {
        self.turn_id == turn.turn_id
            && self.agent_id == turn.agent_id
            && self.pane_id == turn.pane_id
            && self.conversation_id == turn.conversation_id
            && self.action_id == action.id
    }
}

/// Prepared input and resources for one pane transaction. Owning these bytes
/// is not dispatch authority: registration and transfer remain actor-owned.
struct PreparedPaneShellTransfer {
    owner: PaneShellTransferOwner,
    budget_permit: Option<super::token_budget::activity::RuntimeBudgetPaneWorkloadPermit>,
    marker_id: String,
    adapter_instance: Option<crate::runtime::PaneProcessInstance>,
    shell_identity: crate::runtime::processes::RuntimePaneShellExecutionIdentity,
    input: RenderedPaneShellInput,
    stateful: bool,
    classification: ShellClassification,
    effective_timeout_ms: u64,
    previous_readiness: PaneReadinessState,
    sandbox_audit_summary: Option<crate::security::sandbox::SandboxAuditSummary>,
    managed_home_activity_lock: Option<crate::security::sandbox::BubblewrapManagedHomeActivityLock>,
    seatbelt_workload_lease: Option<crate::security::sandbox::SeatbeltWorkloadLease>,
}

impl RuntimeSessionService {
    /// Runs the dispatch shell action to pane operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    pub(super) fn dispatch_shell_action_to_pane(
        &mut self,
        turn: &AgentTurnRecord,
        action: &AgentAction,
        dispatch: ShellActionDispatch<'_>,
    ) -> Result<ShellActionDispatchOutcome> {
        let ShellActionDispatch {
            command,
            execution,
            preview_already_presented,
            input_sidecar,
            program_dialect,
            stateful,
            interactive,
            timeout_ms,
            permission_evaluation,
        } = dispatch;
        let native_mode =
            self.effective_agent_shell_mode_for_pane(&turn.pane_id) == ShellMode::Native;
        if self.budget_pane_approval_pins_transport(&turn.turn_id, &action.id)
            || (!native_mode && self.runtime_budget_assembly_enabled())
        {
            // A root observation is not a transfer permit. Keep this final
            // boundary closed until pane writes have an exact writer claim.
            return Ok(ShellActionDispatchOutcome::BudgetPaneTransferDeferred);
        }
        if native_mode && matches!(action.payload, AgentActionPayload::ApplyPatch { .. }) {
            return Err(MezError::invalid_state(
                "native patches require filesystem selection before shell dispatch",
            ));
        }
        let permission_policy = self.permission_policy_for_turn(turn);
        let policy_command = local_action_plan(action)?
            .ok_or_else(|| MezError::invalid_state("shell dispatch requires a local action plan"))?
            .policy_command;

        let native_shell_command =
            native_mode && matches!(action.payload, AgentActionPayload::ShellCommand { .. });
        let effective_timeout_ms = if native_shell_command {
            mez_agent::agent_native_shell_timeout_ms(
                turn.started_at_unix_seconds,
                turn.deadline_at_unix_millis,
                current_unix_millis(),
                self.agent_native_shell_timeout_ms_for_turn(&turn.turn_id),
                timeout_ms,
            )
        } else {
            mez_agent::agent_shell_timeout_ms(
                turn.started_at_unix_seconds,
                turn.deadline_at_unix_millis,
                current_unix_millis(),
                timeout_ms,
            )
        }
        .ok_or_else(|| {
            MezError::invalid_state("agent turn deadline expired before shell dispatch")
        })?;
        let native_context = native_mode
            .then(|| self.native_agent_shell_context_for_pane(&turn.pane_id))
            .transpose()?;
        let subagent_scope = self.subagent_scope_declaration_for_turn(turn);
        let sandbox_applies = crate::runtime::config::sandbox_applies_to_policy(
            &self.sandbox_config_for_pane(&turn.pane_id),
            &permission_policy,
        );
        let bypass_approved =
            sandbox_applies && self.sandbox_bypass_approved_for_action(&turn.turn_id, &action.id);
        if let Some(context) = &native_context {
            self.refresh_project_trust_store_from_disk_if_changed()?;
            if let Some(denial) = self.implicit_project_authority_denial_at(
                turn,
                context.working_directory(),
                bypass_approved,
            ) {
                return Err(denial);
            }
        }
        let filter_paths = sandbox_applies && !bypass_approved;
        let path_scopes = if !filter_paths || subagent_scope.is_some() {
            None
        } else if let Some(context) = native_context.as_ref() {
            Some(self.native_bubblewrap_maximum_path_scopes_for_turn(turn, context)?)
        } else {
            self.path_scopes_for_pane(&turn.pane_id)
        };
        let shell_identity = if native_mode {
            None
        } else {
            Some(self.shell_execution_identity_for_pane(&turn.pane_id)?)
        };
        let classification = native_context
            .as_ref()
            .map(NativeShellContext::classification)
            .or_else(|| {
                shell_identity
                    .as_ref()
                    .map(|identity| identity.classification())
            })
            .ok_or_else(|| MezError::invalid_state("shell classification is unavailable"))?;
        if let Some(scope) = &subagent_scope
            && let Some(violation) = mez_agent::subagent_action_scope_violation(
                mez_agent::subagent_scope_enforcement(filter_paths),
                scope,
                action,
                &policy_command,
                classification.as_str(),
            )
            .map_err(MezError::invalid_args)?
        {
            return Err(MezError::forbidden(violation));
        }
        let current_permission_evaluation = permission_policy
            .evaluate_shell_command_structured_with_approvals_scoped_for_shell_classification(
                &policy_command,
                self.session_approvals(),
                path_scopes.as_ref(),
                classification.as_str(),
            );
        match current_permission_evaluation.decision {
            mez_agent::permissions::RuleDecision::Forbid => {
                return Err(MezError::forbidden(
                    "shell action is forbidden by current permission policy at pane dispatch",
                ));
            }
            mez_agent::permissions::RuleDecision::Prompt
                if permission_evaluation.is_some_and(|evaluation| {
                    evaluation.decision == mez_agent::permissions::RuleDecision::Allow
                }) =>
            {
                return Err(MezError::conflict(
                    "shell action requires fresh approval after authority narrowed before pane dispatch",
                ));
            }
            mez_agent::permissions::RuleDecision::Prompt if permission_evaluation.is_none() => {
                return Err(MezError::conflict(
                    "shell action requires current approval evidence at pane dispatch",
                ));
            }
            mez_agent::permissions::RuleDecision::Allow
            | mez_agent::permissions::RuleDecision::Prompt => {}
        }
        let permission_evaluation = Some(&current_permission_evaluation);
        if native_mode {
            let context = native_context.ok_or_else(|| {
                MezError::invalid_state("native shell context is unavailable at dispatch")
            })?;
            return self.dispatch_native_shell_action(
                turn,
                action,
                context,
                command,
                execution,
                preview_already_presented,
                input_sidecar,
                program_dialect,
                stateful,
                interactive,
                effective_timeout_ms,
                &current_permission_evaluation,
            );
        }
        let shell_identity = shell_identity.ok_or_else(|| {
            MezError::invalid_state("pane shell identity is unavailable at dispatch")
        })?;
        self.require_pane_ready_for_agent_command(&turn.pane_id)?;
        let adapter_instance = self.adapter_owned_pane_process_instance(&turn.pane_id);
        let previous_readiness = self.pane_readiness_state(&turn.pane_id);
        let transfer_owner = PaneShellTransferOwner::capture(turn, action);
        let marker = runtime_marker_for_action(turn, &action.id)?;
        let marker_id = marker.as_str().to_string();
        let mut transaction = ShellTransaction::new(
            marker,
            &turn.turn_id,
            &turn.agent_id,
            &turn.pane_id,
            shell_identity.shell_path(),
            command,
        )?;
        if let Some(interpreter) = program_dialect.interpreter_path() {
            transaction = transaction.with_child_launch(ShellChildLaunch::new(
                interpreter,
                vec![ShellChildArgument::MaterializedCommandFile],
            )?);
        }
        let mut transaction = self
            .configure_shell_transaction_for_pane(&turn.pane_id, transaction)
            .with_input_sidecar(input_sidecar.map(ToString::to_string));
        let mut sandbox_audit_summary = None;
        let mut managed_home_activity_lock = None;
        let mut seatbelt_workload_lease = None;
        let sandbox_config = self.sandbox_config_for_pane(&turn.pane_id);
        let bubblewrap_applies =
            crate::runtime::config::sandbox_applies_to_policy(&sandbox_config, &permission_policy);
        let sandbox_bypassed = bubblewrap_applies
            && self.activate_sandbox_bypass_after_approval(&turn.turn_id, &action.id);
        if let SandboxConfig::Seatbelt(config) = &sandbox_config
            && bubblewrap_applies
            && !sandbox_bypassed
        {
            let evaluation = permission_evaluation.ok_or_else(|| {
                MezError::invalid_state(
                    "Seatbelt dispatch requires the retained structured permission evaluation",
                )
            })?;
            let signature = self
                .pane_environment_signature(&turn.pane_id)
                .cloned()
                .ok_or_else(|| {
                    MezError::invalid_state("pane environment is unavailable for Seatbelt dispatch")
                })?;
            let environment_request = mez_agent::shell::PaneEnvironmentRequest::new(
                self.configured_permissions()
                    .env_whitelist
                    .requested_names
                    .clone(),
            )
            .map_err(|error| MezError::invalid_args(error.message()))?;
            let environment_profile =
                if matches!(action.payload, AgentActionPayload::ApplyPatch { .. }) {
                    crate::runtime::BubblewrapEnvironmentProfile::SemanticPatchNoForwarding
                } else {
                    crate::runtime::BubblewrapEnvironmentProfile::ConfiguredForwarding
                };
            let environment_evidence = self
                .bubblewrap_environment_evidence_for_action(
                    turn,
                    &action.id,
                    &environment_request,
                    environment_profile,
                )
                .ok_or_else(|| {
                    MezError::invalid_state(
                        "pane environment evidence is unavailable for Seatbelt dispatch",
                    )
                })?;
            let child_shell_path = program_dialect
                .interpreter_path()
                .unwrap_or(&signature.shell_path);
            let probe_plan = crate::security::sandbox::seatbelt_capability_probe_plan(
                config,
                child_shell_path,
                &signature,
                &environment_evidence,
            )
            .map_err(|error| MezError::invalid_state(error.message()))?;
            let cache_key = crate::security::sandbox::seatbelt_capability_cache_key(
                &turn.pane_id,
                &signature.stable_hash(),
                self.session.config_generation,
                &probe_plan,
            )
            .map_err(|error| MezError::invalid_state(error.message()))?;
            self.seatbelt_capability(&cache_key).ok_or_else(|| {
                MezError::invalid_state(
                    "Seatbelt capability is unavailable for the active pane environment",
                )
            })?;
            let maximum_authority = self.bubblewrap_path_scopes_for_turn(turn, evaluation)?;
            let policy = crate::security::sandbox::effective_sandbox_policy_for_authority(
                &maximum_authority,
                evaluation,
                matches!(action.payload, AgentActionPayload::ApplyPatch { .. }),
                self.configured_permissions().resources.network_policy,
                config.network,
                config.environment,
            )
            .map_err(|error| MezError::invalid_state(error.message()))?;
            let home_directory = signature.home_directory.as_deref().ok_or_else(|| {
                MezError::invalid_state("canonical pane home is unavailable for Seatbelt dispatch")
            })?;
            let artifacts = crate::security::sandbox::prepare_seatbelt_workload_artifacts(
                Path::new(home_directory),
                command,
                input_sidecar,
            )
            .map_err(|error| MezError::invalid_state(error.message()))?;
            let child_launcher = std::env::current_exe()
                .and_then(std::fs::canonicalize)
                .map_err(|error| {
                    MezError::invalid_state(format!(
                        "Seatbelt child launcher discovery failed: {error}"
                    ))
                })?;
            let child_launcher = child_launcher.to_str().ok_or_else(|| {
                MezError::invalid_state("Seatbelt child launcher path is not UTF-8")
            })?;
            let launch_plan = crate::security::sandbox::seatbelt::compile_seatbelt_launch_plan(
                crate::security::sandbox::seatbelt::SeatbeltCompileRequest {
                    config,
                    policy: &policy,
                    child_shell_path,
                    child_launcher_path: child_launcher,
                    command_file_path: &artifacts.command_file_path.to_string_lossy(),
                    environment_file_path: &artifacts.environment_file_path.to_string_lossy(),
                    home_directory: &artifacts.home_directory.to_string_lossy(),
                    temporary_directory: &artifacts.temporary_directory.to_string_lossy(),
                    user_name: &signature.user,
                    environment_evidence: &environment_evidence,
                    stateful,
                    interactive,
                },
            )
            .map_err(|error| MezError::invalid_state(error.message()))?;
            artifacts
                .write_environment_document(&launch_plan.environment_document)
                .map_err(|error| MezError::invalid_state(error.message()))?;
            sandbox_audit_summary = Some(launch_plan.audit_summary.clone());
            transaction = transaction.with_child_launch(
                launch_plan
                    .child_launch
                    .with_status_fd(crate::security::sandbox::SANDBOX_STATUS_FD)?,
            );
            seatbelt_workload_lease = Some(artifacts.lease);
        }
        if let SandboxConfig::Bubblewrap(config) = sandbox_config
            && bubblewrap_applies
            && !sandbox_bypassed
        {
            let evaluation = permission_evaluation.ok_or_else(|| {
                MezError::invalid_state(
                    "Bubblewrap dispatch requires the retained structured permission evaluation",
                )
            })?;
            let signature = self
                .pane_environment_signature(&turn.pane_id)
                .cloned()
                .ok_or_else(|| {
                    MezError::invalid_state(
                        "pane environment is unavailable for Bubblewrap dispatch",
                    )
                })?;
            let identity = crate::security::sandbox::resolve_sandbox_identity(
                &config.group_whitelist,
                &signature,
            )
            .map_err(|error| MezError::invalid_state(error.message()))?;
            for warning in &identity.mapping_warnings {
                self.append_sandbox_mapping_warning_once(
                    &turn.pane_id,
                    &format!(
                        "{}:{}:{}",
                        warning.mapping_kind, warning.configured_value, warning.reason
                    ),
                    &format!(
                        "{} `{}` ({})",
                        warning.mapping_kind, warning.configured_value, warning.reason
                    ),
                )?;
            }
            let evidence = self.select_bubblewrap_workload_evidence(
                turn,
                action,
                &config,
                &signature,
                identity,
                program_dialect.interpreter_path(),
            )?;
            let maximum_authority = self.bubblewrap_path_scopes_for_turn(turn, evaluation)?;
            let trusted_project_root = self.trusted_agent_project_root_for_pane(&turn.pane_id);
            let managed_home = match (
                self.integration.config_root(),
                trusted_project_root.as_ref(),
            ) {
                (Some(config_root), Some(project_root)) => {
                    let (home, activity_lock) =
                        crate::security::sandbox::prepare_bubblewrap_managed_home_for_workload_with_identity(
                            config_root,
                            project_root,
                            &evidence.identity,
                        )
                        .map_err(|error| MezError::invalid_state(error.message()))?;
                    managed_home_activity_lock = Some(activity_lock);
                    Some(home)
                }
                _ => None,
            };
            let launch_plan = match evidence.compile(
                BubblewrapPaneWorkloadPolicy {
                    config: &config,
                    network_policy: self.configured_permissions().resources.network_policy,
                    maximum_authority: &maximum_authority,
                    evaluation,
                    preserve_maximum_authority: matches!(
                        action.payload,
                        AgentActionPayload::ApplyPatch { .. }
                    ),
                    pane_home_directory: signature.home_directory.as_deref().map(Path::new),
                    stateful,
                    interactive,
                },
                managed_home.as_ref(),
            ) {
                Ok(launch_plan) => launch_plan,
                Err(error)
                    if evaluation.decision == mez_agent::permissions::RuleDecision::Allow
                        && error.kind().approval_fallback_eligible() =>
                {
                    return Ok(ShellActionDispatchOutcome::SandboxFallbackEligible {
                        backend: crate::runtime::SandboxBackend::Bubblewrap,
                        marker: marker_id,
                        proof: format!("{}: {}", error.kind().as_str(), error.message()),
                    });
                }
                Err(error) => return Err(MezError::invalid_state(error.message())),
            };
            sandbox_audit_summary = Some(launch_plan.audit_summary.clone());
            transaction = transaction.with_child_launch(bubblewrap_pane_child_launch(launch_plan)?);
        }
        let input = self.render_pane_shell_input(
            transaction,
            &marker_id,
            command,
            classification,
            stateful,
        )?;
        let is_internal_apply_patch_write_phase =
            matches!(action.payload, AgentActionPayload::ApplyPatch { .. })
                && apply_patch_transaction_phase(command)
                    == Some(ApplyPatchTransactionPhase::Write);
        let apply_patch_read_path =
            if matches!(action.payload, AgentActionPayload::ApplyPatch { .. })
                && apply_patch_transaction_phase(command) == Some(ApplyPatchTransactionPhase::Read)
            {
                self.agent
                    .apply_patch_batch_states
                    .get(&Self::apply_patch_batch_state_key(
                        &turn.turn_id,
                        &action.id,
                    ))
                    .and_then(|state| state.current_path.clone())
            } else {
                None
            };
        let emitted_action_log = if is_internal_apply_patch_write_phase {
            false
        } else if let Some(path) = apply_patch_read_path {
            if let Some(execution) = execution {
                self.queue_ordered_provider_header_with_text(
                    &turn.pane_id,
                    execution,
                    action,
                    format!("apply patch: {path}"),
                )?;
                self.flush_ordered_provider_headers(&turn.pane_id, execution)?;
            } else {
                self.append_agent_action_execution_header_to_terminal_buffer(
                    &turn.pane_id,
                    action,
                    &format!("apply patch: {path}"),
                )?;
            }
            true
        } else if let Some(execution) = execution {
            let queued = self.queue_ordered_provider_header(&turn.pane_id, execution, action)?;
            self.flush_ordered_provider_headers(&turn.pane_id, execution)?;
            queued
        } else {
            self.append_agent_action_execution_text_to_terminal_buffer(&turn.pane_id, action)?
        };
        let is_model_shell_command =
            matches!(action.payload, AgentActionPayload::ShellCommand { .. });
        let should_emit_fallback_action_status = (self.agent_verbose_enabled(&turn.pane_id)
            || !is_model_shell_command)
            && !is_internal_apply_patch_write_phase
            && !emitted_action_log;
        if should_emit_fallback_action_status
            && (!is_model_shell_command || !preview_already_presented)
        {
            let emitted_thinking = self.append_agent_action_model_thinking_to_terminal_buffer(
                &turn.pane_id,
                action,
                execution,
            )?;
            if !emitted_thinking {
                self.append_agent_status_text_to_terminal_buffer(
                    &turn.pane_id,
                    &runtime_agent_shell_status(action, "shell command"),
                )?;
            }
        }
        if !preview_already_presented
            && !is_internal_apply_patch_write_phase
            && (is_model_shell_command
                || !emitted_action_log
                || self.agent_verbose_enabled(&turn.pane_id))
        {
            if let Some(execution) = execution {
                self.queue_ordered_provider_transaction_command(
                    &turn.pane_id,
                    execution,
                    action,
                    command,
                    &marker_id,
                )?;
            } else {
                self.append_agent_command_preview_to_terminal_buffer(&turn.pane_id, command)?;
            }
        }
        self.transfer_prepared_pane_shell_action(
            turn,
            action,
            command,
            permission_evaluation,
            PreparedPaneShellTransfer {
                owner: transfer_owner,
                budget_permit: None,
                marker_id,
                adapter_instance,
                shell_identity,
                input,
                stateful,
                classification,
                effective_timeout_ms,
                previous_readiness,
                sandbox_audit_summary,
                managed_home_activity_lock,
                seatbelt_workload_lease,
            },
        )
    }

    /// Renders the caller's configured transaction without acquiring a resource,
    /// publishing a preview, registering the marker or sending the bytes.
    fn render_pane_shell_input(
        &self,
        transaction: ShellTransaction,
        marker_id: &str,
        command: &str,
        classification: ShellClassification,
        stateful: bool,
    ) -> Result<RenderedPaneShellInput> {
        let transaction = transaction
            .with_output_transport(if stateful {
                ShellTransactionOutputTransport::Raw
            } else {
                ShellTransactionOutputTransport::Base64
            })
            .with_output_max_raw_bytes(shell_transaction_output_max_raw_bytes(command));
        let transaction_input = if stateful {
            transaction.render_stateful_for_classification_input(classification)
        } else {
            transaction.render_for_classification_input(classification)
        };
        self.require_generated_shell_input(&transaction_input)?;
        let mut wrapper = transaction_input.wrapper.clone();
        if !wrapper.ends_with('\n') {
            wrapper.push('\n');
        }
        let payload_len = transaction_input
            .receiver_payload
            .len()
            .saturating_add(transaction_input.payload.len());
        let receiver_payload = (!transaction_input.receiver_payload.is_empty()).then(|| {
            mez_mux::process::ShellInputDelivery::receiver_acknowledged(
                transaction_input.receiver_payload.clone().into_bytes(),
                marker_id.to_owned(),
                true,
            )
        });
        Ok(RenderedPaneShellInput {
            wrapper,
            transaction_input,
            receiver_payload,
            payload_len,
        })
    }

    /// Selects the exact cached capability for the workload's forwarding and
    /// interpreter profile. The caller owns policy, diagnostics and all work
    /// needed to use this evidence, including path qualification and transfer.
    fn select_bubblewrap_workload_evidence(
        &self,
        turn: &AgentTurnRecord,
        action: &AgentAction,
        config: &crate::runtime::config::BubblewrapConfig,
        signature: &mez_agent::EnvironmentSignature,
        identity: crate::security::sandbox::ResolvedSandboxIdentity,
        child_shell_path: Option<&str>,
    ) -> Result<BubblewrapWorkloadEvidence> {
        let environment_request = mez_agent::shell::PaneEnvironmentRequest::new(
            self.configured_permissions()
                .env_whitelist
                .requested_names
                .clone(),
        )
        .map_err(|error| MezError::invalid_args(error.message()))?;
        let environment_profile = if matches!(action.payload, AgentActionPayload::ApplyPatch { .. })
        {
            crate::runtime::BubblewrapEnvironmentProfile::SemanticPatchNoForwarding
        } else {
            crate::runtime::BubblewrapEnvironmentProfile::ConfiguredForwarding
        };
        let environment = self
            .bubblewrap_environment_evidence_for_action(
                turn,
                &action.id,
                &environment_request,
                environment_profile,
            )
            .ok_or_else(|| {
                MezError::invalid_state(
                    "pane environment evidence is unavailable for Bubblewrap dispatch",
                )
            })?;
        let child_shell_path = child_shell_path.unwrap_or(&signature.shell_path);
        let (cache_key, _) = self.bubblewrap_plan_and_key_for_pane(
            &turn.pane_id,
            config,
            signature,
            &identity,
            &environment,
            Some(child_shell_path),
        )?;
        let capability = self.bubblewrap_capability(&cache_key).ok_or_else(|| {
            MezError::invalid_state(
                "Bubblewrap capability is unavailable for the active pane environment",
            )
        })?;
        Ok(BubblewrapWorkloadEvidence {
            cache_key,
            capability,
            environment,
            identity,
            child_shell_path: child_shell_path.to_owned(),
        })
    }

    /// Compiles a candidate for the current retained slot without acquiring a
    /// home, publishing diagnostics, reserving a writer grant, or sending input.
    /// Missing or unsupported evidence leaves the action retained and unissued.
    pub(crate) fn select_budget_pane_workload_plan(
        &self,
        turn: &AgentTurnRecord,
    ) -> Result<BudgetPaneWorkloadCandidate> {
        let (execution, action, slot) = self
            .budget_pane_shell_slot(turn)
            .ok_or_else(|| MezError::conflict("staged pane workload slot is no longer eligible"))?;
        if let Some(cwd) = self.agent_effective_working_directory(&turn.pane_id)
            && let Some(denial) = self.implicit_project_authority_denial_at(
                turn,
                &cwd,
                self.sandbox_bypass_approved_for_action(&turn.turn_id, &action.id),
            )
        {
            return Err(denial);
        }
        if matches!(action.payload, AgentActionPayload::ApplyPatch { .. }) {
            return self.select_budget_pane_patch_plan(turn, execution, action, slot);
        }
        let backend = self.sandbox_config_for_pane(&turn.pane_id);
        let mut policy_only_scopes = None;
        let evaluation = match &backend {
            SandboxConfig::PolicyOnly => {
                let pane = &turn.pane_id;
                // The effective enum can also be an unauthored platform default.
                // Only a pane-owned override qualifies for this staged lane.
                if !self.pane_has_sandbox_override(pane) {
                    return Err(MezError::forbidden(
                        "staged PolicyOnly workload requires a pane override",
                    ));
                }
                let scopes = self.budget_policy_only_cwd_evidence(pane).ok_or_else(|| {
                    MezError::conflict("staged PolicyOnly workload requires cwd evidence")
                })?;
                let evaluation =
                    self.budget_pane_workload_shell_evaluation(turn, action, slot, Some(&scopes));
                policy_only_scopes = Some(scopes);
                evaluation
            }
            SandboxConfig::Bubblewrap(_) => {
                self.budget_pane_scoped_shell_evaluation(turn, action, slot)
            }
            SandboxConfig::Seatbelt(_) => {
                return Err(MezError::conflict(
                    "staged pane workload has no qualified Seatbelt plan",
                ));
            }
        }
        .ok_or_else(|| {
            MezError::forbidden("staged pane workload requires current scoped permission")
        })?;
        let plan = local_action_plan(action)?.ok_or_else(|| {
            MezError::invalid_state("staged pane workload requires a local shell plan")
        })?;
        let endpoint = self
            .adapter_owned_pane_process_instance(&turn.pane_id)
            .ok_or_else(|| {
                MezError::conflict("staged pane workload requires an exact process adapter")
            })?;
        if !self.pane_process_instance_is_current(&endpoint) {
            return Err(MezError::conflict(
                "staged pane workload process adapter changed",
            ));
        }
        if plan.program_dialect != LocalProgramDialect::PaneNative {
            return Err(MezError::conflict(
                "staged pane workload requires the pane-native dialect",
            ));
        }
        let shell_identity = self.shell_execution_identity_for_pane(&turn.pane_id)?;
        let confinement = if let SandboxConfig::Bubblewrap(config) = backend {
            Some(Box::new(self.select_budget_bubblewrap_workload(
                turn,
                action,
                &shell_identity,
                config,
                &evaluation,
                (plan.stateful, plan.interactive),
            )?))
        } else {
            None
        };
        Ok(BudgetPaneWorkloadCandidate {
            turn: turn.clone(),
            occurrence: crate::runtime::service_state::BudgetCapabilityProbeOwner {
                agent_id: turn.agent_id.clone(),
                conversation_id: turn.conversation_id.clone(),
                group: super::provider_execution::provider_log_execution_group_id(execution)?,
                action: action.clone(),
                slot: slot.clone(),
            },
            endpoint,
            shell_identity,
            plan,
            evaluation,
            approval: policy_only_scopes.as_ref().and_then(|scopes| {
                self.current_budget_pane_approval(turn, action, slot, scopes)
                    .cloned()
            }),
            policy_only_scopes,
            confinement,
            patch: None,
            config_generation: self.session.config_generation,
        })
    }

    /// Only admit a generated read or the exact retained follow-up authorized
    /// by the same pane, original occurrence and live explicit path evidence.
    fn select_budget_pane_patch_plan(
        &self,
        turn: &AgentTurnRecord,
        execution: &super::AgentTurnExecution,
        action: &AgentAction,
        slot: &super::ActionResult,
    ) -> Result<BudgetPaneWorkloadCandidate> {
        use crate::runtime::service_state::{
            BudgetCapabilityProbeOwner, RuntimeBudgetPanePatchOrigin,
        };
        use mez_agent::permissions::{ResolvedPathKind, ResolvedPathObjectKind};
        let pane = &turn.pane_id;
        let request = self
            .budget_pane_patch_request(turn, action, slot)
            .ok_or_else(|| MezError::forbidden("staged pane patch is not qualified"))?;
        let [path] = request.additional_paths.as_slice() else {
            return Err(MezError::conflict("staged pane patch requires one target"));
        };
        let scopes = self
            .complete_path_scopes_for_pane_request(pane, &request)?
            .ok_or_else(|| {
                MezError::conflict("staged pane patch requires complete target resolution")
            })?;
        let evidence = scopes
            .path_evidence
            .get(path)
            .ok_or_else(|| MezError::conflict("staged pane patch target was not resolved"))?;
        let target = Path::new(&evidence.canonical_path);
        if !matches!(
            (evidence.kind, evidence.object_kind),
            (ResolvedPathKind::Existing, ResolvedPathObjectKind::File)
                | (
                    ResolvedPathKind::CreateTarget,
                    ResolvedPathObjectKind::Directory
                )
        ) || target == Path::new(&scopes.current_directory)
            || !target.starts_with(&scopes.current_directory)
        {
            return Err(MezError::forbidden(
                "staged pane patch target is outside the current working directory or is not a file",
            ));
        }
        let evaluation = self
            .budget_pane_patch_evaluation(turn, slot, None)
            .ok_or_else(|| MezError::forbidden("staged pane patch requires current permission"))?;
        let endpoint = self
            .adapter_owned_pane_process_instance(pane)
            .filter(|endpoint| self.pane_process_instance_is_current(endpoint))
            .ok_or_else(|| {
                MezError::conflict("staged pane patch requires a current process adapter")
            })?;
        let shell_identity = self.shell_execution_identity_for_pane(pane)?;
        let signature = self.pane_environment_signature(pane).ok_or_else(|| {
            MezError::conflict("staged pane patch requires a certified environment")
        })?;
        let occurrence = BudgetCapabilityProbeOwner {
            agent_id: turn.agent_id.clone(),
            conversation_id: turn.conversation_id.clone(),
            group: super::provider_execution::provider_log_execution_group_id(execution)?,
            action: action.clone(),
            slot: slot.clone(),
        };
        let origin = Box::new(RuntimeBudgetPanePatchOrigin {
            owner: occurrence.clone(),
            endpoint: endpoint.clone(),
            shell: shell_identity.clone(),
            environment_hash: signature.stable_hash(),
            config_generation: self.session.config_generation,
        });
        let boundary = super::ApplyPatchPathBoundary::ExactPaneTarget {
            working_directory: scopes.current_directory.clone(),
            target: evidence.canonical_path.clone(),
        };
        let (plan, initial_target) = match self.pending_pane_patch_phase(&turn.turn_id, &action.id)
        {
            Some(pending)
                if pending.budget_origin.as_ref() == Some(&origin)
                    && pending.path_boundary == boundary =>
            {
                (pending.plan.clone(), None)
            }
            Some(_) => {
                return Err(MezError::conflict(
                    "staged pane patch read authority changed",
                ));
            }
            None => (
                super::apply_patch_read_plan_for_paths_with_boundary(
                    &std::collections::BTreeSet::from([path.clone()]),
                    &boundary,
                ),
                Some(path.clone()),
            ),
        };
        if self.has_unqualified_pre_shell_hooks(&super::runtime_pre_shell_hook_payload(
            turn,
            action,
            &plan.command,
        )) {
            return Err(MezError::forbidden(
                "staged pane patch requires an unhooked phase",
            ));
        }
        Ok(BudgetPaneWorkloadCandidate {
            turn: turn.clone(),
            occurrence,
            endpoint,
            shell_identity,
            plan,
            evaluation,
            policy_only_scopes: Some(scopes),
            confinement: None,
            patch: Some(Box::new(BudgetPanePatchPhase {
                boundary,
                origin,
                initial_target,
            })),
            approval: None,
            config_generation: self.session.config_generation,
        })
    }

    fn select_budget_bubblewrap_workload(
        &self,
        turn: &AgentTurnRecord,
        action: &AgentAction,
        shell_identity: &crate::runtime::processes::RuntimePaneShellExecutionIdentity,
        config: crate::runtime::config::BubblewrapConfig,
        evaluation: &PermissionEvaluation,
        stateful_and_interactive: (bool, bool),
    ) -> Result<BudgetBubblewrapWorkload> {
        let maximum_authority = self.complete_bubblewrap_path_scopes_for_turn(turn, evaluation)?;
        let signature = self
            .pane_environment_signature(&turn.pane_id)
            .ok_or_else(|| {
                MezError::conflict("staged pane workload requires a certified environment")
            })?;
        let shell_path = shell_identity.shell_path().to_str().ok_or_else(|| {
            MezError::invalid_state("staged pane workload shell path is not UTF-8")
        })?;
        let identity =
            crate::security::sandbox::resolve_sandbox_identity(&config.group_whitelist, signature)
                .map_err(|error| MezError::invalid_state(error.message()))?;
        let evidence = self.select_bubblewrap_workload_evidence(
            turn,
            action,
            &config,
            signature,
            identity,
            Some(shell_path),
        )?;
        // Do not canonicalize project paths here or use the reporting cache
        // as authority. A configured home with any stored trust decision needs
        // separate qualification; do not silently compile without that home.
        if self.integration.config_root().is_some()
            && self
                .integration
                .project_trust_store()
                .is_some_and(|store| store.records().next().is_some())
        {
            return Err(MezError::conflict(
                "staged pane workload requires separately qualified managed-home evidence",
            ));
        }
        let network_policy = self.configured_permissions().resources.network_policy;
        let capability_key = evidence.cache_key.clone();
        let launch_plan = evidence
            .compile(
                BubblewrapPaneWorkloadPolicy {
                    config: &config,
                    network_policy,
                    maximum_authority: &maximum_authority,
                    evaluation,
                    preserve_maximum_authority: false,
                    pane_home_directory: signature.home_directory.as_deref().map(Path::new),
                    stateful: stateful_and_interactive.0,
                    interactive: stateful_and_interactive.1,
                },
                None,
            )
            .map_err(|error| MezError::invalid_state(error.message()))?;
        Ok(BudgetBubblewrapWorkload {
            config,
            capability_key,
            network_policy,
            maximum_authority,
            launch_plan,
        })
    }

    /// Transfer the exact joined grant. Local errors preserve the original
    /// response rather than being mistaken for a failed provider request.
    pub(crate) fn transfer_budget_pane_workload(
        &mut self,
        permit: super::token_budget::activity::RuntimeBudgetPaneWorkloadPermit,
    ) -> Result<BudgetPaneWorkloadTransfer> {
        let Some((candidate, _)) = self.budget_pane_workload_render_source(&permit) else {
            return Ok(BudgetPaneWorkloadTransfer::Deferred);
        };
        let turn_id = candidate.turn.turn_id.clone();
        match self.try_transfer_budget_pane_workload(permit) {
            Ok(disposition) => Ok(disposition),
            Err(error) => {
                // An ordinary error precedes input publication: the adapter
                // validates before enqueue and audit refusal is a distinct
                // post-handoff outcome. Do not replace the response or replay.
                let Some(source) = self.capture_provider_failure_source(&turn_id) else {
                    return Err(error);
                };
                self.retain_provider_failure_refusal(
                    source,
                    &error,
                    MezError::invalid_state(
                        "pane workload transfer refused before input; original action retained",
                    ),
                );
                Ok(BudgetPaneWorkloadTransfer::UnissuedRefused)
            }
        }
    }

    #[cfg(test)]
    pub(crate) fn refuse_pane_workload_before_input_for_tests(&mut self) {
        self.agent
            .budget_memberships
            .fail_pane_workload_before_input = true;
    }

    fn try_transfer_budget_pane_workload(
        &mut self,
        permit: super::token_budget::activity::RuntimeBudgetPaneWorkloadPermit,
    ) -> Result<BudgetPaneWorkloadTransfer> {
        #[cfg(test)]
        if std::mem::take(
            &mut self
                .agent
                .budget_memberships
                .fail_pane_workload_before_input,
        ) {
            return Err(MezError::conflict(
                "fixture pane workload preparation refused",
            ));
        }
        self.refresh_project_trust_store_from_disk_if_changed()?;
        let Some((candidate, marker)) = self.budget_pane_workload_render_source(&permit) else {
            return Ok(BudgetPaneWorkloadTransfer::Deferred);
        };
        let turn = candidate.turn.clone();
        let action = candidate.occurrence.action.clone();
        let evaluation = candidate.evaluation.clone();
        let plan = candidate.plan.clone();
        let approval = candidate.approval.clone();
        let patch = candidate.patch.as_deref().map(|patch| {
            (
                patch.boundary.clone(),
                patch.origin.clone(),
                patch.initial_target.clone(),
            )
        });
        let marker_id = marker.as_str().to_owned();
        let shell_identity = candidate.shell_identity.clone();
        let classification = shell_identity.classification();
        let transaction = ShellTransaction::new(
            marker.clone(),
            &turn.turn_id,
            &turn.agent_id,
            &turn.pane_id,
            shell_identity.shell_path(),
            &plan.command,
        )?;
        let mut transaction = self
            .configure_shell_transaction_for_pane(&turn.pane_id, transaction)
            .with_input_sidecar(plan.input_sidecar.clone());
        if let Some(interpreter) = plan.program_dialect.interpreter_path() {
            transaction = transaction.with_child_launch(ShellChildLaunch::new(
                interpreter,
                vec![ShellChildArgument::MaterializedCommandFile],
            )?);
        }
        let sandbox_audit_summary = if let Some(confinement) = &candidate.confinement {
            transaction = transaction.with_child_launch(bubblewrap_pane_child_launch(
                confinement.launch_plan.clone(),
            )?);
            Some(confinement.launch_plan.audit_summary.clone())
        } else {
            None
        };
        let input = self.render_pane_shell_input(
            transaction,
            &marker_id,
            &plan.command,
            classification,
            plan.stateful,
        )?;
        let prepared = PreparedPaneShellTransfer {
            owner: PaneShellTransferOwner::capture(&turn, &action),
            marker_id,
            adapter_instance: Some(candidate.endpoint.clone()),
            shell_identity,
            input,
            stateful: plan.stateful,
            classification,
            effective_timeout_ms: mez_agent::agent_shell_timeout_ms(
                turn.started_at_unix_seconds,
                turn.deadline_at_unix_millis,
                current_unix_millis(),
                plan.timeout_ms,
            )
            .ok_or_else(|| MezError::conflict("staged pane workload deadline elapsed"))?,
            previous_readiness: self.pane_readiness_state(&turn.pane_id),
            sandbox_audit_summary,
            managed_home_activity_lock: None,
            seatbelt_workload_lease: None,
            budget_permit: Some(permit),
        };
        let outcome = self.transfer_prepared_pane_shell_action(
            &turn,
            &action,
            &plan.command,
            Some(&evaluation),
            prepared,
        )?;
        if matches!(
            outcome,
            ShellActionDispatchOutcome::Dispatched
                | ShellActionDispatchOutcome::PaneTransferAuditRefused(_)
        ) {
            if let Some((boundary, origin, initial_target)) = patch {
                self.adopt_issued_budget_pane_patch_phase(
                    &turn,
                    &action,
                    boundary,
                    origin,
                    initial_target,
                );
            }
            if let Some(approval) = approval {
                self.retire_issued_budget_pane_approval(&turn.turn_id, &approval);
            }
        }
        match outcome {
            ShellActionDispatchOutcome::Dispatched => Ok(BudgetPaneWorkloadTransfer::Issued),
            ShellActionDispatchOutcome::BudgetPaneTransferDeferred => {
                Ok(BudgetPaneWorkloadTransfer::Deferred)
            }
            ShellActionDispatchOutcome::PaneTransferAuditRefused(error) => {
                if let Some(source) = self.capture_provider_failure_source(&turn.turn_id) {
                    self.retain_provider_failure_refusal(
                        source,
                        &error,
                        MezError::invalid_state(
                            "pane shell transfer already handed off; automatic replay disabled",
                        ),
                    );
                }
                Ok(BudgetPaneWorkloadTransfer::IssuedAuditRefused)
            }
            _ => Err(MezError::invalid_state(
                "staged pane workload returned an unexpected transfer outcome",
            )),
        }
    }

    /// Register the original transaction before writing its wrapper. Keep the
    /// existing audit and teardown ordering on both transfer outcomes.
    fn transfer_prepared_pane_shell_action(
        &mut self,
        turn: &AgentTurnRecord,
        action: &AgentAction,
        command: &str,
        permission_evaluation: Option<&PermissionEvaluation>,
        prepared: PreparedPaneShellTransfer,
    ) -> Result<ShellActionDispatchOutcome> {
        let PreparedPaneShellTransfer {
            owner,
            budget_permit,
            marker_id,
            adapter_instance,
            shell_identity,
            input:
                RenderedPaneShellInput {
                    wrapper,
                    transaction_input,
                    receiver_payload,
                    payload_len,
                },
            stateful,
            classification,
            effective_timeout_ms,
            previous_readiness,
            sandbox_audit_summary,
            managed_home_activity_lock,
            seatbelt_workload_lease,
        } = prepared;
        if !owner.matches(turn, action) {
            return Err(MezError::conflict(
                "prepared pane shell transfer owner changed",
            ));
        }
        if self.adapter_owned_pane_process_instance(&turn.pane_id) != adapter_instance
            || adapter_instance
                .as_ref()
                .is_some_and(|instance| !self.pane_process_instance_is_current(instance))
        {
            return Err(MezError::conflict(
                "prepared pane shell transfer target changed",
            ));
        }
        self.require_pane_ready_for_agent_command(&turn.pane_id)?;
        if self.shell_execution_identity_for_pane(&turn.pane_id)? != shell_identity {
            return Err(MezError::conflict(
                "prepared pane shell transfer identity changed",
            ));
        }
        self.ensure_new_pane_shell_input_owner(&marker_id, adapter_instance.as_ref())?;
        let kind = if let Some(permit) = budget_permit {
            let Some((candidate, marker)) = self.budget_pane_workload_render_source(&permit) else {
                return Ok(ShellActionDispatchOutcome::BudgetPaneTransferDeferred);
            };
            if &candidate.turn != turn
                || &candidate.occurrence.action != action
                || candidate.plan.command != command
                || marker.as_str() != marker_id
                || adapter_instance.as_ref() != Some(&candidate.endpoint)
                || candidate.shell_identity != shell_identity
            {
                return Ok(ShellActionDispatchOutcome::BudgetPaneTransferDeferred);
            }
            let owner = Box::new(candidate.occurrence.clone());
            if !self.consume_budget_pane_workload_permit(permit) {
                return Ok(ShellActionDispatchOutcome::BudgetPaneTransferDeferred);
            }
            RunningShellTransactionKind::BudgetAgentAction { owner }
        } else {
            RunningShellTransactionKind::AgentAction {
                action_id: action.id.clone(),
            }
        };
        // Preparation can take time; its earlier timeout is only an upper
        // bound. Use the same clock sample for the cap and transaction start.
        let started_at_unix_ms = current_unix_millis();
        let effective_timeout_ms = mez_agent::agent_shell_timeout_ms(
            turn.started_at_unix_seconds,
            turn.deadline_at_unix_millis,
            started_at_unix_ms,
            Some(effective_timeout_ms),
        )
        .ok_or_else(|| {
            MezError::invalid_state("agent turn deadline expired before pane shell transfer")
        })?;
        let wrapper_bytes = wrapper.len().saturating_add(payload_len);
        self.revoke_pane_readiness_override(
            &turn.pane_id,
            ReadinessOverrideRevocation::HarnessOwnedCommand,
        );
        self.set_pane_readiness(&turn.pane_id, PaneReadinessState::Busy);
        let readiness_trace = self.append_agent_trace_turn_event(
            &turn.pane_id,
            &turn.turn_id,
            &format!(
                "pane_readiness {} -> busy reason=shell_dispatch action={} marker={}",
                runtime_pane_readiness_state_name(previous_readiness),
                action.id,
                marker_id
            ),
        );
        if matches!(kind, RunningShellTransactionKind::BudgetAgentAction { .. }) {
            // An optional diagnostic cannot strand a staged pane in Busy.
            self.note_completion_optional_error(&turn.turn_id, readiness_trace);
        } else {
            readiness_trace?;
        }
        self.register_running_shell_transaction(
            marker_id.clone(),
            RunningShellTransactionRef {
                turn_id: turn.turn_id.clone(),
                kind,
                pane_id: turn.pane_id.clone(),
                command: command.to_string(),
                started_at_unix_ms,
                timeout_ms: Some(effective_timeout_ms),
                pending_input_payload: (!transaction_input.payload.is_empty()).then(|| {
                    mez_mux::process::ShellInputDelivery::receiver_acknowledged(
                        transaction_input.payload.into_bytes(),
                        marker_id.clone(),
                        transaction_input.payload_receiver_acknowledgements,
                    )
                }),
                observed_output_bytes: 0,
                observed_output_preview: String::new(),
                observed_output_truncated: false,
            },
            true,
        );
        if !stateful {
            self.register_encoded_shell_output_transaction(&marker_id);
        }
        if classification == ShellClassification::Fish && payload_len > 0 {
            self.require_shell_transaction_payload_receiver_ready(&marker_id);
        }
        if let Some(receiver_payload) = receiver_payload {
            self.register_shell_receiver_payload(&marker_id, receiver_payload);
        }
        if let Some(summary) = sandbox_audit_summary.as_ref() {
            self.register_sandboxed_shell_transaction_backend(&marker_id, summary);
        }
        if let Some(activity_lock) = managed_home_activity_lock {
            self.register_managed_home_activity_lock(&marker_id, activity_lock);
        }
        if let Some(lease) = seatbelt_workload_lease {
            self.register_seatbelt_workload_lease(&marker_id, lease);
        }
        let delivery = mez_mux::process::ShellInputDelivery::generated_source_for_transaction(
            wrapper.into_bytes(),
            marker_id.clone(),
        );
        let write = match adapter_instance {
            Some(instance) => self.write_pane_shell_delivery_to_instance(instance, delivery),
            None => self.write_runtime_pane_shell_delivery(&turn.pane_id, delivery),
        };
        if let Err(error) = write {
            self.remove_running_shell_transaction(&marker_id);
            self.clear_shell_transaction_protocol_state(&marker_id);
            self.set_pane_readiness(&turn.pane_id, PaneReadinessState::Degraded);
            return Err(error);
        }
        if let Err(error) = self.append_agent_shell_command_audit(
            turn,
            action,
            command,
            permission_evaluation,
            sandbox_audit_summary.as_ref(),
            "sent",
        ) {
            return Ok(ShellActionDispatchOutcome::PaneTransferAuditRefused(error));
        }
        let trace = self.append_agent_trace_turn_event(
            &turn.pane_id,
            &turn.turn_id,
            &format!(
                "pane_input accepted bytes={} action={} marker={}",
                wrapper_bytes, action.id, marker_id
            ),
        );
        self.note_completion_optional_error(&turn.turn_id, trace);
        let trace = self.append_agent_trace_turn_event(
            &turn.pane_id,
            &turn.turn_id,
            &format!(
                "shell_transaction inserted marker={} action={} command={}",
                marker_id,
                action.id,
                runtime_agent_terminal_preview(command)
            ),
        );
        self.note_completion_optional_error(&turn.turn_id, trace);
        Ok(ShellActionDispatchOutcome::Dispatched)
    }

    /// Registers one shell action for execution by an external worker.
    ///
    /// Native transport never writes to or reads from the pane PTY. The shell
    /// context is inferred from pane root-process metadata and the fully
    /// authorized request is detached from actor-owned state. Completion is
    /// fenced by turn, action, and marker before actor-side settlement.
    #[allow(
        clippy::too_many_arguments,
        reason = "mirrors the pane dispatch surface's per-action inputs"
    )]
    fn dispatch_native_shell_action(
        &mut self,
        turn: &AgentTurnRecord,
        action: &AgentAction,
        context: NativeShellContext,
        command: &str,
        execution: Option<&super::AgentTurnExecution>,
        preview_already_presented: bool,
        input_sidecar: Option<&str>,
        program_dialect: LocalProgramDialect,
        stateful: bool,
        interactive: bool,
        effective_timeout_ms: u64,
        permission_evaluation: &PermissionEvaluation,
    ) -> Result<ShellActionDispatchOutcome> {
        if stateful || interactive {
            return Err(MezError::invalid_args(
                "native transport does not serve stateful or interactive execution",
            ));
        }
        if !matches!(action.payload, AgentActionPayload::ShellCommand { .. }) {
            return Err(MezError::invalid_state(
                "spawned native shell accepts only shell_command",
            ));
        }
        let sandbox_config = self.sandbox_config_for_pane(&turn.pane_id);
        let permission_policy = self.permission_policy_for_turn(turn);
        let bubblewrap_applies =
            crate::runtime::config::sandbox_applies_to_policy(&sandbox_config, &permission_policy);
        let sandbox_bypassed = bubblewrap_applies
            && self.activate_sandbox_bypass_after_approval(&turn.turn_id, &action.id);
        let mut native_bubblewrap = None;
        let mut native_seatbelt = None;
        let mut capability_probe_only = false;
        let capability_probe = if bubblewrap_applies && !sandbox_bypassed {
            match &sandbox_config {
                SandboxConfig::Bubblewrap(_) => {
                    let dispatch = self.native_bubblewrap_dispatch_for_action(
                        turn,
                        action,
                        &context,
                        &sandbox_config,
                        permission_evaluation,
                        program_dialect,
                    )?;
                    let probe = dispatch
                        .capability_probe
                        .clone()
                        .map(crate::runtime::processes::NativeSandboxCapabilityProbe::Bubblewrap);
                    native_bubblewrap = Some(dispatch);
                    probe
                }
                SandboxConfig::Seatbelt(config) => {
                    let probe = self.native_seatbelt_capability_probe_for_action(
                        turn,
                        action,
                        &context,
                        config,
                        program_dialect,
                    )?;
                    match probe {
                        Some(probe) => {
                            capability_probe_only = true;
                            Some(
                                crate::runtime::processes::NativeSandboxCapabilityProbe::Seatbelt(
                                    probe,
                                ),
                            )
                        }
                        None => {
                            native_seatbelt = Some(self.native_seatbelt_dispatch_for_action(
                                turn,
                                action,
                                &context,
                                config,
                                permission_evaluation,
                                program_dialect,
                                command,
                                input_sidecar,
                            )?);
                            None
                        }
                    }
                }
                SandboxConfig::PolicyOnly => None,
            }
        } else {
            None
        };
        // A code-owned sandbox launcher receives only the launcher control
        // bucket. The compiled sandbox plan owns the payload environment, so the
        // outer launcher process must never carry pane credentials or workload
        // entries.
        let context = context.for_launch_role(NativeLaunchEnvironmentRole::for_native_dispatch(
            native_bubblewrap.is_some(),
            native_seatbelt.is_some(),
        ));
        let bubblewrap_activity_lease = native_bubblewrap
            .as_ref()
            .and_then(|dispatch| dispatch.activity_lease.clone());
        let seatbelt_workload_lease = native_seatbelt
            .as_ref()
            .map(|dispatch| dispatch.workload_lease.clone());
        let sandbox_audit_summary = native_bubblewrap
            .as_ref()
            .map(|dispatch| dispatch.audit_summary.clone())
            .or_else(|| {
                native_seatbelt
                    .as_ref()
                    .map(|dispatch| dispatch.audit_summary.clone())
            });
        let emitted_action_log = if let Some(execution) = execution {
            let queued = self.queue_ordered_provider_header(&turn.pane_id, execution, action)?;
            self.flush_ordered_provider_headers(&turn.pane_id, execution)?;
            queued
        } else {
            self.append_agent_action_execution_text_to_terminal_buffer(&turn.pane_id, action)?
        };
        if self.agent_verbose_enabled(&turn.pane_id)
            && !emitted_action_log
            && !preview_already_presented
        {
            let emitted_thinking = self.append_agent_action_model_thinking_to_terminal_buffer(
                &turn.pane_id,
                action,
                execution,
            )?;
            if !emitted_thinking {
                self.append_agent_status_text_to_terminal_buffer(
                    &turn.pane_id,
                    &runtime_agent_shell_status(action, "shell command"),
                )?;
            }
        }
        let marker = runtime_marker_for_action(turn, &action.id)?;
        if !preview_already_presented {
            if let Some(execution) = execution {
                self.queue_ordered_provider_transaction_command(
                    &turn.pane_id,
                    execution,
                    action,
                    command,
                    marker.as_str(),
                )?;
            } else {
                self.append_agent_command_preview_to_terminal_buffer(&turn.pane_id, command)?;
            }
        }
        let mut transaction = ShellTransaction::new(
            marker.clone(),
            &turn.turn_id,
            &turn.agent_id,
            &turn.pane_id,
            context.shell_path(),
            command,
        )?;
        if let Some(dispatch) = native_bubblewrap.as_ref() {
            transaction = transaction.with_child_launch(
                dispatch
                    .child_launch
                    .clone()
                    .with_status_fd(crate::security::sandbox::BUBBLEWRAP_STATUS_FD)?,
            );
        } else if let Some(dispatch) = native_seatbelt.as_ref() {
            transaction = transaction.with_child_launch(dispatch.child_launch.clone());
        } else if let Some(interpreter) = program_dialect.interpreter_path() {
            transaction = transaction.with_child_launch(ShellChildLaunch::new(
                interpreter,
                vec![ShellChildArgument::MaterializedCommandFile],
            )?);
        }
        let transaction = transaction
            .with_input_sidecar(input_sidecar.map(ToString::to_string))
            .with_output_transport(ShellTransactionOutputTransport::Raw)
            .with_output_max_raw_bytes(shell_transaction_output_max_raw_bytes(command));
        let started_at_unix_ms = current_unix_millis();
        let request = ShellExecutionRequest {
            action_id: action.id.clone(),
            transaction,
            timeout_ms: Some(effective_timeout_ms),
            interactive: false,
            stateful: false,
        };
        let key = (turn.turn_id.clone(), action.id.clone());
        if self
            .agent
            .pending_native_shell_dispatches
            .contains_key(&key)
            || self
                .agent
                .claimed_native_shell_dispatches
                .contains_key(&key)
        {
            return Err(MezError::conflict(
                "native shell action already has an active worker owner",
            ));
        }
        self.agent.pending_native_shell_dispatches.insert(
            key,
            RuntimeNativeShellDispatch {
                turn_id: turn.turn_id.clone(),
                action_id: action.id.clone(),
                marker: marker.as_str().to_string(),
                budget_claim: None,
                budget_worker_join: None,
                cancellation:
                    crate::runtime::processes::native_cancellation::NativeActionCancellation::new(),
                context,
                capability_probe,
                capability_probe_only,
                sandbox_backend: sandbox_audit_summary
                    .as_ref()
                    .map(|summary| summary.backend),
                bubblewrap_activity_lease,
                seatbelt_workload_lease,
                request,
                launch_reason:
                    crate::runtime::processes::launch_accounting::NativeLaunchReason::ShellCommand,
                started_at_unix_ms,
            },
        );
        self.append_agent_trace_turn_event(
            &turn.pane_id,
            &turn.turn_id,
            &format!(
                "action {} queued spawned_shell marker={}",
                action.id,
                marker.as_str()
            ),
        )?;
        self.append_agent_shell_command_audit(
            turn,
            action,
            command,
            Some(permission_evaluation),
            sandbox_audit_summary.as_ref(),
            "sent",
        )?;
        Ok(ShellActionDispatchOutcome::NativeDispatched)
    }

    /// Dispatches one ordinary shell action for focused sandbox-boundary tests.
    #[cfg(test)]
    pub(crate) fn dispatch_shell_action_to_pane_for_tests(
        &mut self,
        turn: &AgentTurnRecord,
        action: &AgentAction,
        command: &str,
        permission_evaluation: Option<&PermissionEvaluation>,
    ) -> Result<bool> {
        self.dispatch_shell_action_to_pane(
            turn,
            action,
            ShellActionDispatch {
                command,
                execution: None,
                preview_already_presented: false,
                input_sidecar: None,
                program_dialect: local_action_plan(action)?
                    .ok_or_else(|| {
                        MezError::invalid_state("shell dispatch requires a local action plan")
                    })?
                    .program_dialect,
                stateful: false,
                interactive: false,
                timeout_ms: None,
                permission_evaluation,
            },
        )
        .map(|outcome| matches!(outcome, ShellActionDispatchOutcome::Dispatched))
    }

    /// Exercises the actual final transfer with an already prepared wrapper.
    /// The caller owns the inert adapter and supplies the original turn clock.
    #[cfg(test)]
    pub(crate) fn transfer_prepared_pane_shell_for_tests(
        &mut self,
        turn: &AgentTurnRecord,
        action: &AgentAction,
        before_transfer: impl FnOnce(&mut Self, &mut AgentTurnRecord, &mut AgentAction),
    ) -> Result<()> {
        let wrapper = "pwd\n".to_owned();
        let shell_identity = self.shell_execution_identity_for_pane(&turn.pane_id)?;
        let prepared = PreparedPaneShellTransfer {
            owner: PaneShellTransferOwner::capture(turn, action),
            budget_permit: None,
            marker_id: runtime_marker_for_action(turn, &action.id)?
                .as_str()
                .to_owned(),
            adapter_instance: self.adapter_owned_pane_process_instance(&turn.pane_id),
            classification: shell_identity.classification(),
            shell_identity,
            input: RenderedPaneShellInput {
                transaction_input: mez_agent::ShellTransactionInput {
                    wrapper: wrapper.clone(),
                    receiver_payload: String::new(),
                    payload: String::new(),
                    payload_receiver_acknowledgements: false,
                },
                wrapper,
                receiver_payload: None,
                payload_len: 0,
            },
            stateful: false,
            effective_timeout_ms: 60_000,
            previous_readiness: PaneReadinessState::Ready,
            sandbox_audit_summary: None,
            managed_home_activity_lock: None,
            seatbelt_workload_lease: None,
        };
        let mut transfer_turn = turn.clone();
        let mut transfer_action = action.clone();
        before_transfer(self, &mut transfer_turn, &mut transfer_action);
        self.transfer_prepared_pane_shell_action(
            &transfer_turn,
            &transfer_action,
            "pwd",
            None,
            prepared,
        )
        .map(|_| ())
    }

    /// Ensures complete filesystem effects have exact pane-shell path evidence
    /// before Bubblewrap capability probing or workload compilation begins.
    pub(crate) fn ensure_bubblewrap_path_resolution_for_action(
        &mut self,
        turn: &AgentTurnRecord,
        action_id: &str,
        evaluation: Option<&PermissionEvaluation>,
    ) -> Result<bool> {
        let permission_policy = self.permission_policy_for_turn(turn);
        let sandbox_config = self.sandbox_config_for_pane(&turn.pane_id);
        if !crate::runtime::config::sandbox_applies_to_policy(&sandbox_config, &permission_policy) {
            return Ok(true);
        }
        self.ensure_implicit_project_authority_for_action(turn, false)?;
        let evaluation = evaluation.ok_or_else(|| {
            MezError::invalid_state(
                "Bubblewrap path resolution requires the retained permission evaluation",
            )
        })?;
        match self.pane_environment_authority(&turn.pane_id) {
            crate::runtime::processes::RuntimePaneEnvironmentAuthority::Certified => {}
            crate::runtime::processes::RuntimePaneEnvironmentAuthority::Pending => {
                self.dispatch_bootstrap_to_pane(&turn.pane_id)?;
                return Ok(false);
            }
            authority @ (crate::runtime::processes::RuntimePaneEnvironmentAuthority::Unavailable(_)
            | crate::runtime::processes::RuntimePaneEnvironmentAuthority::Unknown) => {
                return Err(MezError::invalid_state(
                    authority.failure_message().unwrap_or_else(|| {
                        "pane environment authority is unavailable".to_string()
                    }),
                ));
            }
        }
        let Some(request) = self.next_bubblewrap_path_resolution_request(turn, evaluation)? else {
            return Ok(true);
        };
        let _ = self.dispatch_action_path_resolution_to_pane(turn, action_id, request)?;
        Ok(false)
    }

    /// Selects the first missing path request in authority order: primary,
    /// child, then complete action effects. This does not refresh trust,
    /// bootstrap the environment, attach a waiter, or send any input. The
    /// caller must independently qualify current policy and pane authority.
    pub(in crate::runtime) fn next_bubblewrap_path_resolution_request(
        &self,
        turn: &AgentTurnRecord,
        evaluation: &PermissionEvaluation,
    ) -> Result<Option<mez_agent::shell::PanePathResolutionRequest>> {
        let primary = match self.primary_path_resolution_request(&turn.pane_id)? {
            Some(request) => match self.path_scopes_for_pane_request(&turn.pane_id, &request)? {
                Some(scopes) => scopes,
                None => return Ok(Some(request)),
            },
            None => self.path_scopes_for_pane(&turn.pane_id).ok_or_else(|| {
                MezError::invalid_state(
                    "Sandbox filesystem authority is unavailable: configure permissions.read_scopes/write_scopes or review the project and run /sandbox trust <project-root>",
                )
            })?,
        };
        match self.subagent_scope_declaration_for_turn(turn) {
            None => primary,
            Some(scope) => match Self::subagent_path_resolution_request(&scope)? {
                None => PathScopes::try_shell_resolved(
                    scope.current_directory,
                    Vec::new(),
                    Vec::new(),
                    Default::default(),
                )
                .map_err(|error| MezError::invalid_state(error.message()))?,
                Some(request) => {
                    let child = match self.path_scopes_for_pane_request(&turn.pane_id, &request)? {
                        Some(scopes) => scopes,
                        None => return Ok(Some(request)),
                    };
                    Self::validate_inherited_path_resolution(&scope, &child)?;
                    primary
                        .intersection(&child)
                        .map_err(|error| MezError::invalid_state(error.message()))?
                }
            },
        };
        let Some(request) = bubblewrap_action_path_resolution_request(evaluation)? else {
            return Ok(None);
        };
        Ok(self
            .path_scopes_for_pane_request(&turn.pane_id, &request)?
            .is_none()
            .then_some(request))
    }

    /// Returns the exact pane-resolved authority and effect evidence used to
    /// compile one Bubblewrap action.
    pub(crate) fn bubblewrap_path_scopes_for_turn(
        &self,
        turn: &AgentTurnRecord,
        evaluation: &PermissionEvaluation,
    ) -> Result<PathScopes> {
        self.bubblewrap_path_scopes_with_evidence(turn, evaluation, false)
    }

    /// Requires complete primary, child, and concrete-effect evidence for the
    /// staged lane. Reduced legacy authority cannot qualify a new claim.
    pub(in crate::runtime) fn complete_bubblewrap_path_scopes_for_turn(
        &self,
        turn: &AgentTurnRecord,
        evaluation: &PermissionEvaluation,
    ) -> Result<PathScopes> {
        if !self
            .configured_permissions()
            .resources
            .has_user_path_scope_declarations()
        {
            return Err(MezError::invalid_state(
                "Staged Bubblewrap dispatch requires explicitly configured path scopes",
            ));
        }
        self.bubblewrap_path_scopes_with_evidence(turn, evaluation, true)
    }

    fn bubblewrap_path_scopes_with_evidence(
        &self,
        turn: &AgentTurnRecord,
        evaluation: &PermissionEvaluation,
        require_complete: bool,
    ) -> Result<PathScopes> {
        let mut maximum =
            self.bubblewrap_maximum_path_scopes_with_evidence(turn, require_complete)?;
        let Some(request) = bubblewrap_action_path_resolution_request(evaluation)? else {
            return Ok(maximum);
        };
        let effects = self
            .bubblewrap_cached_path_scopes(&turn.pane_id, &request, require_complete)?
            .ok_or_else(|| {
                MezError::invalid_state(
                    "Bubblewrap dispatch requires resolved action filesystem effects",
                )
            })?;
        if effects.current_directory != maximum.current_directory {
            return Err(MezError::conflict(
                "Bubblewrap action effects were resolved in a different working directory",
            ));
        }
        // A degraded lookup cannot recover authority from the maximum when
        // it did not independently resolve every concrete effect.
        if request
            .additional_paths
            .iter()
            .any(|path| !effects.path_evidence.contains_key(path))
        {
            return Ok(effects);
        }
        maximum.path_evidence.extend(effects.path_evidence);
        Ok(maximum)
    }

    /// Returns the exact pane-resolved maximum authority for one turn.
    fn bubblewrap_maximum_path_scopes_for_turn(
        &self,
        turn: &AgentTurnRecord,
    ) -> Result<PathScopes> {
        self.bubblewrap_maximum_path_scopes_with_evidence(turn, false)
    }

    fn bubblewrap_cached_path_scopes(
        &self,
        pane_id: &str,
        request: &mez_agent::shell::PanePathResolutionRequest,
        require_complete: bool,
    ) -> Result<Option<PathScopes>> {
        if require_complete {
            self.complete_path_scopes_for_pane_request(pane_id, request)
        } else {
            self.path_scopes_for_pane_request(pane_id, request)
        }
    }

    fn bubblewrap_maximum_path_scopes_with_evidence(
        &self,
        turn: &AgentTurnRecord,
        require_complete: bool,
    ) -> Result<PathScopes> {
        let primary = match self.primary_path_resolution_request(&turn.pane_id)? {
            Some(request) => self
                .bubblewrap_cached_path_scopes(&turn.pane_id, &request, require_complete)?
                .ok_or_else(|| {
                    MezError::invalid_state(
                        "Sandbox dispatch requires resolved primary path authority",
                    )
                })?,
            None if require_complete => {
                return Err(MezError::invalid_state(
                    "Staged Bubblewrap dispatch requires an explicit primary path request",
                ));
            }
            None => self.path_scopes_for_pane(&turn.pane_id).ok_or_else(|| {
                MezError::invalid_state("Sandbox dispatch requires resolved primary path authority")
            })?,
        };
        let Some(scope) = self.subagent_scope_declaration_for_turn(turn) else {
            return Ok(primary);
        };
        let Some(request) = Self::subagent_path_resolution_request(&scope)? else {
            return PathScopes::try_shell_resolved(
                scope.current_directory,
                Vec::new(),
                Vec::new(),
                Default::default(),
            )
            .map_err(|error| MezError::invalid_state(error.message()));
        };
        let child = self
            .bubblewrap_cached_path_scopes(&turn.pane_id, &request, require_complete)?
            .ok_or_else(|| {
                MezError::invalid_state(
                    "Sandbox dispatch requires resolved subagent path authority",
                )
            })?;
        Self::validate_inherited_path_resolution(&scope, &child)?;
        primary
            .intersection(&child)
            .map_err(|error| MezError::invalid_state(error.message()))
    }

    /// Returns the filesystem boundary semantic patch planning must enforce
    /// for the action's live sandbox mode.
    pub(crate) fn apply_patch_path_boundary_for_action(
        &mut self,
        turn: &AgentTurnRecord,
        action_id: &str,
    ) -> Result<super::ApplyPatchPathBoundary> {
        let sandbox_config = self.sandbox_config_for_pane(&turn.pane_id);
        let permission_policy = self.permission_policy_for_turn(turn);
        let bubblewrap_applies =
            crate::runtime::config::sandbox_applies_to_policy(&sandbox_config, &permission_policy);
        if !bubblewrap_applies || self.sandbox_bypass_active_for_action(&turn.turn_id, action_id) {
            return Ok(super::ApplyPatchPathBoundary::CurrentDirectoryOnly);
        }
        let scopes = if self.effective_agent_shell_mode_for_pane(&turn.pane_id) == ShellMode::Native
        {
            let context = self.native_agent_shell_context_for_pane(&turn.pane_id)?;
            self.native_bubblewrap_maximum_path_scopes_for_turn(turn, &context)?
        } else {
            self.bubblewrap_maximum_path_scopes_for_turn(turn)?
        };
        Ok(super::ApplyPatchPathBoundary::SandboxWriteScopes(
            scopes.write_scopes,
        ))
    }

    /// Runs the require pane ready for agent command operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    pub(crate) fn require_pane_ready_for_agent_command(&self, pane_id: &str) -> Result<()> {
        match self.pane_readiness_state(pane_id) {
            PaneReadinessState::Ready => Ok(()),
            state => Err(MezError::conflict(format!(
                "pane {pane_id} is not ready for agent shell input: {}",
                runtime_pane_readiness_state_name(state)
            ))),
        }
    }

    /// Returns the maximum primary authority requested for one pane.
    ///
    /// Explicit configured scopes take precedence. When no scopes are
    /// configured, a pane inside one or more trusted projects receives
    /// read-write authority for the deepest matching project root only.
    pub(crate) fn primary_path_scope_paths(&self, pane_id: &str) -> (Vec<String>, Vec<String>) {
        let status = self.primary_path_scope_status(pane_id);
        let write_scopes = if self.agent_planning_enabled(pane_id) {
            Vec::new()
        } else {
            status.write_scopes
        };
        (status.read_scopes, write_scopes)
    }

    /// Builds the canonical resolver request for one pane's primary authority.
    pub(crate) fn primary_path_resolution_request(
        &self,
        pane_id: &str,
    ) -> Result<Option<mez_agent::shell::PanePathResolutionRequest>> {
        let (read_scopes, write_scopes) = self.primary_path_scope_paths(pane_id);
        if read_scopes.is_empty() && write_scopes.is_empty() {
            return Ok(None);
        }
        mez_agent::shell::PanePathResolutionRequest::new(read_scopes, write_scopes, Vec::new())
            .map(Some)
            .map_err(|error| MezError::invalid_args(error.message()))
    }

    /// Builds the canonical resolver request for nonempty subagent authority.
    pub(crate) fn subagent_path_resolution_request(
        scope: &SubagentScopeDeclaration,
    ) -> Result<Option<mez_agent::shell::PanePathResolutionRequest>> {
        if scope.read_scopes.is_empty() && scope.write_scopes.is_empty() {
            return Ok(None);
        }
        mez_agent::shell::PanePathResolutionRequest::new(
            Self::independent_inherited_reads(scope),
            scope.write_scopes.clone(),
            Vec::new(),
        )
        .map(Some)
        .map_err(|error| MezError::invalid_args(error.message()))
    }

    /// Returns existing toolchain roots only while Seatbelt confines this pane.
    #[cfg(target_os = "macos")]
    pub(crate) fn seatbelt_toolchain_read_scopes_for_pane(
        &self,
        pane_id: &str,
    ) -> Vec<&'static str> {
        let sandbox = self.sandbox_config_for_pane(pane_id);
        if !matches!(sandbox, SandboxConfig::Seatbelt(_))
            || !crate::runtime::config::sandbox_applies_to_policy(
                &sandbox,
                &self.permission_policy_for_pane(pane_id),
            )
        {
            return Vec::new();
        }
        crate::security::sandbox::seatbelt::macos_toolchain_read_subpaths()
    }

    /// Adds Seatbelt runtime reads after selecting explicit or trusted authority.
    fn with_seatbelt_toolchain_reads(
        &self,
        pane_id: &str,
        status: RuntimePrimaryPathScopeStatus,
    ) -> RuntimePrimaryPathScopeStatus {
        #[cfg(target_os = "macos")]
        let mut status = status;
        #[cfg(target_os = "macos")]
        for root in self.seatbelt_toolchain_read_scopes_for_pane(pane_id) {
            if !status.read_scopes.iter().any(|scope| scope == root) {
                status.read_scopes.push(root.to_string());
            }
        }
        #[cfg(not(target_os = "macos"))]
        let _ = pane_id;
        status
    }

    /// Returns effective primary authority together with its stable provenance.
    ///
    /// Explicit configured scopes are an independent grant and are reported
    /// unchanged even when a nested project-trust decision is negative. With no
    /// configured scope lists, the deepest stored project-trust decision for the
    /// pane directory decides implicit authority: only a trusted root grants it,
    /// while a rejected or revoked nested decision withholds it and is reported
    /// distinctly from a mere absence of any decision. Active macOS Seatbelt
    /// reads are appended after that selection, never replacing project trust.
    pub(crate) fn primary_path_scope_status(&self, pane_id: &str) -> RuntimePrimaryPathScopeStatus {
        let resources = &self.configured_permissions().resources;
        let trust = if resources.has_user_path_scope_declarations() {
            None
        } else {
            self.agent_project_trust_provenance_for_pane(pane_id)
        };
        let status = RuntimePrimaryPathScopeStatus::from_resources_and_trust(resources, trust);
        if status.read_scopes.is_empty() && status.write_scopes.is_empty() {
            status
        } else {
            self.with_seatbelt_toolchain_reads(pane_id, status)
        }
    }

    /// Returns the deepest stored project-trust decision for one pane directory.
    pub(crate) fn project_trust_provenance_for_pane(
        &self,
        pane_id: &str,
    ) -> Option<ProjectTrustProvenance> {
        let working_directory = self.pane_current_working_directory(pane_id)?;
        let store = self.integration.project_trust_store()?;
        Some(resolve_project_trust_provenance(store, &working_directory))
    }

    /// Resolves project trust for the agent's current effective workspace.
    /// Navigation selects a stored decision; it never grants trust to a target.
    pub(crate) fn agent_project_trust_provenance_for_pane(
        &self,
        pane_id: &str,
    ) -> Option<ProjectTrustProvenance> {
        let directory = self.agent_effective_working_directory(pane_id)?;
        let store = self.integration.project_trust_store()?;
        Some(resolve_project_trust_provenance(store, &directory))
    }

    /// Returns the deepest already trusted agent workspace, independently of
    /// observed pane cwd used by external harness enrollment and accounting.
    pub(crate) fn trusted_agent_project_root_for_pane(&self, pane_id: &str) -> Option<PathBuf> {
        self.agent_project_trust_provenance_for_pane(pane_id)?
            .trusted_root()
            .map(Path::to_path_buf)
    }

    /// Returns the deepest trusted project containing the pane directory.
    ///
    /// A deeper rejected or revoked decision withholds implicit authority, so
    /// this returns `None` even when a broader ancestor is trusted.
    pub(crate) fn trusted_project_root_for_pane(&self, pane_id: &str) -> Option<PathBuf> {
        self.project_trust_provenance_for_pane(pane_id)?
            .trusted_root()
            .map(Path::to_path_buf)
    }

    /// Rejects one action admission when the deepest stored project-trust
    /// decision withholds implicit authority for the action's pane.
    ///
    /// Both the shell and `apply_patch` admission paths call this before any
    /// backend-specific work, so a policy-only configuration, native shell mode,
    /// or an approved sandbox bypass cannot dispatch with withheld implicit
    /// authority. The denial is a `forbidden` policy outcome, so the runtime
    /// reports no payload and opens no transaction.
    pub(crate) fn ensure_implicit_project_authority_for_action(
        &mut self,
        turn: &AgentTurnRecord,
        sandbox_bypassed: bool,
    ) -> Result<()> {
        self.refresh_project_trust_store_from_disk_if_changed()?;
        let Some(cwd) = self.agent_effective_working_directory(&turn.pane_id) else {
            return Ok(());
        };
        match self.implicit_project_authority_denial_at(turn, &cwd, sandbox_bypassed) {
            Some(denial) => Err(denial),
            None => Ok(()),
        }
    }

    /// Checks the deepest decision for the operation directory, not a later pane projection.
    /// An explicit scope is an independent grant only when filtering actually applies.
    pub(crate) fn implicit_project_authority_denial_at(
        &self,
        turn: &AgentTurnRecord,
        cwd: &Path,
        sandbox_bypassed: bool,
    ) -> Option<MezError> {
        let resources = &self.configured_permissions().resources;
        if !sandbox_bypassed
            && resources.has_user_path_scope_declarations()
            && crate::runtime::config::filesystem_scope_mode(
                &self.sandbox_config_for_pane(&turn.pane_id),
                &self.permission_policy_for_turn(turn),
            )
            .filters_paths()
        {
            return None;
        }
        let provenance = resolve_project_trust_provenance(self.project_trust_store()?, cwd);
        if let Some((root, state)) = provenance.negative_decision() {
            let state = match state {
                TrustDecision::Revoked => "revoked",
                _ => "rejected",
            };
            return Some(MezError::forbidden(format!(
                "implicit project authority for {} is withheld because the deepest stored project-trust decision {state} this nested project; configure permissions.read_scopes/write_scopes for an explicit grant",
                root.display()
            )));
        }
        let ProjectTrustProvenance::PendingDecision { root } = &provenance else {
            return None;
        };
        Some(MezError::forbidden(format!(
            "implicit project authority for {} is blocked because the deepest stored project-trust decision is pending; record an explicit decision with /sandbox trust {} or configure permissions.read_scopes/write_scopes for an explicit grant",
            root.display(),
            root.display()
        )))
    }

    /// Builds the best-available `PathScopes` for a pane.
    ///
    /// Configured primary authority is returned only after the exact request was
    /// resolved in the pane environment. When no configured authority exists,
    /// a trusted project root is used as the bounded primary authority.
    pub(crate) fn path_scopes_for_pane(&self, pane_id: &str) -> Option<PathScopes> {
        if !crate::runtime::config::sandbox_applies_to_policy(
            &self.sandbox_config_for_pane(pane_id),
            &self.permission_policy_for_pane(pane_id),
        ) {
            return None;
        }
        let request = self.primary_path_resolution_request(pane_id).ok()??;
        self.path_scopes_for_pane_request(pane_id, &request)
            .ok()
            .flatten()
    }

    /// Captures the certified pane cwd as identity, without any sandbox grants.
    pub(super) fn budget_policy_only_cwd_evidence(&self, pane_id: &str) -> Option<PathScopes> {
        let signature = self.pane_environment_signature(pane_id)?;
        if self.pane_current_working_directory(pane_id)?.as_path()
            != Path::new(&signature.working_directory)
        {
            return None;
        }
        PathScopes::try_shell_resolved(
            signature.working_directory.clone(),
            Vec::new(),
            Vec::new(),
            Default::default(),
        )
        .ok()
    }

    /// Reports whether a running shell transaction should display a transient
    /// latest-output line in the pane while its output is otherwise hidden.
    pub(crate) fn agent_shell_transaction_action_shows_live_output(
        &self,
        turn_id: &str,
        action_id: &str,
    ) -> bool {
        self.agent_turn_executions()
            .get(turn_id)
            .and_then(|execution| execution.response.action_batch.as_ref())
            .and_then(|batch| batch.actions.iter().find(|action| action.id == action_id))
            .is_some_and(|action| matches!(action.payload, AgentActionPayload::ShellCommand { .. }))
    }

    /// Runs the subagent scope declaration for turn operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    pub(crate) fn subagent_scope_declaration_for_turn(
        &self,
        turn: &AgentTurnRecord,
    ) -> Option<SubagentScopeDeclaration> {
        let mut declaration = self.subagent_scope_declaration(&turn.agent_id)?;
        if let Some(directory) = self.native_agent_working_directory(&turn.pane_id) {
            declaration.current_directory = directory.to_str()?.to_owned();
        } else if let Some(signature) = self.pane_environment_signature(&turn.pane_id) {
            declaration.current_directory = signature.working_directory.clone();
        }
        Some(declaration)
    }

    /// Resolves the effective policy for one pane through active delegation lineage.
    pub(crate) fn permission_policy_for_pane(&self, pane_id: &str) -> PermissionPolicy {
        self.permission_policy_status_for_pane(pane_id).policy
    }

    /// Resolves the exact pane's sandbox override over the persisted global
    /// backend. Explicit parent overrides are copied to newly spawned children
    /// as child-local snapshots, never dynamically resolved through lineage.
    pub(crate) fn sandbox_config_for_pane(&self, pane_id: &str) -> SandboxConfig {
        self.integration
            .pane_permission_override(pane_id)
            .and_then(|override_fields| override_fields.sandbox)
            .unwrap_or_else(|| self.configured_permissions().sandbox.clone())
    }

    /// Returns whether the exact pane owns an explicit sandbox override.
    pub(crate) fn pane_has_sandbox_override(&self, pane_id: &str) -> bool {
        self.integration
            .pane_permission_override(pane_id)
            .is_some_and(|override_fields| override_fields.sandbox.is_some())
    }

    /// Installs a fixture's explicit pane backend without running control commands.
    #[cfg(test)]
    pub(crate) fn set_pane_sandbox_override_for_tests(
        &mut self,
        pane_id: &str,
        sandbox: SandboxConfig,
    ) {
        self.integration
            .set_pane_sandbox_override(pane_id, Some(sandbox));
    }

    /// Resolves sparse overrides from the target agent toward its root.
    pub(crate) fn permission_policy_for_agent(&self, agent_id: &str) -> PermissionPolicy {
        self.permission_policy_status_for_agent(agent_id).policy
    }

    /// Resolves effective policy and field-specific ownership for one pane.
    pub(crate) fn permission_policy_status_for_pane(
        &self,
        pane_id: &str,
    ) -> RuntimePanePermissionPolicyStatus {
        self.permission_policy_status_for_agent(&format!("agent-{pane_id}"))
    }

    /// Resolves sparse overrides and field-specific ownership toward one root.
    fn permission_policy_status_for_agent(
        &self,
        agent_id: &str,
    ) -> RuntimePanePermissionPolicyStatus {
        let mut policy = self.permission_policy().clone();
        let mut preset = None;
        let mut approval_policy = None;
        let mut preset_owner = None;
        let mut approval_policy_owner = None;
        let target_pane_id = agent_id.strip_prefix("agent-").map(ToOwned::to_owned);
        let mut current_agent_id = agent_id.to_string();
        let mut visited = std::collections::BTreeSet::new();
        loop {
            if !visited.insert(current_agent_id.clone()) {
                policy.preset = PermissionPreset::ReadOnly;
                policy.approval_policy = mez_agent::ApprovalPolicy::Ask;
                let fail_closed = RuntimePermissionFieldSource {
                    source: "fail-closed",
                    owner_pane_id: None,
                };
                return RuntimePanePermissionPolicyStatus {
                    policy,
                    preset_source: fail_closed.clone(),
                    approval_policy_source: fail_closed,
                };
            }
            let Some(pane_id) = current_agent_id.strip_prefix("agent-") else {
                policy.preset = PermissionPreset::ReadOnly;
                policy.approval_policy = mez_agent::ApprovalPolicy::Ask;
                let fail_closed = RuntimePermissionFieldSource {
                    source: "fail-closed",
                    owner_pane_id: None,
                };
                return RuntimePanePermissionPolicyStatus {
                    policy,
                    preset_source: fail_closed.clone(),
                    approval_policy_source: fail_closed,
                };
            };
            if let Some(override_fields) = self.integration.pane_permission_override(pane_id) {
                if preset.is_none() && override_fields.preset.is_some() {
                    preset = override_fields.preset;
                    preset_owner = Some(pane_id.to_string());
                }
                if approval_policy.is_none() && override_fields.approval_policy.is_some() {
                    approval_policy = override_fields.approval_policy;
                    approval_policy_owner = Some(pane_id.to_string());
                }
            }
            if !self.subagent_lineage_has_live_parent_authority(&current_agent_id) {
                break;
            }
            let Some(lineage) = self.subagent_lineage(&current_agent_id) else {
                break;
            };
            current_agent_id = lineage.parent_agent_id.clone();
        }
        if let Some(preset) = preset {
            policy.preset = preset;
        }
        if let Some(approval_policy) = approval_policy {
            policy.approval_policy = approval_policy;
        }
        let field_source = |owner_pane_id: Option<String>| {
            let source = match owner_pane_id.as_deref() {
                Some(owner) if Some(owner) == target_pane_id.as_deref() => "pane-override",
                Some(_) => "ancestor-pane-override",
                None => "session-config",
            };
            RuntimePermissionFieldSource {
                source,
                owner_pane_id,
            }
        };
        RuntimePanePermissionPolicyStatus {
            policy,
            preset_source: field_source(preset_owner),
            approval_policy_source: field_source(approval_policy_owner),
        }
    }

    /// Resolves one turn's pane-subtree policy and profile restriction.
    pub(crate) fn permission_policy_for_turn(&self, turn: &AgentTurnRecord) -> PermissionPolicy {
        let mut policy = self.permission_policy_for_agent(&turn.agent_id);
        if let Some(preset) = self
            .subagent_scope_declaration_for_turn(turn)
            .and_then(|declaration| declaration.permission_preset)
            && !matches!(
                compare_permission_preset_authority(policy.preset, preset),
                PermissionAuthorityChange::Broadening
            )
        {
            policy.preset = preset;
        }
        policy
    }

    /// Queues provider continuation for the running turn in a pane when its
    /// stored execution has no running or blocked action results left.
    ///
    /// Readiness probes already call this continuation path when the probe
    /// completes. Manual readiness overrides use this helper so an operator
    /// can unblock a turn waiting for readiness without waiting for a pending
    /// probe marker to finish.
    pub(crate) fn queue_ready_provider_continuation_for_pane(
        &mut self,
        pane_id: &str,
    ) -> Result<usize> {
        if self.pane_readiness_state(pane_id) != PaneReadinessState::Ready
            || self.pane_readiness_override_has_pending_probe(pane_id)
        {
            return Ok(0);
        }
        let Some(turn_id) = self
            .agent_shell_store()
            .get(pane_id)
            .and_then(|session| session.running_turn_id.as_deref())
        else {
            return Ok(0);
        };
        if self.agent.pending_agent_provider_tasks.contains(turn_id)
            || self
                .agent
                .claimed_agent_provider_tasks
                .contains_key(turn_id)
        {
            return Ok(0);
        }
        let turn_is_running = self
            .agent_turn_ledger()
            .turns()
            .iter()
            .any(|turn| turn.turn_id == turn_id && turn.state == AgentTurnState::Running);
        if !turn_is_running {
            return Ok(0);
        }
        let Some(execution) = self.agent_turn_executions().get(turn_id) else {
            return Ok(0);
        };
        if !runtime_execution_ready_for_provider_continuation(execution)
            && !self.execution_has_pending_shell_dispatch(turn_id, execution)
        {
            return Ok(0);
        }
        let turn_id = turn_id.to_string();
        self.admit_completion_provider_continuation(&turn_id)
            .map(usize::from)
    }
}
