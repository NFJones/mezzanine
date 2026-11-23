//! Bubblewrap capability-probe transaction settlement.
//!
//! Capability probes execute in the target pane environment before any
//! sandboxed workload. This module caches only exact successful probe results
//! and converts every failed, stale, truncated, or timed-out probe into a
//! fail-closed action result without retrying the workload unsandboxed.

use super::{
    ActionStatus, BubblewrapEnvironmentProfile, EventKind, PaneReadinessState, Result,
    RunningShellTransactionKind, RunningShellTransactionRef, RuntimeSessionService,
    RuntimeShellTransactionActionFailure, ShellTransaction, current_unix_millis, json_escape,
    runtime_marker_for_action, runtime_pane_readiness_state_name,
};
use crate::runtime::SandboxConfig;
use crate::security::sandbox::{
    BubblewrapCapabilityCacheKey, BubblewrapCapabilityProbePlan, ResolvedSandboxIdentity,
};
use mez_agent::{ShellChildArgument, ShellChildLaunch, ShellClassification};

const RUNTIME_BUBBLEWRAP_CAPABILITY_PROBE_TIMEOUT_MS: u64 = 15_000;
const RUNTIME_BUBBLEWRAP_CAPABILITY_PREVIEW_BYTES: usize = 512;

/// Rendered capability input. Preparation does not publish a marker, acquire
/// the pane input lease, or attach an action waiter to a live transaction.
struct PreparedBubblewrapCapabilityProbe {
    marker: String,
    transaction: RunningShellTransactionRef,
    adapter_instance: Option<crate::runtime::PaneProcessInstance>,
    shell_identity: crate::runtime::processes::RuntimePaneShellExecutionIdentity,
    wrapper: mez_mux::process::ShellInputDelivery,
    receiver_payload: Option<mez_mux::process::ShellInputDelivery>,
    requires_payload_receiver_ready: bool,
}

/// An inert, action-bound capability probe awaiting its own writer grant.
pub(in crate::runtime) struct PreparedBudgetBubblewrapCapability {
    probe: PreparedBubblewrapCapabilityProbe,
    owner: mez_agent::AgentTurnRecord,
    scopes: mez_agent::permissions::PathScopes,
}

impl std::fmt::Debug for PreparedBudgetBubblewrapCapability {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        out.debug_struct("PreparedBudgetBubblewrapCapability")
            .finish_non_exhaustive()
    }
}

/// Inputs resolved before fallible probe construction. Only the legacy caller
/// publishes mapping warnings, even if probe construction then fails.
struct BubblewrapCapabilityInputs {
    config: crate::runtime::config::BubblewrapConfig,
    signature: mez_agent::EnvironmentSignature,
    identity: ResolvedSandboxIdentity,
}

/// Typed completion evidence retained for one failed capability probe.
#[derive(Debug, Clone, Copy)]
struct BubblewrapProbeFailureEvidence<'a> {
    /// Stable action-result error code.
    code: &'a str,
    /// Bounded user-facing failure message.
    message: &'a str,
    /// Whether pane readiness must remain degraded after settlement.
    degraded: bool,
    /// Whether the failure represents probe timeout.
    timed_out: bool,
    /// Actual wrapper child exit status when an end marker was observed.
    exit_code: Option<i32>,
    /// Stable failure classification exposed to action-result consumers.
    failure_class: &'a str,
    /// Whether strict start/end transaction framing completed.
    framing_complete: bool,
    /// Whether retained output exactly matched the fixed sentinel.
    exact_sentinel: bool,
}

/// Returns a bounded escaped preview suitable for probe failure evidence.
fn bubblewrap_probe_output_preview(output: &str) -> String {
    let mut preview = String::new();
    for character in output.chars() {
        let escaped = character.escape_default().to_string();
        if preview.len().saturating_add(escaped.len()) > RUNTIME_BUBBLEWRAP_CAPABILITY_PREVIEW_BYTES
        {
            break;
        }
        preview.push_str(&escaped);
    }
    preview
}

impl RuntimeSessionService {
    /// Returns the exact successful Bubblewrap capability cached for one pane
    /// environment and runtime-profile identity.
    pub(crate) fn bubblewrap_capability(
        &self,
        cache_key: &crate::security::sandbox::BubblewrapCapabilityCacheKey,
    ) -> Option<crate::security::sandbox::BubblewrapCapability> {
        self.process
            .pane_bubblewrap_capabilities
            .get(cache_key)
            .cloned()
    }

    /// Records one verified native-host capability probe for exact reuse.
    pub(crate) fn record_bubblewrap_capability(
        &mut self,
        cache_key: crate::security::sandbox::BubblewrapCapabilityCacheKey,
        capability: crate::security::sandbox::BubblewrapCapability,
    ) {
        self.process
            .pane_bubblewrap_capabilities
            .insert(cache_key, capability);
    }

    /// Ensures the active pane environment has passed the exact Bubblewrap
    /// runtime-profile probe required by the configured backend.
    ///
    /// Returns `true` when workload compilation may continue. Returns `false`
    /// after starting or observing an in-flight probe; the pending action stays
    /// running and is resumed only after successful probe settlement.
    pub(crate) fn ensure_bubblewrap_capability_for_action(
        &mut self,
        turn: &mez_agent::AgentTurnRecord,
        action_id: &str,
    ) -> Result<bool> {
        self.ensure_bubblewrap_capability_for_action_with_environment_profile(
            turn,
            action_id,
            BubblewrapEnvironmentProfile::ConfiguredForwarding,
        )
    }

    /// Ensures the active pane has a capability matching the selected action
    /// environment profile exactly.
    pub(crate) fn ensure_bubblewrap_capability_for_action_with_environment_profile(
        &mut self,
        turn: &mez_agent::AgentTurnRecord,
        action_id: &str,
        environment_profile: BubblewrapEnvironmentProfile,
    ) -> Result<bool> {
        self.ensure_bubblewrap_capability_for_action_with_environment_profile_and_child_shell(
            turn,
            action_id,
            environment_profile,
            None,
        )
    }

    /// Ensures the active pane has a capability matching both the selected
    /// environment profile and an optional declared child interpreter.
    pub(crate) fn ensure_bubblewrap_capability_for_action_with_environment_profile_and_child_shell(
        &mut self,
        turn: &mez_agent::AgentTurnRecord,
        action_id: &str,
        environment_profile: BubblewrapEnvironmentProfile,
        child_shell_path: Option<&str>,
    ) -> Result<bool> {
        self.ensure_bubblewrap_capability_with_transfer_check(
            turn,
            action_id,
            environment_profile,
            child_shell_path,
            |_| {},
        )
    }

    /// Exercises the ordinary preparation and dispatch path while changing
    /// the fixture's live state between rendering and acquiring a lease.
    #[cfg(test)]
    pub(crate) fn transfer_bubblewrap_capability_after_for_tests(
        &mut self,
        turn: &mez_agent::AgentTurnRecord,
        before_transfer: impl FnOnce(&mut Self),
    ) -> Result<bool> {
        self.ensure_bubblewrap_capability_with_transfer_check(
            turn,
            "action-1",
            BubblewrapEnvironmentProfile::ConfiguredForwarding,
            None,
            before_transfer,
        )
    }

    fn ensure_bubblewrap_capability_with_transfer_check(
        &mut self,
        turn: &mez_agent::AgentTurnRecord,
        action_id: &str,
        environment_profile: BubblewrapEnvironmentProfile,
        child_shell_path: Option<&str>,
        before_transfer: impl FnOnce(&mut Self),
    ) -> Result<bool> {
        let Some(inputs) = self.bubblewrap_capability_inputs(turn)? else {
            return Ok(true);
        };
        for warning in &inputs.identity.mapping_warnings {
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
        let (cache_key, probe_plan) = self.build_bubblewrap_capability_selection(
            turn,
            action_id,
            environment_profile,
            child_shell_path,
            &inputs,
        )?;
        if self
            .process
            .pane_bubblewrap_capabilities
            .contains_key(&cache_key)
        {
            return Ok(true);
        }
        if let Some(transaction) = self.process.running_shell_transactions.values_mut().find(
            |transaction| {
                matches!(&transaction.kind, RunningShellTransactionKind::BubblewrapCapabilityProbe {
                cache_key: pending, ..
            } if pending.as_ref() == &cache_key)
            },
        ) {
            let RunningShellTransactionKind::BubblewrapCapabilityProbe {
                waiters,
                budget_owner,
                ..
            } = &mut transaction.kind
            else {
                return Ok(false);
            };
            if budget_owner.is_some() {
                return Err(crate::MezError::conflict(
                    "Bubblewrap capability probe is owned by a staged budget claim",
                ));
            }
            let waiter = (turn.turn_id.clone(), action_id.to_string());
            if !waiters.contains(&waiter) {
                waiters.push(waiter);
            }
            return Ok(false);
        }

        let prepared =
            self.prepare_bubblewrap_capability_probe(turn, action_id, cache_key, probe_plan)?;
        before_transfer(self);
        self.dispatch_prepared_bubblewrap_capability_probe(
            turn,
            environment_profile,
            child_shell_path,
            prepared,
        )?;
        Ok(false)
    }

    /// Staged ShellCommand uses the pane-native interpreter. Read its current
    /// execution identity rather than reconstructing it from the bootstrap path.
    pub(in crate::runtime) fn budget_bubblewrap_child_shell_path(
        &self,
        pane_id: &str,
    ) -> Result<String> {
        self.shell_execution_identity_for_pane(pane_id)?
            .shell_path()
            .to_str()
            .map(str::to_owned)
            .ok_or_else(|| {
                crate::MezError::invalid_state("staged pane workload shell path is not UTF-8")
            })
    }

    /// Rebuilds the exact staged capability request independently of cache state.
    fn budget_bubblewrap_capability_request(
        &self,
        turn: &mez_agent::AgentTurnRecord,
        action_id: &str,
    ) -> Result<Option<(BubblewrapCapabilityCacheKey, BubblewrapCapabilityProbePlan)>> {
        let Some(inputs) = self.bubblewrap_capability_inputs(turn)? else {
            return Ok(None);
        };
        let child_shell_path = self.budget_bubblewrap_child_shell_path(&turn.pane_id)?;
        let (key, plan) = self.build_bubblewrap_capability_selection(
            turn,
            action_id,
            BubblewrapEnvironmentProfile::ConfiguredForwarding,
            Some(&child_shell_path),
            &inputs,
        )?;
        Ok(Some((key, plan)))
    }

    pub(in crate::runtime) fn budget_bubblewrap_capability_is_missing(
        &self,
        turn: &mez_agent::AgentTurnRecord,
        action_id: &str,
    ) -> bool {
        self.budget_bubblewrap_capability_request(turn, action_id)
            .is_ok_and(|request| {
                request.is_some_and(|(key, _)| {
                    !self.process.pane_bubblewrap_capabilities.contains_key(&key)
                })
            })
    }

    pub(in crate::runtime) fn prepare_budget_bubblewrap_capability(
        &self,
        turn: &mez_agent::AgentTurnRecord,
        action_id: &str,
        scopes: mez_agent::permissions::PathScopes,
        owner: crate::runtime::service_state::BudgetCapabilityProbeOwner,
    ) -> Result<Option<PreparedBudgetBubblewrapCapability>> {
        let Some((key, plan)) = self.budget_bubblewrap_capability_request(turn, action_id)? else {
            return Ok(None);
        };
        if self.process.pane_bubblewrap_capabilities.contains_key(&key) {
            return Ok(None);
        }
        let mut probe = self.prepare_bubblewrap_capability_probe(turn, action_id, key, plan)?;
        let RunningShellTransactionKind::BubblewrapCapabilityProbe {
            waiters,
            budget_owner,
            ..
        } = &mut probe.transaction.kind
        else {
            return Err(crate::MezError::invalid_state(
                "expected a Bubblewrap capability probe",
            ));
        };
        waiters.clear();
        *budget_owner = Some(Box::new(owner));
        if probe.adapter_instance.is_none() {
            return Ok(None);
        }
        let child_shell_path = self.budget_bubblewrap_child_shell_path(&turn.pane_id)?;
        self.qualify_prepared_bubblewrap_capability_probe(
            turn,
            BubblewrapEnvironmentProfile::ConfiguredForwarding,
            Some(&child_shell_path),
            &probe,
        )?;
        Ok(Some(PreparedBudgetBubblewrapCapability {
            probe,
            owner: turn.clone(),
            scopes,
        }))
    }

    /// A stale claim is an inert refusal; errors here can only follow transfer.
    pub(in crate::runtime) fn transfer_claimed_budget_bubblewrap_capability(
        &mut self,
        turn: &mez_agent::AgentTurnRecord,
        scopes: &mez_agent::permissions::PathScopes,
        claim: PreparedBudgetBubblewrapCapability,
    ) -> Result<()> {
        let Ok(child_shell_path) = self.budget_bubblewrap_child_shell_path(&turn.pane_id) else {
            return Ok(());
        };
        if claim.owner.agent_id != turn.agent_id
            || claim.owner.conversation_id != turn.conversation_id
            || claim.owner.started_at_unix_seconds != turn.started_at_unix_seconds
            || claim.owner.deadline_at_unix_millis != turn.deadline_at_unix_millis
            || &claim.scopes != scopes
            || self
                .qualify_prepared_bubblewrap_capability_probe(
                    turn,
                    BubblewrapEnvironmentProfile::ConfiguredForwarding,
                    Some(&child_shell_path),
                    &claim.probe,
                )
                .is_err()
        {
            return Ok(());
        }
        let now = current_unix_millis();
        let Some(timeout) = mez_agent::agent_shell_timeout_ms(
            turn.started_at_unix_seconds,
            turn.deadline_at_unix_millis,
            now,
            Some(RUNTIME_BUBBLEWRAP_CAPABILITY_PROBE_TIMEOUT_MS),
        ) else {
            return Ok(());
        };
        self.enqueue_prepared_bubblewrap_capability_probe(claim.probe, now, timeout)
    }

    /// Resolves current pane policy and identity without publishing warnings.
    fn bubblewrap_capability_inputs(
        &self,
        turn: &mez_agent::AgentTurnRecord,
    ) -> Result<Option<BubblewrapCapabilityInputs>> {
        let permission_policy = self.permission_policy_for_turn(turn);
        let sandbox_config = self.sandbox_config_for_pane(&turn.pane_id);
        if !crate::runtime::config::sandbox_applies_to_policy(&sandbox_config, &permission_policy) {
            return Ok(None);
        }
        let SandboxConfig::Bubblewrap(config) = sandbox_config else {
            return Ok(None);
        };
        let signature = self
            .pane_environment_signature(&turn.pane_id)
            .cloned()
            .ok_or_else(|| {
                crate::MezError::invalid_state(
                    "pane environment is unavailable for Bubblewrap capability probing",
                )
            })?;
        let identity =
            crate::security::sandbox::resolve_sandbox_identity(&config.group_whitelist, &signature)
                .map_err(|error| crate::MezError::invalid_state(error.message()))?;
        Ok(Some(BubblewrapCapabilityInputs {
            config,
            signature,
            identity,
        }))
    }

    /// Derives the exact plan and key without registering or sending input.
    fn build_bubblewrap_capability_selection(
        &self,
        turn: &mez_agent::AgentTurnRecord,
        action_id: &str,
        environment_profile: BubblewrapEnvironmentProfile,
        child_shell_path: Option<&str>,
        inputs: &BubblewrapCapabilityInputs,
    ) -> Result<(BubblewrapCapabilityCacheKey, BubblewrapCapabilityProbePlan)> {
        let BubblewrapCapabilityInputs {
            config,
            signature,
            identity,
        } = inputs;
        let environment_request = mez_agent::shell::PaneEnvironmentRequest::new(
            config.env_whitelist.requested_names.clone(),
        )
        .map_err(|error| crate::MezError::invalid_args(error.message()))?;
        let environment_evidence = self
            .bubblewrap_environment_evidence_for_action(
                turn,
                action_id,
                &environment_request,
                environment_profile,
            )
            .ok_or_else(|| {
                crate::MezError::invalid_state(
                    "pane environment evidence is unavailable for Bubblewrap capability probing",
                )
            })?;
        self.bubblewrap_plan_and_key_for_pane(
            &turn.pane_id,
            config,
            signature,
            identity,
            &environment_evidence,
            child_shell_path,
        )
    }

    /// Derives capability identity from already selected workload inputs. It
    /// neither resolves path authority nor acquires a managed-home lease.
    pub(in crate::runtime) fn bubblewrap_plan_and_key_for_pane(
        &self,
        pane_id: &str,
        config: &crate::runtime::config::BubblewrapConfig,
        signature: &mez_agent::EnvironmentSignature,
        identity: &ResolvedSandboxIdentity,
        environment_evidence: &mez_agent::shell::PaneEnvironmentEvidence,
        child_shell_path: Option<&str>,
    ) -> Result<(BubblewrapCapabilityCacheKey, BubblewrapCapabilityProbePlan)> {
        let probe_plan = crate::security::sandbox::bubblewrap_capability_probe_plan_for_identity(
            config,
            child_shell_path.unwrap_or(&signature.shell_path),
            identity,
            environment_evidence,
        )
        .map_err(|error| crate::MezError::invalid_state(error.message()))?;
        let cache_key = crate::security::sandbox::bubblewrap_capability_cache_key(
            pane_id,
            &signature.stable_hash(),
            self.session.config_generation,
            &probe_plan,
        )
        .map_err(|error| crate::MezError::invalid_state(error.message()))?;
        Ok((cache_key, probe_plan))
    }

    fn prepare_bubblewrap_capability_probe(
        &self,
        turn: &mez_agent::AgentTurnRecord,
        action_id: &str,
        cache_key: crate::security::sandbox::BubblewrapCapabilityCacheKey,
        probe_plan: crate::security::sandbox::BubblewrapCapabilityProbePlan,
    ) -> Result<PreparedBubblewrapCapabilityProbe> {
        self.require_pane_ready_for_agent_command(&turn.pane_id)?;
        let marker =
            runtime_marker_for_action(turn, &format!("bubblewrap-capability-probe-{action_id}"))?;
        let marker_id = marker.as_str().to_string();
        let child_launch = ShellChildLaunch::new(
            probe_plan.executable.clone(),
            probe_plan
                .arguments
                .iter()
                .cloned()
                .map(ShellChildArgument::Literal)
                .collect(),
        )?
        .with_status_fd(crate::security::sandbox::BUBBLEWRAP_STATUS_FD)?;
        let shell_identity = self.shell_execution_identity_for_pane(&turn.pane_id)?;
        let transaction = self.configure_shell_transaction_for_pane(
            &turn.pane_id,
            ShellTransaction::new(
                marker,
                &turn.turn_id,
                &turn.agent_id,
                &turn.pane_id,
                shell_identity.shell_path(),
                "",
            )?
            .with_child_launch(child_launch),
        );
        let classification = shell_identity.classification();
        let transaction_input = transaction.render_for_classification_input(classification);
        self.require_generated_shell_input(&transaction_input)?;
        let receiver_payload = (!transaction_input.receiver_payload.is_empty()).then(|| {
            mez_mux::process::ShellInputDelivery::receiver_acknowledged(
                transaction_input.receiver_payload.clone().into_bytes(),
                marker_id.clone(),
                true,
            )
        });
        let mut wrapper = transaction_input.wrapper;
        if !wrapper.ends_with('\n') {
            wrapper.push('\n');
        }
        let requires_payload_receiver_ready =
            classification == ShellClassification::Fish && !transaction_input.payload.is_empty();
        Ok(PreparedBubblewrapCapabilityProbe {
            marker: marker_id.clone(),
            adapter_instance: self.adapter_owned_pane_process_instance(&turn.pane_id),
            shell_identity,
            wrapper: mez_mux::process::ShellInputDelivery::generated_source_for_transaction(
                wrapper.into_bytes(),
                marker_id.clone(),
            ),
            receiver_payload,
            requires_payload_receiver_ready,
            transaction: RunningShellTransactionRef {
                turn_id: turn.turn_id.clone(),
                kind: RunningShellTransactionKind::BubblewrapCapabilityProbe {
                    action_id: action_id.to_string(),
                    budget_owner: None,
                    waiters: vec![(turn.turn_id.clone(), action_id.to_string())],
                    cache_key: Box::new(cache_key),
                    probe_plan,
                },
                pane_id: turn.pane_id.clone(),
                command: "Bubblewrap capability probe".to_string(),
                started_at_unix_ms: 0,
                timeout_ms: Some(RUNTIME_BUBBLEWRAP_CAPABILITY_PROBE_TIMEOUT_MS),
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
        })
    }

    /// The legacy caller transfers immediately. The captured endpoint and
    /// cache miss are still checked before registering the original marker.
    fn dispatch_prepared_bubblewrap_capability_probe(
        &mut self,
        turn: &mez_agent::AgentTurnRecord,
        environment_profile: BubblewrapEnvironmentProfile,
        child_shell_path: Option<&str>,
        prepared: PreparedBubblewrapCapabilityProbe,
    ) -> Result<()> {
        self.qualify_prepared_bubblewrap_capability_probe(
            turn,
            environment_profile,
            child_shell_path,
            &prepared,
        )?;
        self.enqueue_prepared_bubblewrap_capability_probe(
            prepared,
            current_unix_millis(),
            RUNTIME_BUBBLEWRAP_CAPABILITY_PROBE_TIMEOUT_MS,
        )
    }

    fn qualify_prepared_bubblewrap_capability_probe(
        &self,
        turn: &mez_agent::AgentTurnRecord,
        environment_profile: BubblewrapEnvironmentProfile,
        child_shell_path: Option<&str>,
        prepared: &PreparedBubblewrapCapabilityProbe,
    ) -> Result<()> {
        let transaction = &prepared.transaction;
        let adapter_instance = &prepared.adapter_instance;
        let RunningShellTransactionKind::BubblewrapCapabilityProbe {
            action_id,
            cache_key,
            probe_plan,
            ..
        } = &transaction.kind
        else {
            return Err(crate::MezError::invalid_state(
                "expected prepared Bubblewrap capability probe",
            ));
        };
        let pane_id = &transaction.pane_id;
        self.require_pane_ready_for_agent_command(pane_id)?;
        if &turn.pane_id != pane_id
            || turn.turn_id != transaction.turn_id
            || &cache_key.pane_id != pane_id
            || cache_key.config_generation != self.session.config_generation
            || self
                .pane_environment_signature(pane_id)
                .map(|signature| signature.stable_hash())
                .as_deref()
                != Some(cache_key.pane_environment_signature.as_str())
            || self.adapter_owned_pane_process_instance(pane_id).as_ref()
                != adapter_instance.as_ref()
            || adapter_instance
                .as_ref()
                .is_some_and(|instance| !self.pane_process_instance_is_current(instance))
            || self.shell_execution_identity_for_pane(pane_id)? != prepared.shell_identity
            || self.pane_has_running_shell_transaction(pane_id)
            || self
                .process
                .pane_bubblewrap_capabilities
                .contains_key(cache_key)
        {
            return Err(crate::MezError::conflict(
                "prepared Bubblewrap capability probe is no longer eligible",
            ));
        }
        let stale_policy = || {
            crate::MezError::conflict(
                "prepared Bubblewrap capability probe no longer matches pane policy",
            )
        };
        let inputs = self
            .bubblewrap_capability_inputs(turn)?
            .ok_or_else(stale_policy)?;
        let (current_key, current_plan) = self.build_bubblewrap_capability_selection(
            turn,
            action_id,
            environment_profile,
            child_shell_path,
            &inputs,
        )?;
        if current_key != **cache_key || current_plan != *probe_plan {
            return Err(stale_policy());
        }
        self.ensure_new_pane_shell_input_owner(&prepared.marker, adapter_instance.as_ref())
    }

    fn enqueue_prepared_bubblewrap_capability_probe(
        &mut self,
        prepared: PreparedBubblewrapCapabilityProbe,
        now: u64,
        timeout: u64,
    ) -> Result<()> {
        let PreparedBubblewrapCapabilityProbe {
            marker: marker_id,
            mut transaction,
            adapter_instance,
            wrapper,
            receiver_payload,
            requires_payload_receiver_ready,
            ..
        } = prepared;
        let RunningShellTransactionKind::BubblewrapCapabilityProbe { action_id, .. } =
            &transaction.kind
        else {
            return Err(crate::MezError::invalid_state(
                "expected a Bubblewrap capability probe",
            ));
        };
        let action_id = action_id.clone();
        let pane_id = transaction.pane_id.clone();
        let turn_id = transaction.turn_id.clone();
        let previous = self.pane_readiness_state(&pane_id);
        self.set_pane_readiness(&pane_id, PaneReadinessState::Busy);
        transaction.started_at_unix_ms = now;
        transaction.timeout_ms = Some(timeout);
        self.register_running_shell_transaction(marker_id.clone(), transaction, true);
        if requires_payload_receiver_ready {
            self.require_shell_transaction_payload_receiver_ready(&marker_id);
        }
        if let Some(receiver_payload) = receiver_payload {
            self.register_shell_receiver_payload(&marker_id, receiver_payload);
        }
        let write = match adapter_instance {
            Some(instance) => self.write_pane_shell_delivery_to_instance(instance, wrapper),
            None => self.write_runtime_pane_shell_delivery(&pane_id, wrapper),
        };
        if let Err(error) = write {
            self.settle_shell_delivery_enqueue_failure(&pane_id, &marker_id, error.message())?;
            return Err(error);
        }
        self.append_agent_trace_turn_event(
            &pane_id,
            &turn_id,
            &format!(
                "pane_readiness {} -> busy reason=bubblewrap_capability_probe_sent marker={marker_id}",
                runtime_pane_readiness_state_name(previous)
            ),
        )?;
        self.append_lifecycle_event(
            EventKind::AgentStatus,
            format!(
                r#"{{"pane_id":"{}","turn_id":"{}","action_id":"{}","bubblewrap_probe":"sent","marker":"{}"}}"#,
                json_escape(&pane_id),
                json_escape(&turn_id),
                json_escape(&action_id),
                json_escape(&marker_id)
            ),
        )?;
        Ok(())
    }

    /// Settles a completed Bubblewrap capability probe and resumes the pending
    /// action only when the exact pane environment and probe plan still match.
    pub(crate) fn observe_bubblewrap_capability_probe_transaction_end(
        &mut self,
        marker: &str,
        transaction: RunningShellTransactionRef,
        exit_code: i32,
    ) -> Result<usize> {
        let RunningShellTransactionKind::BubblewrapCapabilityProbe {
            action_id,
            budget_owner,
            waiters,
            cache_key,
            probe_plan,
            ..
        } = transaction.kind.clone()
        else {
            return Ok(0);
        };
        let current_environment = self
            .pane_environment_signature(&transaction.pane_id)
            .map(|signature| signature.stable_hash());
        let current_key_matches = cache_key.pane_id == transaction.pane_id
            && cache_key.config_generation == self.session.config_generation
            && current_environment.as_deref()
                == Some(cache_key.pane_environment_signature.as_str())
            && (budget_owner.is_none()
                || self
                    .agent_turn_ledger()
                    .turn(&transaction.turn_id)
                    .is_some_and(|turn| {
                        turn.pane_id == transaction.pane_id
                            && self
                                .budget_bubblewrap_capability_request(turn, &action_id)
                                .is_ok_and(|request| {
                                    request.is_some_and(|(key, plan)| {
                                        key == *cache_key && plan == probe_plan
                                    })
                                })
                    }));
        let probe_output = transaction
            .observed_output_preview
            .split_once("__MEZ_SHELL_STATUS_BASE64_BEGIN__")
            .map_or_else(
                || transaction.observed_output_preview.clone(),
                |(output, _)| output.trim_end_matches(['\r', '\n']).to_string(),
            );
        let exact_sentinel = probe_output == probe_plan.expected_stdout;
        let parsed = if current_key_matches && !transaction.observed_output_truncated {
            crate::security::sandbox::parse_bubblewrap_capability_probe(
                &cache_key.pane_id,
                &cache_key.pane_environment_signature,
                cache_key.config_generation,
                &probe_plan,
                exit_code,
                &probe_output,
            )
            .map_err(|error| error.message().to_string())
        } else if !current_key_matches {
            Err("Bubblewrap capability probe completed for a stale pane environment".to_string())
        } else {
            Err("Bubblewrap capability probe output was truncated".to_string())
        };

        match parsed {
            Ok(capability) if capability.cache_key == *cache_key => {
                if budget_owner.is_some() {
                    // This evidence is reusable, not a continuation grant.
                    self.process
                        .pane_bubblewrap_capabilities
                        .entry(*cache_key)
                        .or_insert(capability);
                    if self.pane_readiness_state(&transaction.pane_id) == PaneReadinessState::Busy {
                        self.set_pane_readiness(&transaction.pane_id, PaneReadinessState::Ready);
                    }
                    return Ok(1);
                }
                self.process.pane_bubblewrap_capabilities.retain(|key, _| {
                    key.pane_environment_signature != cache_key.pane_environment_signature
                        || key.executable == cache_key.executable
                });
                self.process
                    .pane_bubblewrap_capabilities
                    .insert(*cache_key, capability);
                let previous = self.pane_readiness_state(&transaction.pane_id);
                self.set_pane_readiness(&transaction.pane_id, PaneReadinessState::Ready);
                self.append_agent_trace_turn_event(
                    &transaction.pane_id,
                    &transaction.turn_id,
                    &format!(
                        "pane_readiness {} -> ready reason=bubblewrap_capability_probe_completed marker={marker}",
                        runtime_pane_readiness_state_name(previous)
                    ),
                )?;
                for turn_id in waiters
                    .into_iter()
                    .map(|(turn_id, _)| turn_id)
                    .collect::<std::collections::BTreeSet<_>>()
                {
                    let _ = self.dispatch_stored_running_shell_actions(&turn_id)?;
                }
                Ok(1)
            }
            Ok(_) => {
                self.fail_bubblewrap_capability_probe_transaction_with_evidence(
                    marker,
                    transaction,
                    BubblewrapProbeFailureEvidence {
                        code: "bubblewrap_probe_identity_mismatch",
                        message: "Bubblewrap capability probe result did not match its requested identity",
                        degraded: false,
                        timed_out: false,
                        exit_code: Some(exit_code),
                        failure_class: "identity_mismatch",
                        framing_complete: true,
                        exact_sentinel,
                    },
                )?;
                Ok(1)
            }
            Err(message) if !current_key_matches => {
                self.fail_bubblewrap_capability_probe_transaction_with_evidence(
                    marker,
                    transaction,
                    BubblewrapProbeFailureEvidence {
                        code: "bubblewrap_probe_stale_identity",
                        message: &message,
                        degraded: false,
                        timed_out: false,
                        exit_code: Some(exit_code),
                        failure_class: "stale_identity",
                        framing_complete: true,
                        exact_sentinel,
                    },
                )?;
                Ok(1)
            }
            Err(message) if transaction.observed_output_truncated => {
                self.fail_bubblewrap_capability_probe_transaction_with_evidence(
                    marker,
                    transaction,
                    BubblewrapProbeFailureEvidence {
                        code: "bubblewrap_probe_output_truncated",
                        message: &message,
                        degraded: false,
                        timed_out: false,
                        exit_code: Some(exit_code),
                        failure_class: "output_truncated",
                        framing_complete: true,
                        exact_sentinel,
                    },
                )?;
                Ok(1)
            }
            Err(message) if exit_code != 0 => {
                self.fail_bubblewrap_capability_probe_transaction_with_evidence(
                    marker,
                    transaction,
                    BubblewrapProbeFailureEvidence {
                        code: "bubblewrap_probe_nonzero_exit",
                        message: &message,
                        degraded: false,
                        timed_out: false,
                        exit_code: Some(exit_code),
                        failure_class: "nonzero_exit",
                        framing_complete: true,
                        exact_sentinel,
                    },
                )?;
                Ok(1)
            }
            Err(message) => {
                let failure_class = if transaction.observed_output_preview.is_empty() {
                    "empty_output"
                } else {
                    "output_mismatch"
                };
                self.fail_bubblewrap_capability_probe_transaction_with_evidence(
                    marker,
                    transaction,
                    BubblewrapProbeFailureEvidence {
                        code: "bubblewrap_probe_output_mismatch",
                        message: &message,
                        degraded: false,
                        timed_out: false,
                        exit_code: Some(exit_code),
                        failure_class,
                        framing_complete: true,
                        exact_sentinel,
                    },
                )?;
                Ok(1)
            }
        }
    }

    /// Expires a Bubblewrap probe before any workload can be launched.
    pub(crate) fn expire_bubblewrap_capability_probe_transaction(
        &mut self,
        marker: &str,
        transaction: RunningShellTransactionRef,
        timeout_ms: u64,
        elapsed_ms: u64,
    ) -> Result<()> {
        self.interrupt_shell_transaction_pane(&transaction.pane_id)?;
        self.fail_bubblewrap_capability_probe_transaction(
            marker,
            transaction,
            "bubblewrap_probe_timeout",
            &format!(
                "Bubblewrap capability probe timed out after {elapsed_ms} ms (limit {timeout_ms} ms)"
            ),
            true,
            true,
        )
    }

    /// Records one fail-closed Bubblewrap probe outcome and settles the action
    /// that was waiting for it.
    pub(crate) fn fail_bubblewrap_capability_probe_transaction(
        &mut self,
        marker: &str,
        transaction: RunningShellTransactionRef,
        code: &str,
        message: &str,
        degraded: bool,
        timed_out: bool,
    ) -> Result<()> {
        self.fail_bubblewrap_capability_probe_transaction_with_evidence(
            marker,
            transaction,
            BubblewrapProbeFailureEvidence {
                code,
                message,
                degraded,
                timed_out,
                exit_code: None,
                failure_class: code,
                framing_complete: false,
                exact_sentinel: false,
            },
        )
    }

    /// Settles a failed capability probe with bounded typed evidence.
    fn fail_bubblewrap_capability_probe_transaction_with_evidence(
        &mut self,
        marker: &str,
        transaction: RunningShellTransactionRef,
        evidence: BubblewrapProbeFailureEvidence<'_>,
    ) -> Result<()> {
        let RunningShellTransactionKind::BubblewrapCapabilityProbe {
            budget_owner,
            waiters,
            cache_key,
            ..
        } = transaction.kind.clone()
        else {
            return Ok(());
        };
        if let Some(owner) = budget_owner {
            // Do not evict independently published capability evidence or
            // send a legacy failure result for the unissued workload.
            if self.pane_readiness_state(&transaction.pane_id) == PaneReadinessState::Busy {
                self.set_pane_readiness(
                    &transaction.pane_id,
                    if evidence.degraded {
                        PaneReadinessState::Degraded
                    } else {
                        PaneReadinessState::Ready
                    },
                );
            }
            self.retain_budget_capability_probe_failure(
                &transaction.turn_id,
                &transaction.pane_id,
                &owner,
                evidence.code,
            );
            return Ok(());
        }
        self.process
            .pane_bubblewrap_capabilities
            .remove(cache_key.as_ref());
        let previous = self.pane_readiness_state(&transaction.pane_id);
        self.set_pane_readiness(
            &transaction.pane_id,
            if evidence.degraded {
                PaneReadinessState::Degraded
            } else {
                PaneReadinessState::Ready
            },
        );
        self.append_agent_trace_turn_event(
            &transaction.pane_id,
            &transaction.turn_id,
            &format!(
                "pane_readiness {} -> {} reason={} marker={marker}",
                runtime_pane_readiness_state_name(previous),
                if evidence.degraded {
                    "degraded"
                } else {
                    "ready"
                },
                evidence.code
            ),
        )?;
        let terminal_observation = serde_json::json!({
            "source": "pty",
            "stream": "pty_combined",
            "marker": marker,
            "pane_id": transaction.pane_id,
            "transaction_turn_id": transaction.turn_id,
            "runtime_profile_version": cache_key.runtime_profile_version,
            "probe_sha256": cache_key.probe_sha256,
            "pane_environment_signature": cache_key.pane_environment_signature,
            "config_generation": cache_key.config_generation,
            "framing_complete": evidence.framing_complete,
            "exit_code": evidence.exit_code,
            "timed_out": evidence.timed_out,
            "combined_output_bytes": transaction.observed_output_bytes,
            "decoded_output_bytes": transaction.observed_output_preview.len(),
            "combined_output_preview": bubblewrap_probe_output_preview(
                &transaction.observed_output_preview
            ),
            "failure_class": evidence.failure_class,
            "exact_sentinel": evidence.exact_sentinel,
            "boundary_state": "bubblewrap-capability-probe-failed",
            "output_truncated": transaction.observed_output_truncated
        });
        let mut waiters_by_turn = std::collections::BTreeMap::<String, Vec<String>>::new();
        for (turn_id, action_id) in waiters {
            waiters_by_turn.entry(turn_id).or_default().push(action_id);
        }
        for (turn_id, action_ids) in waiters_by_turn {
            let mut waiter_transaction = transaction.clone();
            waiter_transaction.turn_id = turn_id;
            let message =
                crate::security::sandbox::bubblewrap_failure_remediation(evidence.message);
            let failures = action_ids
                .into_iter()
                .map(|action_id| RuntimeShellTransactionActionFailure {
                    action_id,
                    status: if evidence.timed_out {
                        ActionStatus::TimedOut
                    } else {
                        ActionStatus::Failed
                    },
                    code: evidence.code.to_string(),
                    message: message.clone(),
                    sent_to_pane: true,
                    terminal_observation: terminal_observation.clone(),
                    trace_reason: evidence.code.to_string(),
                })
                .collect();
            let _ =
                self.fail_running_shell_transaction_actions(&waiter_transaction, marker, failures)?;
        }
        Ok(())
    }
}
