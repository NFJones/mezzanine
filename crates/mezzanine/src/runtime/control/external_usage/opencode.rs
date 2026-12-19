//! Ordinary enrolled OpenCode completed-message observation admission.
//!
//! This path accepts only one bounded assistant completion from an exact live
//! persistent producer, normalizes it through the existing OpenCode owner, and
//! reuses native source-wide observation storage and the shared off-actor
//! accounting worker. It never creates a request marker, legacy launch
//! checkpoint, provider action or fallback owner.

use super::*;
use crate::integrations::bootstrap::opencode_stream;

/// Strict capability envelope; duplicate keys were rejected before decoding.
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Envelope {
    #[serde(rename = "launch_token")]
    _token: String,
    #[serde(rename = "generation")]
    _generation: u64,
    external_session_id: String,
    sequence: u64,
    message: opencode_stream::Message,
}

impl RuntimeSessionService {
    /// Admits one live finalized OpenCode assistant message under the exact
    /// ordinary enrollment and durable native source. The returned work is
    /// executed by the existing off-actor worker and durable acknowledgment path.
    pub(crate) fn prepare_external_opencode_observation(
        &mut self,
        request: &JsonRpcRequest,
        connection: &ControlConnectionState,
    ) -> Result<ExternalUsageWork> {
        self.require_live()?;
        if request.method != "agent/external/opencode-observation" || connection.initialized() {
            return Err(MezError::forbidden(
                "OpenCode observation requires capability-only ingress",
            ));
        }
        let Some(AuthenticatedPeer::UnixUser { uid }) = connection.authenticated_peer() else {
            return Err(MezError::forbidden(
                "OpenCode observation requires authenticated Unix transport",
            ));
        };
        crate::control::validate_control_method_params_schema(request)?;
        let raw = request.params.as_deref().unwrap_or("{}");
        if raw.len() > 4096 {
            return Err(MezError::invalid_args(
                "OpenCode observation metadata exceeds limit",
            ));
        }
        let params = crate::protocol::strict_json::decode(raw.as_bytes())?;
        let input: Envelope = serde_json::from_value(params.clone())
            .map_err(|_| MezError::invalid_args("OpenCode observation unavailable"))?;
        if input.sequence == 0 {
            return Err(MezError::invalid_args(
                "OpenCode observation sequence must be positive",
            ));
        }
        let digest = super::super::external_agents::credential(&params)?;
        self.reconcile_external_agent_registrations();
        let binding = self
            .control
            .external_agents()
            .bindings
            .get(&digest)
            .filter(|binding| {
                !binding.retired
                    && binding.uid == *uid
                    && params.get("generation").and_then(serde_json::Value::as_u64)
                        == Some(binding.generation)
                    && binding.harness == "opencode"
            })
            .ok_or_else(|| MezError::forbidden("ordinary OpenCode enrollment unavailable"))?;
        crate::integrations::harness_policy::require_active_external_harness(&binding.harness)?;
        let session = super::super::external_agents::text(&params, "external_session_id", 128)?;
        if input.external_session_id != session {
            return Err(MezError::invalid_args(
                "OpenCode observation session encoding changed",
            ));
        }
        if binding
            .registration
            .as_ref()
            .is_none_or(|registration| registration.external_session_id != session)
        {
            return Err(MezError::forbidden(
                "OpenCode observation session unavailable",
            ));
        }
        let enrollment = binding
            .enrollment
            .as_ref()
            .filter(|enrollment| {
                enrollment.usage_owner_is_durable && enrollment.provenance_is_live()
            })
            .ok_or_else(|| {
                MezError::new(
                    crate::error::MezErrorKind::NotImplemented,
                    "ordinary OpenCode source continuity unavailable",
                )
            })?;
        enrollment.authorize(connection)?;
        let pair = input
            .message
            .completed_observation(
                &session,
                &binding.accounting_owner,
                binding.accounting_origin.project_id().cloned(),
            )?
            .ok_or_else(|| MezError::invalid_args("OpenCode completed observation unavailable"))?;
        let report = pair.observation().clone();
        if report.completion_ms.is_some_and(|completion_ms| {
            completion_ms
                < binding
                    .enrolled_at_unix_seconds
                    .saturating_mul(1000)
                    .saturating_sub(5_000)
        }) {
            return Err(MezError::conflict(
                "OpenCode completed message predates ordinary source enrollment",
            ));
        }
        if report.owner != binding.accounting_owner
            || report.project != binding.accounting_origin.project_id().cloned()
            || report.harness != "opencode"
            || report.mode != "observation"
        {
            return Err(MezError::invalid_state(
                "OpenCode observation attribution changed",
            ));
        }
        let work = ExternalUsageWork {
            admission: 0,
            request_id: request.id.clone(),
            accounting_incarnation: self.control.external_usage().incarnation.clone(),
            store: self.persistence.cloned_token_usage_store().ok_or_else(|| {
                MezError::invalid_state("durable external accounting unavailable")
            })?,
            admitted_report: report.clone(),
            report,
            pane_id: binding.pane_id.clone(),
            process: binding.process.clone(),
            projection_id: None,
            now: current_unix_seconds(),
            request_marker: None,
            request_origin: None,
            socket_precommit_retry: false,
            opencode_handoff: None,
            native_observation: true,
            copilot_terminal: None,
            published: Arc::new(OnceLock::new()),
            #[cfg(test)]
            worker_gate: self.control.external_usage().worker_gate.clone(),
            #[cfg(test)]
            worker_probe: self.control.external_usage().worker_probe.clone(),
        };
        self.reserve_external_usage_work(work)
    }
}
