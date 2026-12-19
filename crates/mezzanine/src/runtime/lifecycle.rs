//! Runtime Lifecycle implementation.
//!
//! This module owns the runtime lifecycle boundary for Mezzanine. It keeps related
//! state transitions and helper routines localized so neighboring modules
//! interact through typed APIs instead of duplicating subsystem details.

#[cfg(test)]
use super::Path;
use super::{
    AuditActor, AuditRecord, EventKind, EventLog, EventVisibility, HookEvent, Result,
    RuntimeLifecycleState, RuntimeSessionService, Size, json_escape,
};
use crate::runtime::{
    ClientEvent, RenderInvalidationReason, RuntimeSideEffect, RuntimeTransition, ShutdownEvent,
};
#[cfg(test)]
use mez_mux::session::ClientTerminalDescriptor;
use mez_mux::session::PrimaryLifecycleEdge;

// Session lifecycle, primary attachment, and kill handling.

impl RuntimeSessionService {
    /// Runs the event log operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    pub fn event_log(&self) -> Option<&EventLog> {
        self.control.event_log()
    }

    /// Installs an isolated event log before an actor fixture starts.
    #[cfg(test)]
    pub(crate) fn replace_event_log_for_tests(&mut self, event_log: EventLog) {
        self.control.replace_event_log(Some(event_log));
    }

    /// Runs the lifecycle state operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    pub fn lifecycle_state(&self) -> RuntimeLifecycleState {
        self.session.lifecycle_state()
    }

    /// Reports whether the attached primary explicitly invoked session kill.
    pub(crate) fn explicitly_killed(&self) -> bool {
        self.session.explicitly_killed()
    }

    /// Sets lifecycle metadata in inert owner tests without native teardown or hooks.
    #[cfg(test)]
    pub(crate) fn set_lifecycle_state_for_tests(&mut self, state: RuntimeLifecycleState) {
        self.session.set_lifecycle_state(state);
    }

    /// Runs the socket path operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    #[cfg(test)]
    #[allow(
        dead_code,
        reason = "test-only adapter retained for focused boundary coverage"
    )]
    pub fn socket_path(&self) -> &Path {
        self.session.socket_path()
    }

    /// Runs the last attach at unix seconds operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    pub fn last_attach_at_unix_seconds(&self) -> Option<u64> {
        self.session.last_attach_at_unix_seconds()
    }

    /// Runs the attach primary operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    #[cfg(test)]
    pub fn attach_primary(
        &mut self,
        name: impl Into<String>,
        interactive: bool,
        terminal_size: Size,
        now_unix_seconds: u64,
    ) -> Result<mez_core::ids::ClientId> {
        self.require_attachable()?;
        let terminal = ClientTerminalDescriptor {
            columns: terminal_size.columns,
            rows: terminal_size.rows,
            term: self.terminal_term().to_string(),
            features: Vec::new(),
        };
        let transition = self.session.attach_primary_with_terminal_transition(
            name,
            interactive,
            Some(terminal),
        )?;
        let client_id = transition.client_id.clone();
        self.presentation.activate_client_state(&client_id);
        self.session.state = mez_mux::session::SessionState::Running;
        self.session
            .set_lifecycle_state(RuntimeLifecycleState::Running);
        self.sync_pane_resize_effects(&transition.resize_effects)?;
        if transition.lifecycle_edge == PrimaryLifecycleEdge::Attached {
            self.resume_detached_config_change_actions()?;
        }
        self.session
            .set_last_attach_at_unix_seconds(Some(now_unix_seconds));
        self.append_lifecycle_event(
            EventKind::ClientAttached,
            format!(
                r#"{{"client_id":"{}","role":"primary","columns":{},"rows":{}}}"#,
                json_escape(client_id.as_str()),
                terminal_size.columns,
                terminal_size.rows
            ),
        )?;
        self.persist_or_defer_registry_update()?;
        Ok(client_id)
    }

    /// Runs the detach primary operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    pub fn detach_primary(
        &mut self,
        primary_client_id: &mez_core::ids::ClientId,
        terminal_size: Size,
    ) -> Result<()> {
        self.require_live()?;
        let mut staged_session = self.session.clone();
        let terminal_resize_effects = staged_session
            .resize_authoritative_terminal_transition(primary_client_id, terminal_size)?;
        let transition = staged_session.detach_primary_transition(primary_client_id)?;
        let mut staged_event_log = self.control.event_log().cloned();
        self.persistence.with_staged_audit_log(|staged_audit_log| {
            for observer_client_id in &transition.revoked_observer_client_ids {
                if let Some(event_log) = staged_event_log.as_mut() {
                    event_log.append(
                        EventKind::ClientDetached,
                        Some(staged_session.id.to_string()),
                        EventVisibility::AllPrimaries,
                        format!(
                            r#"{{"client_id":"{}","role":"observer","reason":"view source detached","view_source_client_id":"{}"}}"#,
                            json_escape(observer_client_id.as_str()),
                            json_escape(primary_client_id.as_str())
                        ),
                    )?;
                }
                let mut record = AuditRecord::new(
                    staged_session.id.to_string(),
                    AuditActor {
                        kind: "runtime".to_string(),
                        id: "observer-view-source-detach".to_string(),
                    },
                    "client",
                    "detach",
                )
                .with_metadata("client_id", observer_client_id.to_string())
                .with_metadata("role", "observer")
                .with_metadata("reason", "view source detached")
                .with_metadata("view_source_client_id", primary_client_id.to_string());
                record.outcome = "succeeded".to_string();
                let _ = staged_audit_log.append(record)?;
            }
            Ok(())
        })?;
        self.agent
            .revoke_prompt_workers_for_client(primary_client_id);
        self.session = staged_session;
        self.control.replace_event_log(staged_event_log);
        self.abort_external_editor_sessions_for_client_detach(primary_client_id)?;
        self.sync_pane_resize_effects(&terminal_resize_effects)?;
        self.sync_pane_resize_effects(&transition.resize_effects)?;
        self.presentation.remove_client_state(primary_client_id);
        self.control
            .remove_unix_event_bindings_for_client(primary_client_id);
        for observer_client_id in &transition.revoked_observer_client_ids {
            self.presentation.remove_client_state(observer_client_id);
            self.control
                .remove_unix_event_bindings_for_client(observer_client_id);
        }
        let protected_clients = self.presentation.pending_client_references();
        self.session
            .prune_detached_client_summaries(&protected_clients);
        let terminal_size = transition.authoritative_size_after;
        if transition.lifecycle_edge == PrimaryLifecycleEdge::Detached {
            self.session
                .set_lifecycle_state(RuntimeLifecycleState::Detached);
            self.run_configured_completed_hooks(
                HookEvent::SessionDetach,
                &format!(
                    r#"{{"client_id":"{}","role":"primary","columns":{},"rows":{}}}"#,
                    json_escape(primary_client_id.as_str()),
                    terminal_size.columns,
                    terminal_size.rows
                ),
            )?;
        } else {
            self.session
                .set_lifecycle_state(RuntimeLifecycleState::Running);
        }
        self.append_lifecycle_event(
            EventKind::ClientDetached,
            format!(
                r#"{{"client_id":"{}","role":"primary","columns":{},"rows":{}}}"#,
                json_escape(primary_client_id.as_str()),
                terminal_size.columns,
                terminal_size.rows
            ),
        )?;
        self.persist_or_defer_registry_update()?;
        Ok(())
    }

    /// Applies a primary-client terminal resize delivered through async runtime
    /// event ingress.
    ///
    /// Events for stale or non-primary clients are ignored because they may
    /// arrive after a detach, observer disconnect, or primary handoff. The
    /// live primary path reuses the established terminal-resize behavior so
    /// pane geometry, tracked PTY sizes, registry state, and lifecycle events
    /// remain identical to the compatibility request path.
    pub fn apply_primary_client_resize_event(
        &mut self,
        client_id: &mez_core::ids::ClientId,
        size: Size,
    ) -> Result<bool> {
        if !self.session.is_attached_primary(client_id) {
            return Ok(false);
        }
        self.resize_attached_primary_terminal(client_id, size)?;
        Ok(true)
    }

    /// Applies one state-changing client event through the transport-neutral
    /// runtime transition contract.
    pub(crate) fn apply_client_lifecycle_transition(
        &mut self,
        event: ClientEvent,
    ) -> Result<RuntimeTransition> {
        let (applied, side_effects) = match event {
            ClientEvent::Resize { client_id, size } => {
                let layout_owner = self.session.layout_owner_client_id() == Some(&client_id);
                let applied = self.apply_primary_client_resize_event(&client_id, size)?;
                let side_effects = if !applied {
                    Vec::new()
                } else if layout_owner {
                    self.session
                        .clients()
                        .iter()
                        .filter(|client| client.state == mez_mux::session::ClientState::Attached)
                        .map(|client| RuntimeSideEffect::RenderClient {
                            client_id: client.id.clone(),
                            reason: RenderInvalidationReason::Layout,
                        })
                        .collect()
                } else {
                    vec![RuntimeSideEffect::RenderClient {
                        client_id,
                        reason: RenderInvalidationReason::Resize,
                    }]
                };
                (applied, side_effects)
            }
            ClientEvent::Disconnected { client_id, reason } => {
                let applied = self.apply_client_disconnect_event(&client_id, reason)?;
                let side_effects = if applied {
                    self.session
                        .clients()
                        .iter()
                        .filter(|client| client.state == mez_mux::session::ClientState::Attached)
                        .map(|client| RuntimeSideEffect::RenderClient {
                            client_id: client.id.clone(),
                            reason: RenderInvalidationReason::FullRedraw,
                        })
                        .collect()
                } else {
                    Vec::new()
                };
                (applied, side_effects)
            }
            ClientEvent::Input { .. }
            | ClientEvent::ResizeSignal { .. }
            | ClientEvent::OutputReady { .. } => {
                return Err(crate::error::MezError::invalid_state(
                    "client I/O and render signals require an async adapter transition",
                ));
            }
        };
        let mut side_effects = side_effects;
        if applied {
            side_effects.extend(self.registry_persistence_transition().side_effects);
        }
        Ok(RuntimeTransition {
            applied,
            side_effects,
        })
    }

    /// Applies an exact-client disconnect delivered through runtime ingress.
    ///
    /// Primary disconnects retain the established session-detach lifecycle.
    /// Observers, agents, and automation clients detach only themselves.
    /// Already detached or revoked clients are stale no-ops,
    /// making duplicate EOF, reset, and shutdown cleanup harmless.
    pub fn apply_client_disconnect_event(
        &mut self,
        client_id: &mez_core::ids::ClientId,
        reason: impl Into<String>,
    ) -> Result<bool> {
        let reason = reason.into();
        if self.session.is_attached_primary(client_id) {
            let terminal_size = self.session.authoritative_size;
            self.detach_primary(client_id, terminal_size)?;
            self.append_lifecycle_event(
                EventKind::Diagnostic,
                format!(
                    r#"{{"client_id":"{}","client_disconnect":"primary","reason":"{}"}}"#,
                    json_escape(client_id.as_str()),
                    json_escape(&reason)
                ),
            )?;
            self.persist_or_defer_registry_update()?;
            return Ok(true);
        }

        let Some(client) = self
            .session
            .clients()
            .iter()
            .find(|client| client.id == *client_id)
        else {
            return Ok(false);
        };
        if client.state != mez_mux::session::ClientState::Attached {
            return Ok(false);
        }
        let role = match client.role {
            mez_mux::session::ClientRole::Observer => "observer",
            mez_mux::session::ClientRole::Agent => "agent",
            mez_mux::session::ClientRole::Automation => "automation",
            mez_mux::session::ClientRole::Primary => return Ok(false),
        };
        self.session.detach_client_self(client_id)?;
        self.presentation.remove_client_state(client_id);
        self.control
            .remove_unix_event_bindings_for_client(client_id);
        let protected_clients = self.presentation.pending_client_references();
        self.session
            .prune_detached_client_summaries(&protected_clients);
        self.append_lifecycle_event(
            EventKind::ClientDetached,
            format!(
                r#"{{"client_id":"{}","role":"{}","reason":"{}"}}"#,
                json_escape(client_id.as_str()),
                role,
                json_escape(&reason)
            ),
        )?;
        self.persist_or_defer_registry_update()?;
        Ok(true)
    }

    /// Runs the kill session operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    pub fn kill_session(
        &mut self,
        primary_client_id: &mez_core::ids::ClientId,
        force: bool,
    ) -> Result<()> {
        self.require_live()?;
        let previous_state = self.session.lifecycle_state();
        if !self.session.is_attached_primary(primary_client_id) {
            return Err(crate::error::MezError::forbidden(
                "operation requires an attached primary client",
            ));
        }
        let panes_have_live_process = self
            .session
            .windows()
            .iter()
            .flat_map(|window| window.panes())
            .any(|pane| pane.live);
        let pane_ids = self
            .session
            .windows()
            .iter()
            .flat_map(|window| window.panes())
            .map(|pane| pane.id.to_string())
            .collect::<Vec<_>>();
        if force || !panes_have_live_process {
            self.fail_agent_turns_for_pane_shutdown(&pane_ids, "session killed")?;
        }
        self.session
            .set_lifecycle_state(RuntimeLifecycleState::Stopping);
        self.reconcile_active_turn_sleep_inhibition();
        if let Err(error) = self.session.kill_session(primary_client_id, force) {
            self.session.set_lifecycle_state(previous_state);
            return Err(error.into());
        }
        self.agent.cancel_all_agent_commands();
        self.cancel_pane_status_provider_work();
        self.presentation.clear_mouse_resize_drag_state();
        self.stop_all_active_pane_pipes();
        let terminated = self.terminate_all_runtime_pane_processes(force)?;
        let terminated_mcp_servers = self.clear_runtime_mcp_transports();
        self.persist_session_memory_to_disk();
        let cleared_memory = self.integration.session_memory_mut().clear_all();
        self.session
            .set_lifecycle_state(RuntimeLifecycleState::Killed);
        self.session.mark_explicitly_killed();
        self.run_configured_completed_hooks(
            HookEvent::SessionStop,
            &format!(
                r#"{{"client_id":"{}","lifecycle":"killed","terminated_panes":{},"terminated_mcp_servers":{},"cleared_session_memory":{}}}"#,
                json_escape(primary_client_id.as_str()),
                terminated,
                terminated_mcp_servers,
                cleared_memory
            ),
        )?;
        self.append_lifecycle_event(
            EventKind::Diagnostic,
            format!(
                r#"{{"client_id":"{}","lifecycle":"killed","terminated_panes":{},"terminated_mcp_servers":{},"cleared_session_memory":{}}}"#,
                json_escape(primary_client_id.as_str()),
                terminated,
                terminated_mcp_servers,
                cleared_memory
            ),
        )?;
        self.persist_or_defer_registry_update()?;
        Ok(())
    }

    /// Applies supervisor shutdown through the transport-neutral transition contract.
    pub(crate) fn apply_shutdown_transition(
        &mut self,
        shutdown: ShutdownEvent,
    ) -> Result<RuntimeTransition> {
        let applied = if shutdown.failed {
            self.apply_supervisor_failure_event(shutdown.reason, shutdown.force)?
        } else {
            self.apply_supervisor_shutdown_event(shutdown.reason, shutdown.force)?
        };
        let side_effects = if applied {
            self.session
                .clients()
                .iter()
                .filter(|client| client.state == mez_mux::session::ClientState::Attached)
                .map(|client| RuntimeSideEffect::RenderClient {
                    client_id: client.id.clone(),
                    reason: RenderInvalidationReason::FullRedraw,
                })
                .collect()
        } else {
            Vec::new()
        };
        let mut transition = RuntimeTransition {
            applied,
            side_effects,
        };
        if applied {
            transition
                .side_effects
                .extend(self.registry_persistence_transition().side_effects);
        }
        Ok(transition)
    }

    /// Applies a supervisor-originated shutdown event delivered through async
    /// runtime event ingress.
    ///
    /// Unlike `kill_session`, this path does not require a live primary client:
    /// it is used by supervisor, signal, or failed-service paths where the
    /// primary may already be gone. Non-forced shutdown transitions the runtime
    /// into stopping state and leaves live panes alone. Forced shutdown
    /// interrupts panes, clears live session shape, and removes the session from
    /// the registry.
    pub fn apply_supervisor_shutdown_event(
        &mut self,
        reason: impl Into<String>,
        force: bool,
    ) -> Result<bool> {
        match self.session.lifecycle_state() {
            RuntimeLifecycleState::Killed | RuntimeLifecycleState::Failed => return Ok(false),
            RuntimeLifecycleState::Stopping if !force => return Ok(false),
            RuntimeLifecycleState::Stopping
            | RuntimeLifecycleState::Running
            | RuntimeLifecycleState::Detached => {}
        }
        let reason = reason.into();
        let pane_ids = self
            .session
            .windows()
            .iter()
            .flat_map(|window| window.panes())
            .map(|pane| pane.id.to_string())
            .collect::<Vec<_>>();
        if force {
            self.fail_agent_turns_for_pane_shutdown(&pane_ids, "runtime supervisor shutdown")?;
        }
        self.session
            .set_lifecycle_state(RuntimeLifecycleState::Stopping);
        self.agent.cancel_all_agent_commands();
        self.reconcile_active_turn_sleep_inhibition();
        self.session.state = mez_mux::session::SessionState::Stopping;
        self.cancel_pane_status_provider_work();
        self.presentation.clear_mouse_resize_drag_state();

        if !force {
            self.append_lifecycle_event(
                EventKind::Diagnostic,
                format!(
                    r#"{{"lifecycle":"stopping","shutdown_reason":"{}","force":false}}"#,
                    json_escape(&reason)
                ),
            )?;
            self.persist_or_defer_registry_update()?;
            return Ok(true);
        }

        self.stop_all_active_pane_pipes();
        let terminated = self.terminate_all_runtime_pane_processes(force)?;
        let terminated_mcp_servers = self.clear_runtime_mcp_transports();
        self.persist_session_memory_to_disk();
        let cleared_memory = self.integration.session_memory_mut().clear_all();
        self.session.force_supervisor_shutdown();
        self.session
            .set_lifecycle_state(RuntimeLifecycleState::Killed);
        self.run_configured_completed_hooks(
            HookEvent::SessionStop,
            &format!(
                r#"{{"lifecycle":"shutdown","shutdown_reason":"{}","force":true,"terminated_panes":{},"terminated_mcp_servers":{},"cleared_session_memory":{}}}"#,
                json_escape(&reason),
                terminated,
                terminated_mcp_servers,
                cleared_memory
            ),
        )?;
        self.append_lifecycle_event(
            EventKind::Diagnostic,
            format!(
                r#"{{"lifecycle":"shutdown","shutdown_reason":"{}","force":true,"terminated_panes":{},"terminated_mcp_servers":{},"cleared_session_memory":{}}}"#,
                json_escape(&reason),
                terminated,
                terminated_mcp_servers,
                cleared_memory
            ),
        )?;
        Ok(true)
    }

    /// Applies a supervisor-originated failure event delivered through async
    /// runtime event ingress.
    ///
    /// Failed critical async services need a distinct state from graceful
    /// stopping and forced kill. This path records a failed lifecycle
    /// diagnostic, optionally interrupts live panes, fails active pane agent
    /// turns, and persists the registry update without requiring a primary
    /// client to still be attached.
    pub fn apply_supervisor_failure_event(
        &mut self,
        reason: impl Into<String>,
        force: bool,
    ) -> Result<bool> {
        match self.session.lifecycle_state() {
            RuntimeLifecycleState::Killed | RuntimeLifecycleState::Failed => return Ok(false),
            RuntimeLifecycleState::Stopping
            | RuntimeLifecycleState::Running
            | RuntimeLifecycleState::Detached => {}
        }
        let reason = reason.into();
        let pane_ids = self
            .session
            .windows()
            .iter()
            .flat_map(|window| window.panes())
            .map(|pane| pane.id.to_string())
            .collect::<Vec<_>>();
        self.fail_agent_turns_for_pane_shutdown(&pane_ids, "runtime supervisor failure")?;
        self.stop_all_active_pane_pipes();
        let terminated_panes = if force {
            self.terminate_all_runtime_pane_processes(force)?
        } else {
            0
        };
        let terminated_mcp_servers = self.clear_runtime_mcp_transports();
        self.session
            .set_lifecycle_state(RuntimeLifecycleState::Failed);
        self.cancel_pane_status_provider_work();
        self.presentation.clear_mouse_resize_drag_state();
        self.reconcile_active_turn_sleep_inhibition();
        self.session.state = mez_mux::session::SessionState::Failed;
        self.append_lifecycle_event(
            EventKind::Diagnostic,
            format!(
                r#"{{"lifecycle":"failed","shutdown_reason":"{}","force":{},"terminated_panes":{},"terminated_mcp_servers":{}}}"#,
                json_escape(&reason),
                force,
                terminated_panes,
                terminated_mcp_servers
            ),
        )?;
        Ok(true)
    }
}
