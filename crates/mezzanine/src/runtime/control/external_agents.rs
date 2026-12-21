//! Restricted external harness registrations from explicit launch or enrollment.
//!
//! An attached primary explicitly issues a capability for an exact local pane
//! root. Hooks present that capability over authenticated Unix transport without
//! becoming a primary, agent or automation client. Explicit launch retains only
//! digests; ordinary enrollment retains a redacted service-owned producer handle.
//! Registrations are observational: they cannot write input, approve actions or
//! resume native tasks. Lease expiry means unavailable telemetry, not death.
//! Original Codex command sources retain bounded dormant custody after silence,
//! with hidden/offline presence until a fresh native changed fact recovers them.
//! Runtime restart invalidates capabilities; no credential is persisted.

use std::collections::BTreeMap;

use base64::Engine;
use mez_agent::messaging::{AgentPresenceStatus, ProjectScopeId};
use mez_core::ids::{AgentId, ClientId, PaneId};
use rand::Rng;
use sha2::{Digest, Sha256};

use crate::control::{AuthenticatedPeer, ControlConnectionState, JsonRpcRequest};
use crate::error::{MezError, Result};
use crate::runtime::processes::RuntimePaneProcessIdentity;
use crate::runtime::{RuntimeSessionService, current_unix_seconds};

pub(super) const MAX_BINDINGS: usize = 256;
const LAUNCH_SECONDS: u64 = 120;
/// Finite visibility lease after independently qualified observer evidence.
pub(super) const LEASE_SECONDS: u64 = 60;
const TOMBSTONE_SECONDS: u64 = 300;

/// Bounded actor-owned registrations; ordinary handles are private/redacted.
#[derive(Debug, Default)]
pub(super) struct ExternalAgentRegistry {
    pub(super) bindings: BTreeMap<[u8; 32], LaunchBinding>,
    pub(super) enrollments: super::external_enrollment::EnrollmentAdmissions,
}

/// Exact local launch authority and optional registration settlement.
#[derive(Debug)]
pub(super) struct LaunchBinding {
    pub(super) uid: u32,
    pub(super) pane_id: String,
    pub(super) process: RuntimePaneProcessIdentity,
    pub(super) project_scope: Option<ProjectScopeId>,
    pub(super) generation: u64,
    pub(super) harness: String,
    pub(super) version: String,
    pub(super) expires: u64,
    /// Wall-clock seconds when this ordinary source was enrolled. Used only as
    /// supplementary historical exclusion; durable identity fences remain primary.
    pub(super) enrolled_at_unix_seconds: u64,
    pub(super) registration: Option<Registration>,
    pub(super) retired: bool,
    pub(super) accounting_owner: String,
    /// Project attribution frozen at explicit launch, separate from MMP scope.
    pub(super) accounting_origin: crate::storage::token_usage::AccountingOrigin,
    /// Ordinary lifecycle credentials remain tied to the exact producer.
    pub(super) enrollment: Option<super::external_enrollment::EnrollmentBinding>,
    /// Ordinary Pi reducer/receipt owner, isolated from generic presentation.
    pub(super) pi_lifecycle: Option<super::pi_observation::PiLifecycleProjection>,
}

impl LaunchBinding {
    /// Reports live telemetry without renewing or retiring anything. An ordinary
    /// producer must remain natively live; its qualified connected observer can
    /// bridge a delayed maintenance tick. Legacy launches require their actual
    /// lease deadline because no ordinary observer provenance was established.
    pub(super) fn has_current_telemetry(&self, now: u64) -> bool {
        !self.retired
            && self
                .enrollment
                .as_ref()
                .is_none_or(|enrollment| enrollment.provenance_is_live())
            && !self
                .enrollment
                .as_ref()
                .is_some_and(|source| source.codex_telemetry_dormant())
            && (self.expires > now
                || self
                    .enrollment
                    .as_ref()
                    .is_some_and(|enrollment| enrollment.has_live_observer()))
    }

    /// Labels server-observed transport health independently of vendor state.
    /// Lost observers may retain a remaining lease, never proof of completion
    /// or producer death. Legacy lease health carries no observer attestation.
    fn telemetry_health(&self) -> &'static str {
        match &self.enrollment {
            Some(enrollment) if enrollment.has_live_observer() => "enrolled",
            Some(enrollment) if enrollment.awaiting_first_curated_proof() => "awaiting-first-proof",
            Some(_) => "connection-lost",
            None => "lease-active",
        }
    }

    /// Distinguishes actually observed request reports from source unavailability.
    /// Legacy externally reported accounting is not a completeness/invoice claim.
    /// Native-qualified inherited Pi gaps remain visible before the recovered
    /// observer's first callback allocates its new lifecycle projection.
    fn usage_coverage(&self) -> &'static str {
        if let Some(reason) = self
            .pi_lifecycle
            .as_ref()
            .and_then(|projection| projection.usage_gap_coverage())
            .or_else(|| {
                self.enrollment
                    .as_ref()
                    .and_then(|enrollment| enrollment.inherited_usage_gap())
                    .map(|reason| reason.coverage())
            })
        {
            return reason;
        }
        if let Some(reason) = self
            .enrollment
            .as_ref()
            .and_then(|enrollment| enrollment.curated_usage_gap_coverage())
        {
            return reason;
        }
        if let Some(reason) = self
            .enrollment
            .as_ref()
            .and_then(|source| source.codex_request_gap_coverage())
        {
            return reason;
        }
        if let Some(coverage) = self
            .enrollment
            .as_ref()
            .and_then(|source| source.copilot_usage_coverage())
        {
            return coverage;
        }
        if self
            .enrollment
            .as_ref()
            .is_some_and(|enrollment| enrollment.request_reports_seen)
        {
            "request-bound-external-reported"
        } else if self
            .enrollment
            .as_ref()
            .is_some_and(|enrollment| enrollment.completed_message_reports_seen)
        {
            "completed-message-external-reported"
        } else if self.enrollment.is_some() {
            "unavailable-source-continuity"
        } else {
            "external-reported"
        }
    }
}

/// Immutable registration metadata, bound to a single server-issued launch.
#[derive(Debug, Clone)]
pub(super) struct Registration {
    pub(super) agent_id: AgentId,
    pub(super) external_session_id: String,
    pub(super) display_name: String,
    objective: Option<String>,
    /// Latest normalized observation, retained independently of hook connections.
    pub(super) presentation: Option<super::external_telemetry::ExternalPresentation>,
}

/// Parses bounded inert metadata without echoing rejected payloads.
pub(super) fn text(params: &serde_json::Value, key: &str, max: usize) -> Result<String> {
    let value = params
        .get(key)
        .and_then(serde_json::Value::as_str)
        .filter(|value| {
            !value.trim().is_empty()
                && value.len() <= max
                && !value.chars().any(|ch| {
                    ch.is_control()
                        || matches!(ch, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
                })
        })
        .ok_or_else(|| {
            MezError::invalid_args(format!("external agent {key} must be bounded inert text"))
        })?;
    Ok(value.to_string())
}

/// Hashes only well-shaped credential input; diagnostics never include it.
pub(super) fn credential(params: &serde_json::Value) -> Result<[u8; 32]> {
    let token = params
        .get("launch_token")
        .and_then(serde_json::Value::as_str)
        .filter(|value| {
            value.len() == 43
                && value
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
        })
        .ok_or_else(|| MezError::forbidden("external launch capability unavailable"))?;
    Ok(Sha256::digest(token.as_bytes()).into())
}

impl RuntimeSessionService {
    /// Issues a short-lived capability only to an attached primary. The launcher
    /// must pass the returned credential privately, never in argv or logs.
    pub(super) fn issue_external_agent_launch(
        &mut self,
        client: &ClientId,
        params: &str,
    ) -> Result<String> {
        self.require_live()?;
        if !self.session.is_attached_primary(client) {
            return Err(MezError::forbidden(
                "external launch issuance requires an attached primary",
            ));
        }
        let params: serde_json::Value = serde_json::from_str(params)
            .map_err(|_| MezError::invalid_args("external launch params must be an object"))?;
        let pane_id = text(&params, "pane_id", 64)?;
        let harness = text(&params, "harness", 64)?;
        if !harness.bytes().all(|byte| {
            byte.is_ascii_lowercase() || byte.is_ascii_digit() || matches!(byte, b'-' | b'_')
        }) {
            return Err(MezError::invalid_args(
                "external harness must be a lowercase identifier",
            ));
        }
        let version = text(&params, "version", 128)?;
        crate::integrations::harness_policy::require_active_external_harness(&harness)?;
        self.refresh_project_trust_store_from_disk_if_changed()?;
        self.reconcile_external_agent_registrations();
        let process = self
            .pane_process_identity(&pane_id)
            .map_err(|_| MezError::conflict("external launch pane root unavailable"))?;
        if process.role != crate::runtime::processes::RuntimePaneProcessRole::AdapterOwnedRoot {
            return Err(MezError::conflict("external launch pane root unavailable"));
        }
        if let Some(witness) = params.get("root_generation") {
            let generation = witness.as_u64().filter(|value| *value > 0).ok_or_else(|| {
                MezError::invalid_args("external launch root witness unavailable")
            })?;
            // Numeric provenance grants no authority. The attached primary is
            // required above; this only narrows issuance to a retained exact
            // predecessor root, including a retired registration's tombstone.
            let predecessor = self
                .control
                .external_agents()
                .bindings
                .values()
                .find(|binding| binding.generation == generation)
                .filter(|binding| {
                    binding.uid == crate::runtime::current_effective_uid()
                        && binding.pane_id == pane_id
                        && binding.harness == harness
                        && binding.process.same_incarnation(&process)
                })
                .ok_or_else(|| MezError::conflict("external launch root changed"))?;
            if predecessor.expires <= current_unix_seconds() {
                return Err(MezError::conflict("external launch root witness expired"));
            }
        }
        let project_scope = self
            .trusted_project_root_for_pane(&pane_id)
            .map(mez_agent::messaging::ProjectMembership::from_canonical_root)
            .map(|membership| membership.scope_id());
        let accounting_origin = self.capture_pane_process_accounting_origin(&pane_id);
        let (registry, next_generation) = self.control.external_agents_and_generation_mut();
        if registry.bindings.len() >= MAX_BINDINGS {
            return Err(MezError::new(
                crate::error::MezErrorKind::RateLimited,
                "external launch registry is full",
            ));
        }
        let generation = next_generation
            .checked_add(1)
            .ok_or_else(|| MezError::invalid_state("external launch generation exhausted"))?;
        *next_generation = generation;
        let mut bytes = [0u8; 32];
        rand::rng().fill_bytes(&mut bytes);
        let token = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes);
        let digest = Sha256::digest(token.as_bytes()).into();
        let expires = current_unix_seconds().saturating_add(LAUNCH_SECONDS);
        registry.bindings.insert(
            digest,
            LaunchBinding {
                uid: crate::runtime::current_effective_uid(),
                pane_id,
                process,
                project_scope,
                generation,
                harness,
                version,
                expires,
                enrolled_at_unix_seconds: current_unix_seconds(),
                registration: None,
                retired: false,
                accounting_owner: crate::storage::token_usage::new_token_usage_event_id(),
                accounting_origin,
                enrollment: None,
                pi_lifecycle: None,
            },
        );
        Ok(
            serde_json::json!({"protocol":"external-agent/1", "launch_token":token,
            "generation":generation, "expires_at_unix_seconds":expires,
            "lease_seconds":LEASE_SECONDS})
            .to_string(),
        )
    }

    /// Handles capability-only hook traffic before ordinary client initialization.
    /// Initialized clients and remote peers cannot use this restricted ingress.
    pub(super) fn dispatch_external_agent_request(
        &mut self,
        request: &JsonRpcRequest,
        connection: &ControlConnectionState,
    ) -> Result<String> {
        self.require_live()?;
        if connection.initialized() {
            return Err(MezError::forbidden(
                "external hooks must use a capability-only connection",
            ));
        }
        let Some(AuthenticatedPeer::UnixUser { uid }) = connection.authenticated_peer() else {
            return Err(MezError::forbidden(
                "external hooks require authenticated Unix transport",
            ));
        };
        crate::control::validate_control_method_params_schema(request)?;
        let params: serde_json::Value =
            serde_json::from_str(request.params.as_deref().unwrap_or("{}"))
                .map_err(|_| MezError::invalid_args("external agent params must be an object"))?;
        let digest = credential(&params)?;
        self.reconcile_external_agent_registrations();
        let binding = self
            .control
            .external_agents()
            .bindings
            .get(&digest)
            .ok_or_else(|| MezError::forbidden("external launch capability unavailable"))?;
        if binding.uid != *uid
            || params.get("generation").and_then(serde_json::Value::as_u64)
                != Some(binding.generation)
        {
            return Err(MezError::forbidden(
                "external launch capability unavailable",
            ));
        }
        if let Some(enrollment) = &binding.enrollment {
            if binding.retired {
                enrollment.authorize_connection(connection)?;
            } else {
                enrollment.authorize(connection)?;
            }
        }
        if binding.retired {
            if request.method == "agent/external/pi-observation" {
                return self.apply_external_pi_observation(digest, request);
            }
            let session = text(&params, "external_session_id", 128)?;
            if binding
                .registration
                .as_ref()
                .is_none_or(|registration| registration.external_session_id != session)
            {
                return Err(MezError::conflict("external registration unavailable"));
            }
            if request.method == "agent/external/deregister" {
                return Ok(serde_json::json!({"retired":true,"changed":false,"generation":binding.generation}).to_string());
            }
            return Err(MezError::conflict(
                "external launch has retired; request a new launch",
            ));
        }
        let result = match request.method.as_str() {
            "agent/external/pi-observation" => self.apply_external_pi_observation(digest, request),
            "agent/external/register" => self.register_external_agent(digest, &params),
            "agent/external/presentation" => {
                if binding.pi_lifecycle.is_some() {
                    Err(MezError::conflict(
                        "external Pi lifecycle owns presentation sequence",
                    ))
                } else {
                    self.update_external_presentation(digest, &params)
                }
            }
            "agent/external/renew" => {
                let external_session_id = text(&params, "external_session_id", 128)?;
                let binding = self
                    .control
                    .external_agents_mut()
                    .bindings
                    .get_mut(&digest)
                    .ok_or_else(|| MezError::forbidden("external launch capability unavailable"))?;
                let registration = binding
                    .registration
                    .as_ref()
                    .filter(|registration| registration.external_session_id == external_session_id)
                    .ok_or_else(|| MezError::conflict("external registration unavailable"))?;
                binding.expires = current_unix_seconds().saturating_add(LEASE_SECONDS);
                let mut response = serde_json::json!({"agent_id":registration.agent_id.as_str(),"generation":binding.generation,
                    "expires_at_unix_seconds":binding.expires});
                if let Some(checkpoint) = self.external_source_checkpoint(digest) {
                    response["source_receipt"] = checkpoint;
                }
                Ok(response.to_string())
            }
            "agent/external/deregister" => {
                let external_session_id = text(&params, "external_session_id", 128)?;
                if binding.registration.as_ref().is_none_or(|registration| {
                    registration.external_session_id != external_session_id
                }) {
                    return Err(MezError::conflict("external registration unavailable"));
                }
                self.retire_external_agent_binding(digest);
                Ok(serde_json::json!({"retired":true,"changed":true}).to_string())
            }
            _ => Err(MezError::invalid_args(
                "unsupported external agent operation",
            )),
        };
        if result.is_ok()
            && request.method != "agent/external/deregister"
            && let Some(enrollment) = self
                .control
                .external_agents_mut()
                .bindings
                .get_mut(&digest)
                .and_then(|binding| binding.enrollment.as_mut())
            && let Some(origin) = connection.unix_origin()
        {
            enrollment.observe_connection(origin);
        }
        if result.is_ok() {
            self.record_external_source_anchor(digest);
        }
        result
    }

    /// Registers immutable bounded metadata once; identical reply-loss retries
    /// return the original identity, while conflicting reuse fails closed.
    pub(super) fn register_external_agent(
        &mut self,
        digest: [u8; 32],
        params: &serde_json::Value,
    ) -> Result<String> {
        let external_session_id = text(params, "external_session_id", 128)?;
        let display_name = text(params, "display_name", 128)?;
        let objective = match params.get("objective") {
            None | Some(serde_json::Value::Null) => None,
            _ => Some(text(params, "objective", 512)?),
        };
        let binding = self
            .control
            .external_agents()
            .bindings
            .get(&digest)
            .ok_or_else(|| MezError::forbidden("external launch capability unavailable"))?;
        if let Some(registration) = &binding.registration {
            if registration.external_session_id != external_session_id
                || registration.display_name != display_name
                || registration.objective != objective
            {
                return Err(MezError::conflict(
                    "external registration metadata differs from launch settlement",
                ));
            }
            return Ok(serde_json::json!({"agent_id":registration.agent_id.as_str(),"generation":binding.generation,
                "expires_at_unix_seconds":binding.expires,"registered":true,"controls":[]}).to_string());
        }
        let pane_id = binding.pane_id.clone();
        let scope = binding.project_scope.clone();
        let descriptor = self
            .find_pane_descriptor(&pane_id)
            .ok_or_else(|| MezError::conflict("external launch pane unavailable"))?;
        let identity = self
            .control
            .message_service_mut()
            .register_agent_with_objective(
                PaneId::opaque(pane_id),
                Some(descriptor.window_id),
                "external-harness",
                vec!["external-harness".to_string(), "observational".to_string()],
                objective.as_deref(),
            )?;
        self.control
            .message_service_mut()
            .rebind_agent_project_scope(&identity.agent_id, scope)?;
        self.control.message_service_mut().update_presence(
            &identity.agent_id,
            AgentPresenceStatus::Available,
            current_unix_seconds().saturating_mul(1000),
        )?;
        let binding = self
            .control
            .external_agents_mut()
            .bindings
            .get_mut(&digest)
            .ok_or_else(|| MezError::invalid_state("external launch owner disappeared"))?;
        binding.expires = current_unix_seconds().saturating_add(LEASE_SECONDS);
        let response = serde_json::json!({"agent_id":identity.agent_id.as_str(),"generation":binding.generation,
            "expires_at_unix_seconds":binding.expires,"registered":true,"controls":[]}).to_string();
        binding.registration = Some(Registration {
            agent_id: identity.agent_id,
            external_session_id,
            display_name,
            objective,
            presentation: None,
        });
        Ok(response)
    }

    /// Retires only one exact registration and retains a bounded retry tombstone.
    pub(super) fn retire_external_agent_binding(&mut self, digest: [u8; 32]) {
        self.retire_external_source_anchor(digest);
        let registry = self.control.external_agents_mut();
        let Some(binding) = registry.bindings.get_mut(&digest) else {
            return;
        };
        if binding.retired {
            return;
        }
        if let Some(enrollment) = &binding.enrollment {
            enrollment.invalidate_copilot_observer();
        }
        binding.retired = true;
        binding.expires = current_unix_seconds().saturating_add(TOMBSTONE_SECONDS);
        if let Some(enrollment) = &mut binding.enrollment {
            enrollment.ancestry = None;
        }
        let pane_id = binding.pane_id.clone();
        let accounting_owner = binding.accounting_owner.clone();
        let owner = format!("external-registration:{}", binding.generation);
        let agent_id = binding
            .registration
            .as_ref()
            .map(|registration| registration.agent_id.clone());
        if binding.enrollment.is_some()
            && let Some(registration) = &binding.registration
        {
            registry.enrollments.helper_targets.remove(
                binding.uid,
                &binding.harness,
                &registration.external_session_id,
                digest,
            );
        }
        if !registry
            .bindings
            .values()
            .any(|binding| !binding.retired && binding.accounting_owner == accounting_owner)
        {
            self.control
                .external_usage_begins_mut()
                .origins
                .retain(|(owner, _), _| owner != &accounting_owner);
        }
        self.presentation
            .set_pane_harness_status(&pane_id, &owner, None);
        if let Some(agent_id) = agent_id {
            self.control
                .message_service_mut()
                .retire_observational_identity(&agent_id);
        }
    }

    /// Refreshes connected ordinary observers from existing idle maintenance,
    /// independent of callback cadence. No legacy launch is renewed this way.
    pub(crate) fn renew_connected_external_observers(&mut self) {
        let now = current_unix_seconds();
        let mut renewed = Vec::new();
        for (digest, binding) in &mut self.control.external_agents_mut().bindings {
            if !binding.retired
                && binding
                    .enrollment
                    .as_mut()
                    .is_some_and(|enrollment| enrollment.idle_renewable())
            {
                binding.expires = now.saturating_add(LEASE_SECONDS);
                renewed.push(*digest);
            }
        }
        self.refresh_external_source_diagnostics();
        for digest in renewed {
            self.queue_external_source_renewal(digest);
        }
    }

    /// Expires missing renewal or replaced pane roots without claiming death.
    fn external_agent_binding_needs_retirement(&self, binding: &LaunchBinding, now: u64) -> bool {
        !binding.retired
            && ((!binding.has_current_telemetry(now) && !binding.can_wait_for_codex_callback())
                || self.find_pane_descriptor(&binding.pane_id).is_none()
                || !self.pane_process_identity_is_current(&binding.pane_id, &binding.process))
    }

    /// Reconciles only one captured/indexed target, using the identical global
    /// maintenance predicate but without sweeping unrelated registrations.
    pub(super) fn reconcile_external_agent_registration(&mut self, digest: [u8; 32]) {
        let retire = self
            .control
            .external_agents()
            .bindings
            .get(&digest)
            .is_some_and(|binding| {
                self.external_agent_binding_needs_retirement(binding, current_unix_seconds())
            });
        if retire
            || self
                .suspend_idle_codex_source(digest, current_unix_seconds())
                .is_err()
        {
            self.retire_external_agent_binding(digest);
        }
    }

    /// Expires missing renewal or replaced pane roots without claiming death.
    /// Original Codex command sources become invisible/dormant on silence while
    /// retaining their bounded native namespace for fresh callback recovery.
    /// Returns retirement and coalesced visibility changes for actor redraw.
    pub(crate) fn reconcile_external_agent_registrations(&mut self) -> usize {
        self.prune_external_source_anchors();
        let now = current_unix_seconds();
        let mut retired = self
            .control
            .external_agents()
            .bindings
            .iter()
            .filter_map(|(digest, binding)| {
                self.external_agent_binding_needs_retirement(binding, now)
                    .then_some(*digest)
            })
            .collect::<Vec<_>>();
        for digest in &retired {
            self.retire_external_agent_binding(*digest);
        }
        let candidates = self
            .control
            .external_agents()
            .bindings
            .keys()
            .copied()
            .collect::<Vec<_>>();
        for digest in candidates {
            if self.suspend_idle_codex_source(digest, now).is_err() {
                self.retire_external_agent_binding(digest);
                retired.push(digest);
            }
        }
        self.control
            .external_agents_mut()
            .enrollments
            .curated_namespaces
            .prune();
        self.control
            .external_agents_mut()
            .bindings
            .retain(|_, binding| !binding.retired || binding.expires > now);
        let visibility_changes = self
            .control
            .external_agents_mut()
            .bindings
            .values_mut()
            .filter_map(|binding| binding.enrollment.as_mut())
            .map(|source| usize::from(source.take_codex_visibility_change()))
            .sum::<usize>();
        let paired_before = self.control.server_paired().bindings.len();
        self.cleanup_server_paired();
        let paired_retired =
            paired_before.saturating_sub(self.control.server_paired().bindings.len());
        let cursor_paired_changes = self.cleanup_cursor_paired();
        #[cfg(target_os = "linux")]
        let cursor_paired_changes =
            cursor_paired_changes.saturating_add(self.control.copilot_managed_status.prune(now));
        retired
            .len()
            .saturating_add(visibility_changes)
            .saturating_add(paired_retired)
            .saturating_add(cursor_paired_changes)
    }

    /// Keeps bounded lease and non-authorizing creator-fence cleanup active;
    /// tombstone GC cannot strand a retired creator FD after its actual exit.
    pub(crate) fn external_agent_cleanup_needed(&self) -> bool {
        #[cfg(target_os = "linux")]
        if !self.control.copilot_managed_status.is_empty() {
            return true;
        }
        !self.control.external_agents().bindings.is_empty()
            || !self.control.external_sources().is_empty()
            || self.server_paired_cleanup_needed()
            || self.cursor_paired_cleanup_needed()
            || !self
                .control
                .external_agents()
                .enrollments
                .curated_namespaces
                .is_empty()
    }

    /// Retires runtime-only external identities after snapshot replacement.
    /// No capability survives restart, so restored metadata cannot revive a run.
    pub(crate) fn retire_unbound_external_message_identities(&mut self) {
        self.retire_all_external_source_anchors();
        self.retire_all_server_paired_sources();
        self.retire_all_cursor_paired_sources();
        #[cfg(target_os = "linux")]
        {
            self.control.copilot_managed_status = Default::default();
        }
        self.invalidate_external_enrollment_admissions();
        let identities = self
            .control
            .message_service()
            .discover_agents_filtered_session_wide(
                None,
                None,
                None,
                Some("external-harness"),
                None,
                &[],
            );
        for identity in identities {
            self.control
                .message_service_mut()
                .retire_observational_identity(&identity.agent_id);
        }
        let owners = self
            .control
            .external_agents()
            .bindings
            .values()
            .map(|binding| {
                (
                    binding.pane_id.clone(),
                    format!("external-registration:{}", binding.generation),
                )
            })
            .collect::<Vec<_>>();
        for (pane, owner) in owners {
            self.presentation
                .set_pane_harness_status(&pane, &owner, None);
        }
        let registry = self.control.external_agents_mut();
        registry.bindings.clear();
        registry.enrollments.helper_targets = Default::default();
    }

    /// Returns current metadata for one registered external identity.
    pub(crate) fn external_agent_metadata(&self, agent_id: &str) -> Option<serde_json::Value> {
        self.external_agent_rows()
            .into_iter()
            .find(|row| row["agent_id"] == agent_id)
    }

    /// Advances an exact lease deadline deterministically in lifecycle tests.
    #[cfg(test)]
    pub(crate) fn expire_external_agent_for_tests(&mut self, agent_id: &str) {
        for binding in self.control.external_agents_mut().bindings.values_mut() {
            if binding
                .registration
                .as_ref()
                .is_some_and(|registration| registration.agent_id.as_str() == agent_id)
            {
                binding.expires = 0;
            }
        }
    }

    /// Supplies administrative metadata independently of native shell sessions.
    pub(crate) fn external_agent_rows(&self) -> Vec<serde_json::Value> {
        let now = current_unix_seconds();
        let mut rows = self.control.external_agents().bindings.values().filter_map(|binding| {
            let registration = binding.registration.as_ref()?;
            if !binding.has_current_telemetry(now) || !self.pane_process_identity_is_current(&binding.pane_id, &binding.process) { return None; }
            let descriptor = self.find_pane_descriptor(&binding.pane_id)?;
            Some(serde_json::json!({"agent_id":registration.agent_id.as_str(),"pane_id":binding.pane_id,
                "window_id":descriptor.window_id.as_str(),"kind":"primary","harness":binding.harness,
                "harness_version":binding.version,"display_name":registration.display_name,
                "objective":registration.objective,"generation":binding.generation,
                "external_session_id":registration.external_session_id,"status":registration.presentation.as_ref().map_or("available", |observation| observation.state.as_str()),
                "status_source":"external-reported",
                "telemetry_health":binding.telemetry_health(),"usage_coverage":binding.usage_coverage(),
                "presence_source":"renewable-telemetry-lease","controls":[],"native":false}))
        }).collect::<Vec<_>>();
        rows.extend(self.server_paired_rows());
        rows.extend(self.cursor_paired_rows());
        #[cfg(target_os = "linux")]
        rows.extend(self.control.copilot_managed_status.rows(now));
        rows
    }

    /// Joins external rows to an already-authorized native control response.
    pub(super) fn append_external_agent_list_rows(&self, response: String) -> String {
        let Ok(mut value) = serde_json::from_str::<serde_json::Value>(&response) else {
            return response;
        };
        if let Some(rows) = value
            .get_mut("result")
            .and_then(|result| result.get_mut("agents"))
            .and_then(serde_json::Value::as_array_mut)
        {
            rows.extend(self.external_agent_rows());
        }
        if let Some(result) = value
            .get_mut("result")
            .and_then(serde_json::Value::as_object_mut)
        {
            let totals = self.external_token_usage(None).into_iter().map(|((harness, model), usage)| {
                serde_json::json!({"harness":harness,"provider":model.provider,"model":model.model,
                    "input_tokens":usage.input_tokens,"output_tokens":usage.output_tokens,
                    "cached_input_tokens":usage.cached_input_tokens,"cache_write_input_tokens":usage.cache_write_input_tokens,
                    "source":"external-reported","scope":"runtime-instance"})
            }).collect::<Vec<_>>();
            result.insert(
                "external_token_usage".to_string(),
                serde_json::json!(totals),
            );
        }
        value.to_string()
    }
}
