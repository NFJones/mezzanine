//! Runtime control ingress and snapshot async dispatch helpers.
//!
//! This module owns the frame-decoding loops used by the runtime control
//! adapter plus the small snapshot request handoff API used when repository I/O
//! must run outside the actor turn. Keeping these entry points separate from
//! the main dispatcher keeps `control::mod` focused on method dispatch and live
//! state shaping.

#[cfg(test)]
use super::super::MezError;
use super::super::{
    ControlConnectionState, EventKind, Result, RuntimeLifecycleState, RuntimeSessionService,
    RuntimeSnapshotControlAsyncOutcome, RuntimeSnapshotControlAsyncWork,
    RuntimeSnapshotControlAsyncWorkKind, RuntimeSnapshotOwnedCreationContext, RuntimeTransition,
    SnapshotRepository, decode_control_frame, encode_control_body, parse_json_rpc_request,
    runtime_json_rpc_error,
};
use super::protocol::runtime_snapshot_id_from_request;
use super::{runtime_json_string_field, runtime_subagent_spawn_request};
use crate::control::{authorize_control_request, validate_control_method_params_schema};
use mez_agent::{SubagentApprovalProvenance, SubagentSessionMode};

impl RuntimeSessionService {
    /// Runs the handle control input operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    #[cfg(test)]
    #[allow(
        dead_code,
        reason = "test-only adapter retained for focused boundary coverage"
    )]
    pub fn handle_control_input(
        &mut self,
        input: &[u8],
        max_content_length: usize,
    ) -> Result<(Vec<u8>, usize)> {
        self.require_live()?;
        let primary_client_id =
            self.session
                .layout_owner_client_id()
                .cloned()
                .ok_or_else(|| {
                    MezError::invalid_state("control service requires an attached primary")
                })?;
        let mut offset = 0usize;
        let mut output = Vec::new();
        while offset < input.len() {
            let (body, consumed) = decode_control_frame(&input[offset..], max_content_length)?;
            let response = self.dispatch_runtime_control_body(&body, &primary_client_id);
            output.extend_from_slice(&encode_control_body(&response));
            offset += consumed;
        }
        self.session
            .set_lifecycle_state(RuntimeLifecycleState::from_session_state(
                self.session.state,
            ));
        self.persist_registry_update()?;
        Ok((output, offset))
    }

    /// Runs the handle control input for connection operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    pub fn handle_control_input_for_connection(
        &mut self,
        input: &[u8],
        max_content_length: usize,
        connection: &mut ControlConnectionState,
    ) -> Result<(Vec<u8>, usize)> {
        self.require_live()?;
        self.bind_runtime_x11_proxy_for_connection(connection)?;
        let mut offset = 0usize;
        let mut output = Vec::new();
        while offset < input.len() {
            let (body, consumed) = decode_control_frame(&input[offset..], max_content_length)?;
            let response = self.dispatch_runtime_control_body_for_connection(&body, connection);
            output.extend_from_slice(&encode_control_body(&response));
            offset += consumed;
        }
        self.session
            .set_lifecycle_state(RuntimeLifecycleState::from_session_state(
                self.session.state,
            ));
        self.persist_or_defer_registry_update()?;
        Ok((output, offset))
    }

    /// Handles actor-owned control input and emits its registry persistence
    /// through the runtime transition contract.
    pub(crate) fn handle_control_input_for_connection_transition(
        &mut self,
        input: &[u8],
        max_content_length: usize,
        connection: &mut ControlConnectionState,
    ) -> Result<(Vec<u8>, usize, RuntimeTransition)> {
        let registry_before = self.registry_update_plan();
        let (output, consumed) =
            self.handle_control_input_for_connection(input, max_content_length, connection)?;
        let transition = if self.registry_update_plan() == registry_before {
            RuntimeTransition::default()
        } else {
            self.registry_persistence_transition()
        };
        Ok((output, consumed, transition))
    }

    /// Runs the handle control input for connection with snapshots operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    #[cfg(test)]
    #[allow(
        dead_code,
        reason = "test-only adapter retained for focused boundary coverage"
    )]
    pub fn handle_control_input_for_connection_with_snapshots(
        &mut self,
        input: &[u8],
        max_content_length: usize,
        connection: &mut ControlConnectionState,
        snapshots: &SnapshotRepository,
    ) -> Result<(Vec<u8>, usize)> {
        self.require_live()?;
        self.bind_runtime_x11_proxy_for_connection(connection)?;
        let mut offset = 0usize;
        let mut output = Vec::new();
        while offset < input.len() {
            let (body, consumed) = decode_control_frame(&input[offset..], max_content_length)?;
            let response = self.dispatch_runtime_control_body_for_connection_with_snapshots(
                &body, connection, snapshots,
            );
            output.extend_from_slice(&encode_control_body(&response));
            offset += consumed;
        }
        self.session
            .set_lifecycle_state(RuntimeLifecycleState::from_session_state(
                self.session.state,
            ));
        self.persist_or_defer_registry_update()?;
        Ok((output, offset))
    }

    /// Runs the handle control input for connection with snapshots async operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    pub async fn handle_control_input_for_connection_with_snapshots_async(
        &mut self,
        input: &[u8],
        max_content_length: usize,
        connection: &mut ControlConnectionState,
        snapshots: &SnapshotRepository,
    ) -> Result<(Vec<u8>, usize)> {
        self.require_live()?;
        self.bind_runtime_x11_proxy_for_connection(connection)?;
        let mut offset = 0usize;
        let mut output = Vec::new();
        while offset < input.len() {
            let (body, consumed) = decode_control_frame(&input[offset..], max_content_length)?;
            let response = self
                .dispatch_runtime_control_body_for_connection_with_snapshots_async(
                    &body, connection, snapshots,
                )
                .await;
            output.extend_from_slice(&encode_control_body(&response));
            offset += consumed;
        }
        self.session
            .set_lifecycle_state(RuntimeLifecycleState::from_session_state(
                self.session.state,
            ));
        self.persist_or_defer_registry_update()?;
        Ok((output, offset))
    }

    /// Handles actor-owned control input and emits its registry persistence
    /// through the runtime transition contract.
    pub(crate) async fn handle_control_input_for_connection_with_snapshots_transition(
        &mut self,
        input: &[u8],
        max_content_length: usize,
        connection: &mut ControlConnectionState,
        snapshots: &SnapshotRepository,
    ) -> Result<(Vec<u8>, usize, RuntimeTransition)> {
        let registry_before = self.registry_update_plan();
        let (output, consumed) = self
            .handle_control_input_for_connection_with_snapshots_async(
                input,
                max_content_length,
                connection,
                snapshots,
            )
            .await?;
        let transition = if self.registry_update_plan() == registry_before {
            RuntimeTransition::default()
        } else {
            self.registry_persistence_transition()
        };
        Ok((output, consumed, transition))
    }

    /// Prepares one control request for blocking work outside the actor turn.
    ///
    /// Non-snapshot requests, initialization requests, and unauthenticated
    /// connections return `None` so the caller can use the ordinary control
    /// dispatch path. Snapshot request validation errors are converted to a
    /// JSON-RPC response body because they are successful protocol handling,
    /// not actor transport failures.
    pub(crate) fn prepare_runtime_snapshot_control_async_work(
        &mut self,
        body: &str,
        connection: &ControlConnectionState,
    ) -> Option<std::result::Result<RuntimeSnapshotControlAsyncWork, String>> {
        let request = match parse_json_rpc_request(body) {
            Ok(request) => request,
            Err(error) => {
                return Some(Err(runtime_json_rpc_error(
                    "null",
                    error.kind(),
                    error.message(),
                )));
            }
        };
        let is_snapshot = request.method.starts_with("snapshot/");
        let is_config_reload = request.method == "config/reload";
        let is_fork_spawn = request.method == "agent/spawn";
        if !connection.initialized()
            || request.method == "control/initialize"
            || (!is_snapshot && !is_config_reload && !is_fork_spawn)
        {
            return None;
        }
        let Some(caller_client_id) = connection.caller_client_id().cloned() else {
            return Some(Err(runtime_json_rpc_error(
                &request.id,
                crate::error::MezErrorKind::Forbidden,
                "control connection has no authenticated session client",
            )));
        };
        if let Err(error) = authorize_control_request(&self.session, &caller_client_id, &request) {
            return Some(Err(runtime_json_rpc_error(
                &request.id,
                error.kind(),
                error.message(),
            )));
        }
        if let Err(error) = validate_control_method_params_schema(&request) {
            return Some(Err(runtime_json_rpc_error(
                &request.id,
                error.kind(),
                error.message(),
            )));
        }
        if is_config_reload
            && let Some(reply) = self.runtime_reload_early_reply(&request, &caller_client_id)
        {
            return Some(Err(reply));
        }
        if is_fork_spawn {
            let params = request.params.as_deref().unwrap_or("{}");
            // Leave malformed and non-fork requests in the ordinary dispatcher,
            // which owns response caching and precise control error semantics.
            let provenance = self
                .session
                .clients()
                .iter()
                .find(|client| client.id == caller_client_id)
                .map_or(SubagentApprovalProvenance::Requested, |client| {
                    if client.role == super::super::ClientRole::Primary {
                        SubagentApprovalProvenance::ExplicitUserApproval
                    } else {
                        SubagentApprovalProvenance::Requested
                    }
                });
            let spawn = runtime_subagent_spawn_request(params, provenance).ok()?;
            if spawn.session_mode != SubagentSessionMode::Fork
                || runtime_json_string_field(params, "idempotency_key").is_none()
            {
                return None;
            }
            let cache_key = format!(
                "{caller_client_id}:{}",
                runtime_json_string_field(params, "idempotency_key")?
            );
            if self
                .control
                .idempotency_mut()
                .cached_response(&cache_key, &request.method, &request.params)
                .is_ok_and(|cached| cached.is_some())
            {
                return None;
            }
            let read = match self.prepare_subagent_fork_read_work(&spawn.parent_agent_id) {
                Ok(Some(read)) => read,
                Ok(None) => return None,
                Err(error) => {
                    return Some(Err(runtime_json_rpc_error(
                        &request.id,
                        error.kind(),
                        error.message(),
                    )));
                }
            };
            return Some(Ok(RuntimeSnapshotControlAsyncWork {
                request,
                caller_client_id,
                kind: RuntimeSnapshotControlAsyncWorkKind::ForkSpawn {
                    read: Box::new(read),
                },
            }));
        }
        let kind = if is_config_reload {
            if let Err(error) = self.reserve_runtime_reload(&request, &caller_client_id) {
                return Some(Err(runtime_json_rpc_error(
                    &request.id,
                    error.kind(),
                    error.message(),
                )));
            }
            #[cfg(test)]
            let (preparation_started, preparation_release) =
                self.integration.config_reload_preparation_probe();
            RuntimeSnapshotControlAsyncWorkKind::ConfigReload {
                config_generation: self.session.config_generation,
                layers: self.integration.config_layers().to_vec(),
                #[cfg(test)]
                preparation_started,
                #[cfg(test)]
                preparation_release,
            }
        } else if request.method == "snapshot/resume" {
            RuntimeSnapshotControlAsyncWorkKind::Resume {
                shell: self.session.shell.clone().into(),
                hooks_validated: false,
            }
        } else {
            RuntimeSnapshotControlAsyncWorkKind::Dispatch {
                session: Box::new((*self.session).clone()),
                context: Box::new(RuntimeSnapshotOwnedCreationContext {
                    pane_captures: self.live_snapshot_pane_captures(),
                    navigation_source_client_id: Some(caller_client_id.clone()),
                    active_config_layers: self.live_snapshot_config_layers(),
                    frame_state: self.live_snapshot_frame_state(),
                    agent_sessions: self.live_snapshot_agent_sessions(),
                    approval_grants: self.live_snapshot_approval_grants(),
                    approval_requests: self.live_snapshot_approval_requests(),
                    message_state: match self.live_snapshot_message_state() {
                        Ok(state) => state,
                        Err(error) => {
                            return Some(Err(runtime_json_rpc_error(
                                &request.id,
                                error.kind(),
                                error.message(),
                            )));
                        }
                    },
                    unsettled_peer_presentations: self
                        .snapshot_unsettled_received_peer_message_presentations(),
                    mcp_servers: self.live_snapshot_mcp_servers(),
                }),
            }
        };
        Some(Ok(RuntimeSnapshotControlAsyncWork {
            request,
            caller_client_id,
            kind,
        }))
    }

    /// Completes a snapshot control request after repository I/O finished
    /// outside the actor turn.
    pub(crate) fn complete_runtime_snapshot_control_async_work(
        &mut self,
        work: RuntimeSnapshotControlAsyncWork,
        outcome: RuntimeSnapshotControlAsyncOutcome,
        connection: &mut ControlConnectionState,
    ) -> String {
        let _ = connection;
        if let RuntimeSnapshotControlAsyncWorkKind::ForkSpawn { read } = &work.kind {
            let RuntimeSnapshotControlAsyncOutcome::ForkSpawn(snapshot) = outcome else {
                return runtime_json_rpc_error(
                    &work.request.id,
                    crate::error::MezErrorKind::InvalidState,
                    "fork history worker returned an incompatible outcome",
                );
            };
            if let Err(error) =
                authorize_control_request(&self.session, &work.caller_client_id, &work.request)
            {
                return runtime_json_rpc_error(&work.request.id, error.kind(), error.message());
            }
            return self.dispatch_runtime_mutating_request_with_fork(
                work.request,
                &work.caller_client_id,
                Some((read, snapshot)),
            );
        }
        if let RuntimeSnapshotControlAsyncWorkKind::ConfigReload {
            config_generation,
            layers,
            ..
        } = &work.kind
        {
            if let RuntimeSnapshotControlAsyncOutcome::AuditRestoreReply(body) = outcome {
                return body;
            }
            let RuntimeSnapshotControlAsyncOutcome::ConfigReload(outcome) = outcome else {
                return runtime_json_rpc_error(
                    &work.request.id,
                    crate::error::MezErrorKind::InvalidState,
                    "configuration reload worker returned an incompatible outcome",
                );
            };
            // Preparation runs off-actor; the requesting client may no longer
            // be attached when its candidate comes back for adoption.
            if let Err(error) =
                authorize_control_request(&self.session, &work.caller_client_id, &work.request)
            {
                return self.remember_runtime_reload_refusal(
                    &work.request,
                    &work.caller_client_id,
                    error,
                );
            }
            return self.complete_runtime_config_reload(
                &work.request,
                &work.caller_client_id,
                *config_generation,
                layers,
                outcome,
            );
        }
        let result = match outcome {
            RuntimeSnapshotControlAsyncOutcome::ForkSpawn(_) => {
                Err(crate::error::MezError::invalid_state(
                    "fork history worker returned an incompatible outcome",
                ))
            }
            RuntimeSnapshotControlAsyncOutcome::ConfigReload(_)
            | RuntimeSnapshotControlAsyncOutcome::AuditRestoreReply(_) => {
                Err(crate::error::MezError::invalid_state(
                    "snapshot worker returned a configuration reload outcome",
                ))
            }
            RuntimeSnapshotControlAsyncOutcome::Dispatch(result) => result,
            RuntimeSnapshotControlAsyncOutcome::Resume(result) => {
                result.and_then(|(payload, _restored)| {
                    if !matches!(
                        work.kind,
                        RuntimeSnapshotControlAsyncWorkKind::Resume {
                            hooks_validated: true,
                            ..
                        }
                    ) {
                        self.require_snapshot_resume_hooks_allow(&payload)?;
                    }
                    let snapshot_id = runtime_snapshot_id_from_request(&work.request);
                    let resume_plan = payload.resume_plan();
                    self.apply_runtime_snapshot_resume_for_connection(
                        snapshot_id.as_str(),
                        payload,
                        resume_plan,
                        &work.caller_client_id,
                    )
                })
            }
        };
        let response_succeeded = result.is_ok();
        if let Err(error) = self.append_runtime_snapshot_audit(
            &work.request,
            &work.caller_client_id,
            if response_succeeded {
                "applied"
            } else {
                "failed"
            },
        ) {
            return runtime_json_rpc_error(&work.request.id, error.kind(), error.message());
        }
        if response_succeeded && work.request.method == "snapshot/create" {
            let _ = self.append_lifecycle_event(
                EventKind::SnapshotChanged,
                format!(
                    r#"{{"method":"{}","live_capture":true}}"#,
                    work.request.method
                ),
            );
        }
        let body = match result {
            Ok(result) => format!(
                r#"{{"jsonrpc":"2.0","id":{},"result":{result}}}"#,
                work.request.id
            ),
            Err(error) => runtime_json_rpc_error(&work.request.id, error.kind(), error.message()),
        };
        self.session
            .set_lifecycle_state(RuntimeLifecycleState::from_session_state(
                self.session.state,
            ));
        body
    }

    /// Completes actor-owned snapshot work and emits registry persistence as a
    /// runtime transition rather than deriving it in the async actor.
    pub(crate) fn complete_runtime_snapshot_control_async_work_transition(
        &mut self,
        work: RuntimeSnapshotControlAsyncWork,
        outcome: RuntimeSnapshotControlAsyncOutcome,
        connection: &mut ControlConnectionState,
    ) -> (String, RuntimeTransition) {
        let body = self.complete_runtime_snapshot_control_async_work(work, outcome, connection);
        let transition = self.registry_persistence_transition();
        (body, transition)
    }
}
