//! Runtime control helpers for mutating session and terminal requests.
//!
//! This module owns runtime-backed mutating control operations for session,
//! window, pane, observer, terminal, agent-shell, MCP retry, and pane capture
//! requests. The parent control module keeps request routing and shared context
//! helpers while this module keeps live session mutations out of the main
//! control facade.

use super::{
    AgentId, AttachedTerminalClientStepPlan, ClientRole, ClientState, ClientViewRole, EventKind,
    MezError, PaneCaptureSource, PaneId, Result, RuntimeLifecycleState, RuntimeSessionService,
    RuntimeSideEffect, SenderIdentity, SplitDirection, TerminalClientLoopAction,
    TerminalClientLoopConfig, destination_target_checked_resolved,
    dispatch_control_request_for_client_with_agent_state, dispatch_control_request_with_captures,
    json_escape, layout_state_json, pane_id_from_runtime_agent_id, pane_target_checked_resolved,
    rendered_client_view_json, route_client_input_actions, runtime_json_bool_field,
    runtime_json_creation_command, runtime_json_input_bytes, runtime_json_optional_client_size,
    runtime_json_optional_size_field, runtime_json_optional_view_offset, runtime_json_rpc_error,
    runtime_json_size, runtime_json_start_directory, runtime_json_string_field,
    runtime_json_terminal_step_render_if_changed, runtime_mcp_retry_event_payload,
    runtime_mcp_retry_result_json, runtime_mutating_response_is_cacheable, runtime_pane_by_id,
    runtime_pane_readiness_state_name, runtime_split_direction, runtime_terminal_step_result_json,
    source_pane_target_checked_resolved, window_target_checked_resolved,
};
use crate::runtime::{MouseAction, PaneCloseLifecycleOrigin, RenderInvalidationReason};
use sha2::{Digest as _, Sha256};

/// Parses the bounded positive receipt identities accepted from one committed frame.
fn runtime_focus_label_presentation_ids(params: &str) -> Result<Vec<u64>> {
    let value: serde_json::Value = serde_json::from_str(params).map_err(|_| {
        MezError::invalid_args("terminal/presentation/acknowledge params are invalid JSON")
    })?;
    let ids = value
        .as_object()
        .and_then(|object| object.get("presentation_ids"))
        .and_then(serde_json::Value::as_array)
        .ok_or_else(|| {
            MezError::invalid_args(
                "terminal/presentation/acknowledge presentation_ids must be an array",
            )
        })?;
    if ids.is_empty() || ids.len() > 3 {
        return Err(MezError::invalid_args(
            "terminal/presentation/acknowledge presentation_ids must contain 1 through 3 entries",
        ));
    }
    ids.iter()
        .map(|value| {
            value.as_u64().filter(|value| *value > 0).ok_or_else(|| {
                MezError::invalid_args(
                    "terminal/presentation/acknowledge presentation_ids entries must be positive integers",
                )
            })
        })
        .collect()
}

impl RuntimeSessionService {
    /// Runs the dispatch runtime mutating request operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    pub(super) fn dispatch_runtime_mutating_request(
        &mut self,
        request: crate::control::JsonRpcRequest,
        caller_client_id: &mez_core::ids::ClientId,
    ) -> String {
        self.dispatch_runtime_mutating_request_with_fork(request, caller_client_id, None)
    }

    /// Uses the same idempotency lane for a worker-prepared fork as for a direct spawn.
    pub(super) fn dispatch_runtime_mutating_request_with_fork(
        &mut self,
        request: crate::control::JsonRpcRequest,
        caller_client_id: &mez_core::ids::ClientId,
        prepared: Option<(
            &super::RuntimeSubagentForkReadWork,
            Result<super::RuntimeSubagentForkSnapshot>,
        )>,
    ) -> String {
        if self.message_restore_pending() {
            return runtime_json_rpc_error(
                &request.id,
                crate::error::MezErrorKind::Conflict,
                "mutating control paused for layout restore",
            );
        }
        let params = request.params.clone().unwrap_or_else(|| "{}".to_string());
        let idempotency_key = match runtime_json_string_field(&params, "idempotency_key") {
            Some(value) => value,
            None => {
                return runtime_json_rpc_error(
                    &request.id,
                    crate::error::MezErrorKind::InvalidArgs,
                    "mutating control request requires idempotency_key",
                );
            }
        };
        let cache_key = format!("{caller_client_id}:{idempotency_key}");
        let cacheable_response = runtime_mutating_response_is_cacheable(&request.method);
        if cacheable_response {
            match self.control.idempotency_mut().cached_response(
                &cache_key,
                &request.method,
                &request.params,
            ) {
                Ok(Some(response)) => return response,
                Ok(None) => {}
                Err(error) => {
                    return runtime_json_rpc_error(&request.id, error.kind(), error.message());
                }
            }
        }

        let result = if let Some((read, snapshot)) = prepared {
            let focus_before = self.capture_zen_focus_snapshots();
            let result = snapshot.and_then(|snapshot| {
                self.dispatch_runtime_agent_spawn_with_fork_snapshot(
                    caller_client_id,
                    &params,
                    read,
                    snapshot,
                )
            });
            if result.is_ok() {
                self.reconcile_zen_focus_snapshots(focus_before);
            }
            result
        } else {
            self.dispatch_runtime_mutating_result(
                request.method.as_str(),
                caller_client_id,
                &params,
            )
        };
        let response = match result {
            Ok(result) => format!(
                r#"{{"jsonrpc":"2.0","id":{},"result":{result}}}"#,
                request.id
            ),
            Err(error) => runtime_json_rpc_error(&request.id, error.kind(), error.message()),
        };
        if cacheable_response {
            match self.reserve_terminal_layout_control_request(&cache_key, &request) {
                Ok(true) => return response,
                Ok(false) => {}
                Err(error) => {
                    return runtime_json_rpc_error(&request.id, error.kind(), error.message());
                }
            }
            self.control.idempotency_mut().remember_response(
                cache_key,
                request.method,
                request.params,
                response.clone(),
            );
        }
        response
    }

    /// Runs the dispatch runtime mutating result operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    pub(super) fn dispatch_runtime_mutating_result(
        &mut self,
        method: &str,
        primary_client_id: &mez_core::ids::ClientId,
        params: &str,
    ) -> Result<String> {
        let focus_before = self.capture_zen_focus_snapshots();
        let result = match method {
            "window/create" => self.dispatch_runtime_window_create(primary_client_id, params),
            "window/layout" => self.dispatch_runtime_window_layout(primary_client_id, params),
            "window/rebalance" => self.dispatch_runtime_window_rebalance(primary_client_id, params),
            "pane/create" => self.dispatch_runtime_pane_create(primary_client_id, params),
            "pane/resize" => self.dispatch_runtime_pane_resize(primary_client_id, params),
            "pane/swap" => self.dispatch_runtime_pane_swap(primary_client_id, params),
            "pane/break" => self.dispatch_runtime_pane_break(primary_client_id, params),
            "pane/join" | "pane/move" => self.dispatch_runtime_pane_join(primary_client_id, params),
            "pane/close" => self.dispatch_runtime_pane_close(primary_client_id, params),
            "pane/zoom" => self.dispatch_runtime_pane_zoom(primary_client_id, params),
            "pane/attention" => self.dispatch_runtime_pane_attention(params),
            "pane/status" => self.dispatch_runtime_pane_status(primary_client_id, params),
            "pane/notice" => self.dispatch_runtime_pane_notice(params),
            "buffer/create" => self.dispatch_runtime_buffer_create(params),
            "buffer/delete" => self.dispatch_runtime_buffer_delete(params),
            "client/detach" => self.dispatch_runtime_client_detach(primary_client_id, params),
            "client/set_layout_owner" => {
                self.dispatch_runtime_layout_owner_transfer(primary_client_id, params)
            }
            "window/close" => self.dispatch_runtime_window_close(primary_client_id, params),
            "session/kill" => self.dispatch_runtime_session_kill(primary_client_id, params),
            "terminal/resize" => self.dispatch_runtime_observer_resize(primary_client_id, params),
            "terminal/step" => self.dispatch_runtime_terminal_step(primary_client_id, params),
            "terminal/presentation/acknowledge" => {
                self.dispatch_runtime_terminal_presentation_acknowledge(primary_client_id, params)
            }
            "terminal/command" => self.dispatch_runtime_terminal_command(primary_client_id, params),
            "agent/shell/command" => {
                self.dispatch_runtime_agent_shell_command(primary_client_id, params)
            }
            "agent/spawn" => self.dispatch_runtime_agent_spawn(primary_client_id, params),
            "project/trust/decide" | "project/trust/revoke" => {
                self.dispatch_runtime_project_trust_mutation(method, primary_client_id, params)
            }
            "mcp/retry" => self.dispatch_runtime_mcp_retry(params),
            _ => Err(MezError::invalid_state(
                "runtime control method was filtered incorrectly",
            )),
        };
        if result.is_ok() {
            self.reconcile_zen_focus_snapshots(focus_before);
        }
        result
    }

    /// Arms focus labels painted into a frame after its client commits locally.
    pub(super) fn dispatch_runtime_terminal_presentation_acknowledge(
        &mut self,
        caller_client_id: &mez_core::ids::ClientId,
        params: &str,
    ) -> Result<String> {
        let presentation_ids = runtime_focus_label_presentation_ids(params)?;
        let acknowledged = self.acknowledge_zen_focus_label_presentations(
            caller_client_id,
            &presentation_ids,
            crate::runtime::current_unix_millis(),
        );
        Ok(format!(r#"{{"acknowledged":{acknowledged}}}"#))
    }

    /// Updates only the authenticated observer's retained terminal geometry.
    pub(super) fn dispatch_runtime_observer_resize(
        &mut self,
        observer_client_id: &mez_core::ids::ClientId,
        params: &str,
    ) -> Result<String> {
        self.require_live()?;
        let size = runtime_json_optional_client_size(params)?
            .ok_or_else(|| MezError::invalid_args("terminal/resize requires client_size"))?;
        self.session
            .resize_observer_terminal(observer_client_id, size)?;
        self.presentation
            .defer_render_effects([RuntimeSideEffect::RenderClient {
                client_id: observer_client_id.clone(),
                reason: RenderInvalidationReason::Resize,
            }]);
        Ok(format!(
            r#"{{"resized":true,"client_size":{{"columns":{},"rows":{}}}}}"#,
            size.columns, size.rows
        ))
    }

    /// Detaches one exact client through runtime lifecycle and presentation owners.
    pub(super) fn dispatch_runtime_client_detach(
        &mut self,
        primary_client_id: &mez_core::ids::ClientId,
        params: &str,
    ) -> Result<String> {
        self.require_live()?;
        self.session.require_primary(primary_client_id)?;
        let target = runtime_json_string_field(params, "client_id")
            .unwrap_or_else(|| primary_client_id.to_string());
        let target_client = self
            .session
            .clients()
            .iter()
            .find(|client| client.id.as_str() == target)
            .cloned()
            .ok_or_else(|| {
                MezError::new(crate::error::MezErrorKind::NotFound, "client not found")
            })?;
        if target_client.role == ClientRole::Primary {
            let terminal_size = target_client
                .terminal
                .as_ref()
                .map(|terminal| mez_mux::layout::Size::new(terminal.columns, terminal.rows))
                .transpose()?
                .unwrap_or(self.session.authoritative_size);
            self.detach_primary(&target_client.id, terminal_size)?;
        } else if target_client.id == *primary_client_id {
            self.session.detach_client_self(primary_client_id)?;
            self.presentation.remove_client_state(primary_client_id);
            self.control
                .remove_unix_event_bindings_for_client(primary_client_id);
        } else {
            self.session
                .detach_client_target(primary_client_id, target_client.id.as_str())?;
            self.presentation.remove_client_state(&target_client.id);
            self.control
                .remove_unix_event_bindings_for_client(&target_client.id);
        }
        let protected_clients = self.presentation.pending_client_references();
        self.session
            .prune_detached_client_summaries(&protected_clients);
        Ok(format!(
            r#"{{"detached":true,"client_id":"{}"}}"#,
            json_escape(target_client.id.as_str())
        ))
    }

    /// Transfers canonical layout ownership and synchronizes resulting pane geometry.
    pub(super) fn dispatch_runtime_layout_owner_transfer(
        &mut self,
        primary_client_id: &mez_core::ids::ClientId,
        params: &str,
    ) -> Result<String> {
        self.require_live()?;
        let target = runtime_json_string_field(params, "client_id")
            .ok_or_else(|| MezError::invalid_args("client/set_layout_owner requires client_id"))?;
        let transition = self
            .session
            .select_layout_owner_transition(Some(primary_client_id), &target)?;
        let updates = self.sync_pane_resize_effects(&transition.resize_effects)?;
        self.presentation.clear_mouse_resize_drag_state();
        self.reflow_primary_record_browser_overlay();
        Ok(format!(
            r#"{{"layout_owner_client_id":"{}","layout_revision":{},"resized_panes":{}}}"#,
            json_escape(transition.client_id.as_str()),
            self.session.layout_revision(),
            updates.len()
        ))
    }

    /// Runs the dispatch runtime mcp retry operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    pub(super) fn dispatch_runtime_mcp_retry(&mut self, params: &str) -> Result<String> {
        let server_id = runtime_json_string_field(params, "server_id")
            .or_else(|| runtime_json_string_field(params, "id"))
            .ok_or_else(|| MezError::invalid_args("mcp/retry requires server_id"))?;
        let report = self.retry_runtime_mcp_server(&server_id)?;
        self.append_lifecycle_event(
            EventKind::McpServerChanged,
            runtime_mcp_retry_event_payload("control:mcp/retry", &report),
        )?;
        Ok(runtime_mcp_retry_result_json(&report))
    }

    /// Runs the dispatch runtime window create operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    pub(super) fn dispatch_runtime_window_create(
        &mut self,
        primary_client_id: &mez_core::ids::ClientId,
        params: &str,
    ) -> Result<String> {
        let name = runtime_json_string_field(params, "name").unwrap_or_else(|| "shell".to_string());
        let select = runtime_json_bool_field(params, "select").unwrap_or(true);
        let command = runtime_json_creation_command(params)?;
        let start_directory = runtime_json_start_directory(params)?;
        let started = self.create_window_with_pane_process_with_options(
            primary_client_id,
            name,
            select,
            command.as_deref(),
            start_directory.as_deref(),
            None,
        )?;
        self.runtime_started_pane_result_json(&started, true)
    }

    /// Selects a layout policy for a target window and synchronizes live PTYs.
    pub(super) fn dispatch_runtime_window_layout(
        &mut self,
        primary_client_id: &mez_core::ids::ClientId,
        params: &str,
    ) -> Result<String> {
        let target = window_target_checked_resolved(&self.session, params)?;
        let layout = runtime_json_string_field(params, "layout")
            .ok_or_else(|| MezError::invalid_args("window/layout requires layout"))?;
        let (policy, effects) = self.session.select_window_layout_transition(
            primary_client_id,
            target.as_deref(),
            &layout,
        )?;
        self.sync_pane_resize_effects(&effects)?;
        let window = target
            .as_deref()
            .and_then(|id| {
                self.session
                    .windows()
                    .iter()
                    .find(|window| window.id.as_str() == id)
            })
            .or_else(|| self.session.active_window())
            .ok_or_else(|| MezError::invalid_state("session has no active window"))?;
        Ok(format!(
            r#"{{"window_id":"{}","layout":"{}","state":{}}}"#,
            json_escape(window.id.as_str()),
            policy.name(),
            layout_state_json(window)
        ))
    }

    /// Reapplies a target window's selected layout and synchronizes live PTYs.
    pub(super) fn dispatch_runtime_window_rebalance(
        &mut self,
        primary_client_id: &mez_core::ids::ClientId,
        params: &str,
    ) -> Result<String> {
        let target = window_target_checked_resolved(&self.session, params)?;
        let (policy, effects) = self
            .session
            .rebalance_target_window_transition(primary_client_id, target.as_deref())?;
        self.sync_pane_resize_effects(&effects)?;
        let window = target
            .as_deref()
            .and_then(|id| {
                self.session
                    .windows()
                    .iter()
                    .find(|window| window.id.as_str() == id)
            })
            .or_else(|| self.session.active_window())
            .ok_or_else(|| MezError::invalid_state("session has no active window"))?;
        Ok(format!(
            r#"{{"window_id":"{}","layout":"{}","state":{}}}"#,
            json_escape(window.id.as_str()),
            policy.name(),
            layout_state_json(window)
        ))
    }

    /// Runs the dispatch runtime pane create operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    pub(super) fn dispatch_runtime_pane_create(
        &mut self,
        primary_client_id: &mez_core::ids::ClientId,
        params: &str,
    ) -> Result<String> {
        if let Some(target) = pane_target_checked_resolved(&self.session, params)? {
            self.session.select_pane(primary_client_id, &target)?;
            self.acknowledge_focused_pane_completion();
        }
        let split =
            runtime_json_string_field(params, "split").unwrap_or_else(|| "vertical".to_string());
        let select = runtime_json_bool_field(params, "select").unwrap_or(true);
        let command = runtime_json_creation_command(params)?;
        let start_directory = runtime_json_start_directory(params)?;
        let requested_size = runtime_json_optional_size_field(params, "size")?;
        if split == "window" {
            let started = self.create_window_with_pane_process_with_options(
                primary_client_id,
                "shell",
                select,
                command.as_deref(),
                start_directory.as_deref(),
                requested_size,
            )?;
            return self.runtime_started_pane_result_json(&started, false);
        }
        let direction = runtime_split_direction(&split)?;
        let started = self.split_pane_with_process_with_options(
            primary_client_id,
            direction,
            select,
            command.as_deref(),
            start_directory.as_deref(),
            requested_size,
        )?;
        self.runtime_started_pane_result_json(&started, false)
    }

    /// Runs the dispatch runtime pane resize operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    pub(super) fn dispatch_runtime_pane_resize(
        &mut self,
        primary_client_id: &mez_core::ids::ClientId,
        params: &str,
    ) -> Result<String> {
        let target = pane_target_checked_resolved(&self.session, params)?;
        let spec = runtime_json_size(params)?;
        let update = self.resize_pane_pty_with_spec(primary_client_id, target.as_deref(), spec)?;
        self.runtime_pane_resize_result_json(&update)
    }

    /// Runs the dispatch runtime pane swap operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    pub(super) fn dispatch_runtime_pane_swap(
        &mut self,
        primary_client_id: &mez_core::ids::ClientId,
        params: &str,
    ) -> Result<String> {
        let source = source_pane_target_checked_resolved(&self.session, params)?;
        let destination = destination_target_checked_resolved(&self.session, params)?
            .ok_or_else(|| MezError::invalid_args("pane/swap requires destination"))?;
        let updates =
            self.swap_panes_and_sync_pty_sizes(primary_client_id, source.as_deref(), &destination)?;
        let layout = self.runtime_active_layout_state_json()?;
        Ok(format!(
            r#"{{"layout":{layout},"synced_panes":{}}}"#,
            updates.len()
        ))
    }

    /// Runs the dispatch runtime pane break operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    pub(super) fn dispatch_runtime_pane_break(
        &mut self,
        primary_client_id: &mez_core::ids::ClientId,
        params: &str,
    ) -> Result<String> {
        let target = pane_target_checked_resolved(&self.session, params)?;
        let name = runtime_json_string_field(params, "name");
        let (window_id, updates) =
            self.break_pane_and_sync_pty_sizes(primary_client_id, target.as_deref(), name, true)?;
        let window = self
            .session
            .windows()
            .iter()
            .find(|window| window.id.as_str() == window_id.as_str())
            .ok_or_else(|| {
                MezError::new(
                    crate::error::MezErrorKind::NotFound,
                    "created window not found",
                )
            })?;
        let pane = window.active_pane();
        Ok(format!(
            r#"{{"window":{},"pane":{},"synced_panes":{}}}"#,
            self.runtime_window_state_json(window),
            self.runtime_control_pane_state_json(window, pane),
            updates.len()
        ))
    }

    /// Runs the dispatch runtime pane join operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    pub(super) fn dispatch_runtime_pane_join(
        &mut self,
        primary_client_id: &mez_core::ids::ClientId,
        params: &str,
    ) -> Result<String> {
        let source = source_pane_target_checked_resolved(&self.session, params)?;
        let destination = destination_target_checked_resolved(&self.session, params)?
            .ok_or_else(|| MezError::invalid_args("pane/join requires destination"))?;
        let direction = runtime_json_string_field(params, "position")
            .as_deref()
            .map(runtime_split_direction)
            .transpose()?
            .unwrap_or(SplitDirection::Vertical);
        let (pane_id, updates) = self.join_pane_and_sync_pty_sizes(
            primary_client_id,
            source.as_deref(),
            &destination,
            direction,
            true,
        )?;
        let (window, pane) = runtime_pane_by_id(&self.session, pane_id.as_str())?;
        Ok(format!(
            r#"{{"pane":{},"layout":{},"synced_panes":{}}}"#,
            self.runtime_control_pane_state_json(window, pane),
            layout_state_json(window),
            updates.len()
        ))
    }

    /// Runs the dispatch runtime pane close operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    pub(crate) fn dispatch_runtime_pane_close(
        &mut self,
        primary_client_id: &mez_core::ids::ClientId,
        params: &str,
    ) -> Result<String> {
        self.require_live()?;
        self.dispatch_runtime_pane_close_at_admission(
            primary_client_id,
            params,
            PaneCloseLifecycleOrigin::Ordinary,
        )
    }

    /// The caller has qualified the exact close, not a new executable observer.
    /// This keeps the same live and attached-primary checks as ordinary close.
    pub(in crate::runtime) fn dispatch_runtime_pane_close_for_budget_action(
        &mut self,
        primary_client_id: &mez_core::ids::ClientId,
        params: &str,
    ) -> Result<String> {
        self.require_live()?;
        self.dispatch_runtime_pane_close_at_admission(
            primary_client_id,
            params,
            PaneCloseLifecycleOrigin::ClaimedBudgetClose,
        )
    }

    /// Closes an exactly authorized client pane while owned cleanup settles.
    ///
    /// Internal descendant and pending-close settlement already proved the exact
    /// pane and conversation it owns. They still need the attached-primary
    /// authorization below, but they must not fail because the lifecycle stopped
    /// accepting new work; public close dispatch keeps strict live admission.
    pub(in crate::runtime) fn dispatch_runtime_pane_close_for_settlement_with_origin(
        &mut self,
        primary_client_id: &mez_core::ids::ClientId,
        params: &str,
        origin: PaneCloseLifecycleOrigin,
    ) -> Result<String> {
        self.require_pane_settlement_admissible()?;
        self.dispatch_runtime_pane_close_at_admission(primary_client_id, params, origin)
    }

    /// Runs the shared authorized close after its caller chose admission.
    fn dispatch_runtime_pane_close_at_admission(
        &mut self,
        primary_client_id: &mez_core::ids::ClientId,
        params: &str,
        origin: PaneCloseLifecycleOrigin,
    ) -> Result<String> {
        if !self.session.is_attached_primary(primary_client_id) {
            return Err(MezError::forbidden(
                "operation requires an attached primary client",
            ));
        }
        self.close_runtime_pane_with_owner(Some(primary_client_id), params, origin)
    }

    /// Closes an exact pane for internally proven session-owned cleanup.
    /// External dispatch retains its attached-primary authorization; callers
    /// here must validate the exact live delegation before invoking this path.
    pub(crate) fn close_runtime_owned_subagent_pane(&mut self, pane_id: &str) -> Result<String> {
        self.require_live()?;
        self.close_runtime_owned_subagent_pane_at_admission(
            pane_id,
            PaneCloseLifecycleOrigin::Ordinary,
        )
    }

    /// Closes an internally proven session-owned pane while cleanup settles.
    ///
    /// Callers must still validate the exact live delegation before invoking
    /// this path; only the lifecycle gate differs from the public route.
    pub(in crate::runtime) fn close_runtime_owned_subagent_pane_for_pane_settlement(
        &mut self,
        pane_id: &str,
        origin: PaneCloseLifecycleOrigin,
    ) -> Result<String> {
        self.require_pane_settlement_admissible()?;
        self.close_runtime_owned_subagent_pane_at_admission(pane_id, origin)
    }

    /// Runs the shared session-owned close after its caller chose admission.
    fn close_runtime_owned_subagent_pane_at_admission(
        &mut self,
        pane_id: &str,
        origin: PaneCloseLifecycleOrigin,
    ) -> Result<String> {
        let params = format!(r#"{{"pane_id":"{}","force":true}}"#, json_escape(pane_id));
        self.close_runtime_pane_with_owner(None, &params, origin)
    }

    /// Commits common pane shutdown, process retirement, and presentation
    /// effects using either the authorized client or the internal session owner.
    fn close_runtime_pane_with_owner(
        &mut self,
        primary_client_id: Option<&mez_core::ids::ClientId>,
        params: &str,
        origin: PaneCloseLifecycleOrigin,
    ) -> Result<String> {
        let target = pane_target_checked_resolved(&self.session, params)?
            .ok_or_else(|| MezError::invalid_args("pane/close requires a target"))?;
        let force = runtime_json_bool_field(params, "force").unwrap_or(false);
        let focus_before = self.capture_zen_focus_snapshots();
        let descriptor = self
            .find_pane_descriptor(target.as_str())
            .ok_or_else(|| MezError::new(crate::error::MezErrorKind::NotFound, "pane not found"))?;
        let render_effects = self.render_effects_for_clients_projecting_windows(
            &[descriptor.window_id.to_string()],
            RenderInvalidationReason::Layout,
        );
        let (_, pane) = runtime_pane_by_id(&self.session, descriptor.pane_id.as_str())?;
        if !force && pane.live {
            return Err(MezError::forbidden(
                "killing a live pane requires an explicit force flag",
            ));
        }
        let admitted = force || !pane.live;
        // Rejected live/non-force requests must not become required completion
        // failures. Default targets retain their existing behavior: this pin
        // covers only an already resolved explicit target, not active fallback.
        let observe_original = admitted;
        let mut observations = observe_original.then(|| {
            self.begin_completion_scopes_for_panes(
                &[descriptor.pane_id.as_str()].into_iter().collect(),
                crate::runtime::agent::CompletionScope::PaneRemoval,
            )
        });
        if let Some(observations) = observations.as_mut() {
            self.observe_pane_close_publication(observations);
        }
        let editor_owned = self.external_editor_session_is_active(descriptor.pane_id.as_str());
        let adapter_owned_at_entry =
            self.pane_process_is_adapter_owned(descriptor.pane_id.as_str());
        let original_conversation = self
            .agent_shell_store()
            .get(descriptor.pane_id.as_str())
            .map(|shell| shell.session_id.clone());
        let mut removed_target = false;
        let result = (|| {
            #[cfg(test)]
            if observe_original
                && let Some(error) = self.take_pane_retention_fault_for_tests("pane_close")
            {
                return Err(error);
            }
            if admitted {
                self.fail_agent_turns_for_close(
                    &[descriptor.pane_id.to_string()],
                    "pane closed",
                    origin,
                )?;
            }
            let release_binding_unchanged = original_conversation.as_deref().is_some_and(|id| {
                self.agent_shell_store()
                    .get(descriptor.pane_id.as_str())
                    .is_some_and(|shell| shell.session_id == id)
            });
            let transition = if let Some(primary_client_id) = primary_client_id {
                self.session.kill_pane_with_effects(
                    primary_client_id,
                    Some(target.as_str()),
                    force,
                )?
            } else {
                self.session
                    .kill_pane_session_owned(Some(target.as_str()), force)?
            };
            let terminated = if let Some(pane) = transition.pane {
                let pane_id = pane.id.to_string();
                // Membership is already committed, even if later process teardown
                // fails. Repair presentation without replaying the close effects.
                self.refresh_subagent_window_names_after_pane_removal()?;
                let pipe_settled = match self.stop_active_pane_pipe(pane.id.as_str()) {
                    // Command stop drops the sender, not a worker join receipt.
                    Ok(pipe) => pipe.mode == "file" && pipe.failure.is_none(),
                    Err(error) => error.kind() == crate::error::MezErrorKind::NotFound,
                };
                // Adapter termination is only queued here; this close does not
                // carry a receipt proving the process has retired.
                let adapter_owned = self.pane_process_is_adapter_owned(&pane_id);
                let editor_active = self.external_editor_session_is_active(&pane_id);
                if let Some(observations) = observations.as_mut() {
                    self.observe_pane_close_publication(observations);
                }
                let terminated = usize::from(self.terminate_runtime_pane_process(&pane_id, force)?);
                self.cleanup_removed_pane_runtime_state_with_origin(&pane_id, origin)?;
                removed_target = pane_id == descriptor.pane_id.as_str()
                    && release_binding_unchanged
                    && pipe_settled
                    && !editor_owned
                    && !editor_active
                    && !adapter_owned_at_entry
                    && !adapter_owned;
                terminated
            } else {
                0
            };
            self.sync_pane_resize_effects_with_lifecycle_origin(&transition.effects, origin)?;
            self.presentation.defer_render_effects(render_effects);
            self.session
                .set_lifecycle_state(RuntimeLifecycleState::from_session_state(
                    self.session.state,
                ));
            self.append_pane_close_event_with_lifecycle_origin(
                descriptor.pane_id.as_str(),
                descriptor.window_id.as_str(),
                terminated,
                self.session.windows().is_empty(),
                origin,
            )?;
            self.reconcile_zen_focus_snapshots(focus_before);
            Ok(format!(
                r#"{{"closed":true,"terminated_panes":{},"session_empty":{}}}"#,
                terminated,
                self.session.windows().is_empty()
            ))
        })();
        match observations {
            Some(observations) => self.end_completion_scopes_after_pane_close(
                observations,
                descriptor.pane_id.as_str(),
                original_conversation.as_deref().filter(|_| removed_target),
                result,
            ),
            None => result,
        }
    }

    /// Runs the dispatch runtime window close operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    pub(super) fn dispatch_runtime_window_close(
        &mut self,
        primary_client_id: &mez_core::ids::ClientId,
        params: &str,
    ) -> Result<String> {
        self.require_live()?;
        if !self.session.is_attached_primary(primary_client_id) {
            return Err(MezError::forbidden(
                "operation requires an attached primary client",
            ));
        }
        let force = runtime_json_bool_field(params, "force").unwrap_or(false);
        let target = window_target_checked_resolved(&self.session, params)?;
        let window = if let Some(target) = target.as_deref() {
            self.session
                .windows()
                .iter()
                .find(|window| window.id.as_str() == target)
                .ok_or_else(|| {
                    MezError::new(crate::error::MezErrorKind::NotFound, "window not found")
                })?
        } else {
            self.session
                .active_window()
                .ok_or_else(|| MezError::invalid_state("session has no active window"))?
        };
        let panes_have_live_process = window.panes().iter().any(|pane| pane.live);
        let pane_ids = window
            .panes()
            .iter()
            .map(|pane| pane.id.to_string())
            .collect::<Vec<_>>();
        if force || !panes_have_live_process {
            self.fail_agent_turns_for_pane_shutdown(&pane_ids, "window closed")?;
        }
        let transition =
            self.session
                .kill_window_transition(primary_client_id, target.as_deref(), force)?;
        let pane_ids = transition
            .window
            .panes()
            .iter()
            .map(|pane| pane.id.to_string())
            .collect::<Vec<_>>();
        let pane_id_refs = pane_ids.iter().map(String::as_str).collect::<Vec<_>>();
        self.stop_active_pane_pipes_for(pane_id_refs.as_slice());
        let terminated = self.terminate_runtime_pane_processes(pane_id_refs, force)?;
        for pane_id in &pane_ids {
            self.cleanup_removed_pane_runtime_state(pane_id)?;
        }
        self.sync_pane_resize_effects(&transition.effects)?;
        self.session
            .set_lifecycle_state(RuntimeLifecycleState::from_session_state(
                self.session.state,
            ));
        self.append_window_close_event(
            transition.window.id.as_str(),
            terminated,
            self.session.windows().is_empty(),
        )?;
        Ok(format!(
            r#"{{"closed":true,"terminated_panes":{},"session_empty":{}}}"#,
            terminated,
            self.session.windows().is_empty()
        ))
    }

    /// Runs the dispatch runtime session kill operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    pub(super) fn dispatch_runtime_session_kill(
        &mut self,
        primary_client_id: &mez_core::ids::ClientId,
        params: &str,
    ) -> Result<String> {
        let force = runtime_json_bool_field(params, "force").unwrap_or(false);
        self.kill_session(primary_client_id, force)?;
        Ok(format!(
            r#"{{"killed":true,"session_id":"{}"}}"#,
            json_escape(self.session.id.as_str())
        ))
    }

    /// Runs the dispatch runtime terminal step operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    pub(in crate::runtime) fn dispatch_runtime_terminal_step(
        &mut self,
        primary_client_id: &mez_core::ids::ClientId,
        params: &str,
    ) -> Result<String> {
        self.require_live()?;
        if !self.session.is_attached_primary(primary_client_id) {
            return Err(MezError::forbidden(
                "operation requires an attached primary client",
            ));
        }
        let input = runtime_json_input_bytes(params)?;
        let render = runtime_json_bool_field(params, "render").unwrap_or(true);
        let render_if_changed = runtime_json_terminal_step_render_if_changed(params)?;
        let client_size =
            runtime_json_optional_client_size(params)?.unwrap_or(self.session.authoritative_size);
        if client_size != self.session.authoritative_size {
            self.resize_attached_primary_terminal(primary_client_id, client_size)?;
        }
        self.presentation.activate_client_state(primary_client_id);
        self.session.activate_client_navigation(primary_client_id)?;
        let terminal_config =
            self.terminal_client_loop_config(TerminalClientLoopConfig::default())?;
        let editor_actions = if input.is_empty() {
            None
        } else {
            let pane_id = self.active_pane_id()?;
            self.external_editor_session_is_active(&pane_id).then(|| {
                if self.external_editor_session_owned_by(&pane_id, primary_client_id) {
                    vec![TerminalClientLoopAction::ForwardToPane(input.clone())]
                } else {
                    Vec::new()
                }
            })
        };
        let prompt_active = if input.is_empty() {
            false
        } else {
            self.render_client_view_with_resolved_config(
                ClientViewRole::Primary,
                client_size,
                &terminal_config,
            )?
            .is_some_and(|view| view.primary_prompt_active)
        };
        let actions = if let Some(actions) = editor_actions {
            actions
        } else if prompt_active {
            vec![TerminalClientLoopAction::ForwardToPane(input.clone())]
        } else {
            route_client_input_actions(&input, &terminal_config)?
        };
        let step = AttachedTerminalClientStepPlan {
            actions,
            output_lines: Vec::new(),
            output_line_style_spans: Vec::new(),
            input_hangup: false,
            output_hangup: false,
            error_roles: Vec::new(),
        };
        let application = self.apply_attached_terminal_step_plan(primary_client_id, &step)?;
        let render_reason = self.attached_terminal_step_render_reason(&application, &step);
        let defer_divider_inline_view = step.actions.iter().any(|action| {
            matches!(
                action,
                TerminalClientLoopAction::HandleMouse(
                    MouseAction::ResizePane { .. } | MouseAction::FinishResizePane
                )
            )
        }) && (self.presentation.mouse_resize_drag_active()
            || self.presentation.pending_divider_layout_commit_active());
        let (view, presentation_ids) = if !defer_divider_inline_view
            && (render
                || (render_if_changed
                    && (application.view_refresh_required || application.full_redraw_required)))
        {
            self.render_client_view_for_client_with_resolved_config_and_receipts(
                primary_client_id,
                ClientViewRole::Primary,
                client_size,
                &terminal_config,
            )?
        } else {
            (None, Vec::new())
        };
        if view.is_none()
            && let Some(reason) = render_reason
        {
            let effects = if reason == RenderInvalidationReason::ResizeDrag {
                vec![RuntimeSideEffect::RenderClient {
                    client_id: primary_client_id.clone(),
                    reason,
                }]
            } else {
                self.render_effects_for_primary_projection(primary_client_id, reason)
            };
            self.presentation.defer_render_effects(effects);
        }
        let iroh_status_slot = view
            .as_ref()
            .and_then(|view| self.terminal_iroh_status_slot(view, &terminal_config));
        let event_cutoff = view.as_ref().map(|_| {
            self.event_log()
                .map(|event_log| event_log.latest_event_id())
                .unwrap_or(0)
        });
        let session_terminated = matches!(
            self.lifecycle_state(),
            RuntimeLifecycleState::Killed | RuntimeLifecycleState::Failed
        );
        let client_detached = !self.session.is_attached_primary(primary_client_id);
        Ok(runtime_terminal_step_result_json(
            input.len(),
            &application,
            view.as_ref(),
            &presentation_ids,
            iroh_status_slot.as_ref(),
            event_cutoff,
            client_detached,
            session_terminated,
        ))
    }

    /// Runs the dispatch runtime terminal view operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    pub(super) fn dispatch_runtime_terminal_view(
        &mut self,
        caller_client_id: &mez_core::ids::ClientId,
        params: Option<&str>,
    ) -> Result<String> {
        let client = self
            .session
            .clients()
            .iter()
            .find(|client| client.id == *caller_client_id)
            .ok_or_else(|| MezError::forbidden("unknown control client"))?;
        if client.state != ClientState::Attached {
            return Err(MezError::forbidden("control client is not attached"));
        }
        let role = match client.role {
            ClientRole::Primary => ClientViewRole::Primary,
            ClientRole::Observer => ClientViewRole::Observer,
            ClientRole::Agent | ClientRole::Automation => {
                return Err(MezError::forbidden(
                    "client role is not authorized for terminal view",
                ));
            }
        };
        let client_size = match params {
            Some(params) => runtime_json_optional_client_size(params)?
                .unwrap_or(self.session.authoritative_size),
            None => self.session.authoritative_size,
        };
        let terminal_config =
            self.terminal_client_loop_config(TerminalClientLoopConfig::default())?;
        let (mut view, presentation_ids) = self
            .render_client_view_for_client_with_resolved_config_and_receipts(
                caller_client_id,
                role,
                client_size,
                &terminal_config,
            )?;
        if let (Some(params), Some(view)) = (params, view.as_mut())
            && let Some((row, column)) = runtime_json_optional_view_offset(params)?
        {
            mez_mux::presentation::apply_client_view_offset(view, row, column);
        }
        let iroh_status_slot = view
            .as_ref()
            .and_then(|view| self.terminal_iroh_status_slot(view, &terminal_config));
        let view_json = view
            .as_ref()
            .map(|view| rendered_client_view_json(view, iroh_status_slot.as_ref()))
            .unwrap_or_else(|| "null".to_string());
        let prior_identity = params
            .and_then(|params| serde_json::from_str::<serde_json::Value>(params).ok())
            .and_then(|params| params.get("if_view_identity").cloned())
            .map(|identity| {
                identity
                    .as_str()
                    .filter(|value| {
                        value.len() == 64
                            && value
                                .bytes()
                                .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
                    })
                    .map(str::to_string)
                    .ok_or_else(|| {
                        MezError::invalid_args(
                            "terminal/view if_view_identity must be a lowercase SHA-256 digest",
                        )
                    })
            })
            .transpose()?;
        let receipts = presentation_ids
            .iter()
            .map(u64::to_string)
            .collect::<Vec<_>>()
            .join(",");
        let identity: String = Sha256::digest(
            format!(
                "{}\n{view_json}\n{receipts}\n{}",
                caller_client_id.as_str(),
                terminal_config.render_rate_limit_fps
            )
            .as_bytes(),
        )
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
        let event_cutoff = self
            .event_log()
            .map(|event_log| event_log.latest_event_id())
            .unwrap_or(0);
        if view.is_some() && prior_identity.as_deref() == Some(identity.as_str()) {
            return Ok(format!(
                r#"{{"not_modified":true,"view_identity":"{identity}","event_cutoff":{event_cutoff},"render_rate_limit_fps":{}}}"#,
                terminal_config.render_rate_limit_fps,
            ));
        }
        Ok(format!(
            r#"{{"view":{view_json},"presentation_ids":[{receipts}],"view_identity":"{identity}","event_cutoff":{event_cutoff},"render_rate_limit_fps":{}}}"#,
            terminal_config.render_rate_limit_fps,
        ))
    }

    /// Dispatches runtime-owned agent shell visibility changes.
    ///
    /// The shared control layer mutates persisted agent shell state. The live
    /// runtime layers pane-local side effects on top of that state change so
    /// showing agent mode enters the scoped child shell and hiding agent mode
    /// leaves it when no turn still needs it.
    pub(super) fn dispatch_runtime_agent_shell_visibility_request(
        &mut self,
        body: &str,
        request: &crate::control::JsonRpcRequest,
        caller_client_id: &mez_core::ids::ClientId,
    ) -> String {
        let pane_id = match self.runtime_agent_shell_visibility_target_pane_id(request) {
            Ok(pane_id) => pane_id,
            Err(error) => {
                return runtime_json_rpc_error(&request.id, error.kind(), error.message());
            }
        };
        let (agent_shell_store, agent_turn_ledger) = self.agent.control_turn_state();
        let response = dispatch_control_request_for_client_with_agent_state(
            body,
            &mut self.session,
            caller_client_id,
            None,
            agent_shell_store,
            agent_turn_ledger,
        );
        if response.contains(r#""error""#) {
            return response;
        }
        let side_effect = if request.method == "agent/shell/show" {
            self.enter_agent_mode_for_pane(&pane_id).map(|_| ())
        } else {
            self.request_agent_shell_exit_for_pane(&pane_id).map(|_| ())
        }
        .and_then(|()| self.sync_tracked_pty_sizes().map(|_| ()));
        match side_effect {
            Ok(()) => response,
            Err(error) => runtime_json_rpc_error(&request.id, error.kind(), error.message()),
        }
    }

    /// Resolves the pane affected by an `agent/shell/show` or
    /// `agent/shell/hide` request before live side effects are applied.
    fn runtime_agent_shell_visibility_target_pane_id(
        &self,
        request: &crate::control::JsonRpcRequest,
    ) -> Result<String> {
        let params = request.params.as_deref().ok_or_else(|| {
            MezError::invalid_args(format!("{} requires a params object", request.method))
        })?;
        pane_target_checked_resolved(&self.session, params)?
            .map(Ok)
            .unwrap_or_else(|| self.active_pane_id())
    }

    /// Runs the dispatch runtime terminal command operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    pub(super) fn dispatch_runtime_terminal_command(
        &mut self,
        primary_client_id: &mez_core::ids::ClientId,
        params: &str,
    ) -> Result<String> {
        let input = runtime_json_string_field(params, "input")
            .ok_or_else(|| MezError::invalid_args("terminal/command requires input"))?;
        self.execute_terminal_command(primary_client_id, &input)
    }

    /// Sets or clears the completion-attention indicator for one pane.
    ///
    /// An omitted target resolves to the active pane. The pane must exist, and
    /// `attention` must be an explicit boolean so hook integrations cannot
    /// accidentally toggle presentation state with a malformed request.
    pub(super) fn dispatch_runtime_pane_attention(&mut self, params: &str) -> Result<String> {
        let attention = runtime_json_bool_field(params, "attention").ok_or_else(|| {
            MezError::invalid_args("pane/attention requires attention to be a boolean")
        })?;
        let pane_id = pane_target_checked_resolved(&self.session, params)?
            .map(Ok)
            .unwrap_or_else(|| self.active_pane_id())?;
        runtime_pane_by_id(&self.session, &pane_id)?;
        if attention {
            self.presentation
                .register_completion_attention(&pane_id, None);
        } else {
            self.presentation.acknowledge_completion_attention(&pane_id);
        }
        Ok(format!(
            r#"{{"pane_id":"{}","attention":{attention}}}"#,
            json_escape(&pane_id)
        ))
    }

    /// Explicitly sets pane zoom and synchronizes the affected live PTYs.
    pub(super) fn dispatch_runtime_pane_zoom(
        &mut self,
        primary_client_id: &mez_core::ids::ClientId,
        params: &str,
    ) -> Result<String> {
        let zoomed = runtime_json_bool_field(params, "zoomed")
            .ok_or_else(|| MezError::invalid_args("pane/zoom requires zoomed to be a boolean"))?;
        let target = pane_target_checked_resolved(&self.session, params)?;
        let (pane_id, zoomed, effects) =
            self.session
                .set_pane_zoom_transition(primary_client_id, target.as_deref(), zoomed)?;
        self.sync_pane_resize_effects(&effects)?;
        let (window, _) = runtime_pane_by_id(&self.session, pane_id.as_str())?;
        Ok(format!(
            r#"{{"pane_id":"{}","zoomed":{zoomed},"layout":{}}}"#,
            json_escape(pane_id.as_str()),
            layout_state_json(window)
        ))
    }

    /// Runs the dispatch runtime agent shell command operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    pub(super) fn dispatch_runtime_agent_shell_command(
        &mut self,
        primary_client_id: &mez_core::ids::ClientId,
        params: &str,
    ) -> Result<String> {
        let input = runtime_json_string_field(params, "input")
            .ok_or_else(|| MezError::invalid_args("agent/shell/command requires input"))?;
        self.execute_agent_shell_control_command(primary_client_id, &input)
    }

    /// Ensures a runtime-created agent identity exists in the local MMP service.
    ///
    /// Agent ids are opaque MMP identities. When the id follows the runtime
    /// `agent-%pane` convention, the identity is enriched with pane and window
    /// metadata so discovery can connect the agent to its terminal surface.
    /// Generic `agent`/empty-or-basic-harness inputs are refresh defaults only
    /// for an established matching actor-owned pane registration. Its role and
    /// exact populated capabilities outlive conversation/parent authority.
    /// Every candidate still crosses immutable lower reconciliation; explicit
    /// creation metadata, foreign harnesses and conflicting bindings cannot use
    /// lineage or directory presence as an exemption from those checks.
    pub(crate) fn ensure_runtime_message_identity(
        &mut self,
        agent_id: &str,
        pane_id: Option<PaneId>,
        role: &str,
        capabilities: &[&str],
        now_ms: u64,
    ) -> Result<SenderIdentity> {
        self.ensure_runtime_message_identity_with_membership(
            agent_id,
            pane_id,
            role,
            capabilities,
            now_ms,
            None,
        )
    }

    /// Deferred prompts pass the worker's observation, including an observed
    /// absence. Existing registration and conversation scope still win.
    pub(super) fn ensure_runtime_message_identity_with_membership(
        &mut self,
        agent_id: &str,
        pane_id: Option<PaneId>,
        role: &str,
        capabilities: &[&str],
        now_ms: u64,
        observed: Option<Option<mez_agent::messaging::ProjectMembership>>,
    ) -> Result<SenderIdentity> {
        if self.message_restore_pending() {
            return Err(MezError::conflict(
                "native message identity paused for layout restore",
            ));
        }
        let agent_id = AgentId::opaque(agent_id.to_string())
            .ok_or_else(|| MezError::invalid_args("agent id is invalid for MMP"))?;
        let native_pane_id = pane_id_from_runtime_agent_id(agent_id.as_str());
        if let (Some(native), Some(explicit)) = (&native_pane_id, &pane_id)
            && native != explicit
        {
            return Err(MezError::conflict(
                "runtime agent identity has a conflicting pane argument",
            ));
        }
        let pane_id = pane_id.or_else(|| native_pane_id.clone());
        let project_scope = pane_id.as_ref().and_then(|pane_id| {
            self.runtime_message_project_scope_with_observation(pane_id, observed)
        });
        let descriptor = pane_id
            .as_ref()
            .and_then(|pane_id| self.find_pane_descriptor(pane_id.as_str()));
        let window_id = descriptor
            .as_ref()
            .map(|descriptor| descriptor.window_id.clone());
        // This is metadata selection, not external authentication or kernel
        // generation proof. Legal pane-mode entry can precede process startup;
        // turn/resume/native-source owners retain their existing exact fences.
        let actor_owned_native = descriptor.as_ref().is_some_and(|descriptor| {
            native_pane_id.as_ref() == Some(&descriptor.pane_id)
                && pane_id.as_ref() == Some(&descriptor.pane_id)
                && agent_id.as_str() == format!("agent-{}", descriptor.pane_id)
                && self
                    .agent_shell_store()
                    .get(descriptor.pane_id.as_str())
                    .is_some_and(|session| session.pane_id == descriptor.pane_id.as_str())
        });
        let generic_refresh =
            role == "agent" && (capabilities.is_empty() || capabilities == ["agent-harness"]);
        if actor_owned_native
            && self.control.message_service().native_continuity_required()
            && !self
                .control
                .message_service()
                .native_continuity_is_recorded(&agent_id)
        {
            self.preflight_native_registration_metadata()?;
        }
        let mut incoming_role = Some(role.to_string());
        let mut incoming_capabilities = capabilities
            .iter()
            .map(|capability| (*capability).to_string())
            .collect::<Vec<_>>();
        if generic_refresh
            && actor_owned_native
            && let Some(existing) = self
                .control
                .message_service()
                .registered_identity(&agent_id)
        {
            let runtime_harness = existing
                .capabilities
                .iter()
                .any(|cap| cap == "agent-harness");
            let foreign_harness = existing
                .capabilities
                .iter()
                .any(|cap| cap == "external-harness");
            if foreign_harness {
                return Err(MezError::conflict(
                    "runtime agent identity has conflicting harness metadata",
                ));
            }
            // A missing native qualifier is not an invalid routing vector.
            // Without positive qualification do not normalize anything: the
            // original candidate still crosses ordinary lower reconciliation.
            if runtime_harness
                && !foreign_harness
                && existing.pane_id == pane_id
                && existing.window_id == window_id
            {
                incoming_role = existing.role.clone().or(incoming_role);
                incoming_capabilities = existing.capabilities.clone();
            }
        }
        let identity = self.control.message_service_mut().ensure_agent_identity(
            SenderIdentity {
                agent_id,
                project_scope,
                pane_id,
                window_id,
                role: incoming_role,
                capabilities: incoming_capabilities,
                objective: None,
            },
            now_ms,
        )?;
        self.refresh_native_message_bindings()?;
        Ok(identity)
    }

    /// Returns the stable trusted project membership for one runtime agent pane.
    ///
    /// A session receives its scope only once, using the canonical project root
    /// known when identity is first established. Later `cd` observations must
    /// not silently move an existing conversation into another audience.
    pub(crate) fn runtime_message_project_scope(
        &mut self,
        pane_id: &PaneId,
    ) -> Option<mez_agent::messaging::ProjectScopeId> {
        self.runtime_message_project_scope_with_observation(pane_id, None)
    }

    fn runtime_message_project_scope_with_observation(
        &mut self,
        pane_id: &PaneId,
        observed: Option<Option<mez_agent::messaging::ProjectMembership>>,
    ) -> Option<mez_agent::messaging::ProjectScopeId> {
        // An actual native binding has already frozen this registration's
        // membership, including a deliberately absent scope. Discovering CWD
        // after restart must not enrich None into Some, replace its allocation
        // and strand accepted slots. Public pane/identity labels alone cannot
        // select this path: both the live registration and private shell epoch
        // must still own the same conversation (or its qualified parent).
        let frozen = self
            .agent_shell_store()
            .get(pane_id.as_str())
            .and_then(|shell| {
                let id = AgentId::opaque(format!("agent-{pane_id}"))?;
                let service = self.control.message_service();
                let registration = service.capture_sender_registration(&id)?;
                let owner = service.native_owner_for_registration(
                    &registration,
                    &shell.native_message_incarnation,
                )?;
                if owner.conversation_id() != shell.session_id
                    && (!shell.ephemeral
                        || service
                            .native_parent_for_registration(
                                &registration,
                                &shell.native_message_incarnation,
                            )
                            .is_none())
                {
                    return None;
                }
                service
                    .registered_identity(&id)
                    .map(|identity| identity.project_scope.clone())
            });
        if let Some(scope) = frozen {
            return scope;
        }
        if let Some(scope) = self
            .agent_shell_store()
            .get(pane_id.as_str())
            .and_then(|session| session.project_scope.clone())
        {
            return Some(scope.scope_id());
        }
        let membership = match observed {
            Some(membership) => membership,
            None => self
                .pane_current_working_directory(pane_id.as_str())
                .as_deref()
                .and_then(Self::discover_runtime_message_project_membership),
        }?;
        let scope = membership.scope_id();
        if self.agent_shell_store().get(pane_id.as_str()).is_some() {
            self.agent_shell_store_mut()
                .capture_project_scope(pane_id.as_str(), membership)
                .ok()?;
        }
        Some(scope)
    }

    /// Resolves fallback membership from an owned directory observation.
    pub(in crate::runtime) fn discover_runtime_message_project_membership(
        working_directory: &std::path::Path,
    ) -> Option<mez_agent::messaging::ProjectMembership> {
        let root = crate::security::project::discover_project_root(working_directory);
        let root = std::fs::canonicalize(root).ok()?;
        Some(mez_agent::messaging::ProjectMembership::from_canonical_root(root))
    }

    /// Derives trusted membership from a canonicalized durable project root.
    ///
    /// A persisted root is authoritative for restore and resume. Failure to
    /// canonicalize it deliberately leaves the lifecycle operation failed
    /// rather than deriving a replacement audience from the live pane CWD.
    pub(crate) fn runtime_project_scope_from_persisted_root(
        project_root: Option<&str>,
    ) -> Result<Option<mez_agent::messaging::ProjectMembership>> {
        project_root
            .map(|project_root| {
                let canonical_root = std::fs::canonicalize(project_root).map_err(|error| {
                    MezError::invalid_state(format!(
                        "persisted project root cannot be canonicalized: {error}"
                    ))
                })?;
                Ok(mez_agent::messaging::ProjectMembership::from_canonical_root(canonical_root))
            })
            .transpose()
    }

    /// Rebinds an existing runtime identity after a trusted lifecycle change.
    ///
    /// The message service updates only the membership metadata, retaining
    /// presence, objective, subscription cursor, and queued delivery state.
    pub(crate) fn rebind_runtime_message_project_scope(
        &mut self,
        pane_id: &str,
        project_scope: Option<mez_agent::messaging::ProjectScopeId>,
    ) -> Result<()> {
        let agent_id = AgentId::opaque(format!("agent-{pane_id}"))
            .ok_or_else(|| MezError::invalid_args("agent id is invalid for MMP"))?;
        if self
            .control
            .message_service()
            .registered_identity(&agent_id)
            .is_some()
        {
            self.control
                .message_service_mut()
                .rebind_agent_project_scope(&agent_id, project_scope)?;
        }
        Ok(())
    }

    /// Runs the dispatch runtime pane capture operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    pub(super) fn dispatch_runtime_pane_capture(
        &mut self,
        body: &str,
        request_id: &str,
        caller_client_id: &mez_core::ids::ClientId,
    ) -> String {
        if !self.session.is_attached_primary(caller_client_id) {
            return runtime_json_rpc_error(
                request_id,
                crate::error::MezErrorKind::Forbidden,
                "operation requires the primary client",
            );
        }
        let captures = self.pane_capture_sources();
        dispatch_control_request_with_captures(body, &mut self.session, caller_client_id, &captures)
    }

    /// Runs the pane capture sources operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    pub(super) fn pane_capture_sources(&self) -> Vec<PaneCaptureSource> {
        self.process_pane_screens()
            .keys()
            .filter_map(|pane_id| {
                let screen = self.presented_pane_screen(pane_id)?;
                let history_styled_lines = screen.history().styled_lines().collect::<Vec<_>>();
                let primary_pid = self.primary_pid_for_live_pane_process(pane_id);
                let process_state = primary_pid.map(|_| "running").unwrap_or_else(|| {
                    match runtime_pane_by_id(&self.session, pane_id) {
                        Ok((_, pane)) if pane.live => "starting",
                        Ok((_, _)) => "exited",
                        Err(_) => "unknown",
                    }
                });
                Some(PaneCaptureSource {
                    pane_id: pane_id.clone(),
                    visible_lines: screen.visible_lines(),
                    visible_line_style_spans: screen
                        .visible_styled_lines()
                        .into_iter()
                        .map(|line| line.style_spans)
                        .collect(),
                    history_lines: history_styled_lines
                        .iter()
                        .map(|line| line.text.clone())
                        .collect(),
                    history_line_style_spans: history_styled_lines
                        .into_iter()
                        .map(|line| line.style_spans)
                        .collect(),
                    alternate_screen_active: screen.alternate_screen_active(),
                    truncated: false,
                    primary_pid,
                    process_state: Some(process_state.to_string()),
                    readiness_state: Some(
                        runtime_pane_readiness_state_name(self.pane_readiness_state(pane_id))
                            .to_string(),
                    ),
                    exit_status: self.pane_exit_status(pane_id),
                })
            })
            .collect()
    }
    /// Runs the require attachable operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    #[cfg(test)]
    pub(crate) fn require_attachable(&self) -> Result<()> {
        match self.session.lifecycle_state() {
            RuntimeLifecycleState::Running | RuntimeLifecycleState::Detached => Ok(()),
            RuntimeLifecycleState::Stopping => {
                Err(MezError::invalid_state("runtime service is stopping"))
            }
            RuntimeLifecycleState::Killed => Err(MezError::invalid_state(
                "runtime service has already been killed",
            )),
            RuntimeLifecycleState::Failed => Err(MezError::invalid_state(
                "runtime service is in a failed lifecycle state",
            )),
        }
    }

    /// Runs the require live operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    pub(crate) fn require_live(&self) -> Result<()> {
        match self.session.lifecycle_state() {
            RuntimeLifecycleState::Running | RuntimeLifecycleState::Detached => Ok(()),
            RuntimeLifecycleState::Stopping => {
                Err(MezError::invalid_state("runtime service is stopping"))
            }
            RuntimeLifecycleState::Killed => Err(MezError::invalid_state(
                "runtime service has already been killed",
            )),
            RuntimeLifecycleState::Failed => Err(MezError::invalid_state(
                "runtime service is in a failed lifecycle state",
            )),
        }
    }

    /// Admits settlement of pane work whose generation a pane worker already
    /// claimed.
    ///
    /// Admission of new work stops with the lifecycle, but a pane worker that
    /// claimed its generation while `Running` still owns the completions of the
    /// reads, writes, resizes, metadata observations, and exits it already
    /// performed. `Stopping` therefore admits that settlement so output, write
    /// acknowledgements, write failures, and process exits are accounted
    /// exactly once instead of being discarded or converted into a lifecycle
    /// error that the owning worker would report as its own failure.
    ///
    /// This guard decides lifecycle admission only and takes no instance, so it
    /// does not by itself prove generation identity: exact-generation fencing
    /// for scoped worker events stays in the actor's instance check before
    /// dispatch, and unscoped settlement behaves exactly as it does while
    /// `Running`. `Killed` and `Failed` lifecycles keep strict live admission.
    pub(crate) fn require_pane_settlement_admissible(&self) -> Result<()> {
        match self.session.lifecycle_state() {
            RuntimeLifecycleState::Running
            | RuntimeLifecycleState::Detached
            | RuntimeLifecycleState::Stopping => Ok(()),
            RuntimeLifecycleState::Killed | RuntimeLifecycleState::Failed => self.require_live(),
        }
    }
}
