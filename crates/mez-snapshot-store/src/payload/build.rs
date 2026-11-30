//! Projection of mux topology and caller-supplied captures into snapshot values.
//! This module does not read PTYs, processes, or transcript files.

use mez_core::SessionId;
use mez_mux::layout::{Size, Window};
use mez_mux::session::{LandingNavigationState, SessionState, WindowGroup};

use super::helpers::default_pane_process_state;
use super::{
    PaneSnapshotPayload, SessionSnapshotPayload, SnapshotCreationContext, SnapshotFrameState,
    SnapshotLandingNavigation, SnapshotLayoutNode, SnapshotPaneGeometry, SnapshotSessionState,
    SnapshotShellMetadata, TerminalModeState, TerminalSavedState, WindowGroupSnapshotPayload,
    WindowSnapshotPayload,
};
#[cfg(test)]
use super::{SnapshotAgentSession, SnapshotConfigLayerMetadata, SnapshotPaneCapture};
#[cfg(any(test, feature = "test-hooks"))]
use mez_mux::session::Session;

/// Borrowed mux topology and product-selected landing and shell metadata.
/// These values carry neither live process handles nor restore authority.
pub struct SnapshotTopology<'a> {
    pub session_id: &'a SessionId,
    pub name: &'a str,
    pub state: SessionState,
    pub size: Size,
    pub windows: &'a [Window],
    pub window_groups: &'a [WindowGroup],
    pub landing: LandingNavigationState,
    pub shell: SnapshotShellMetadata,
}

impl SessionSnapshotPayload {
    /// Runs the from session operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    #[cfg(any(test, feature = "test-hooks"))]
    pub fn from_session(session: &Session) -> Self {
        Self::from_session_with_context(
            session,
            SnapshotCreationContext::new(&[], &[], &SnapshotFrameState::default(), &[]),
        )
    }

    /// Runs the from session with captures operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    #[cfg(test)]
    pub fn from_session_with_captures(
        session: &Session,
        pane_captures: &[SnapshotPaneCapture],
    ) -> Self {
        Self::from_session_with_captures_and_config_layers(session, pane_captures, &[])
    }

    /// Runs the from session with captures and config layers operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    #[cfg(test)]
    pub fn from_session_with_captures_and_config_layers(
        session: &Session,
        pane_captures: &[SnapshotPaneCapture],
        active_config_layers: &[SnapshotConfigLayerMetadata],
    ) -> Self {
        Self::from_session_with_captures_and_config_layers_and_frame_state(
            session,
            pane_captures,
            active_config_layers,
            &SnapshotFrameState::default(),
        )
    }

    /// Runs the from session with captures and config layers and frame state operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    #[cfg(test)]
    pub fn from_session_with_captures_and_config_layers_and_frame_state(
        session: &Session,
        pane_captures: &[SnapshotPaneCapture],
        active_config_layers: &[SnapshotConfigLayerMetadata],
        frame_state: &SnapshotFrameState,
    ) -> Self {
        Self::from_session_with_captures_config_layers_frame_state_and_agent_sessions(
            session,
            pane_captures,
            active_config_layers,
            frame_state,
            &[],
        )
    }

    /// Runs the from session with captures config layers frame state and agent sessions operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    #[cfg(test)]
    pub fn from_session_with_captures_config_layers_frame_state_and_agent_sessions(
        session: &Session,
        pane_captures: &[SnapshotPaneCapture],
        active_config_layers: &[SnapshotConfigLayerMetadata],
        frame_state: &SnapshotFrameState,
        agent_sessions: &[SnapshotAgentSession],
    ) -> Self {
        Self::from_session_with_context(
            session,
            SnapshotCreationContext::new(
                pane_captures,
                active_config_layers,
                frame_state,
                agent_sessions,
            ),
        )
    }

    #[cfg(any(test, feature = "test-hooks"))]
    pub(crate) fn from_session_with_context(
        session: &Session,
        context: SnapshotCreationContext<'_>,
    ) -> Self {
        Self::from_captured_topology(
            SnapshotTopology {
                session_id: &session.id,
                name: &session.name,
                state: session.state,
                size: session.authoritative_size,
                windows: session.windows(),
                window_groups: session.window_groups(),
                landing: session
                    .snapshot_landing_navigation(context.navigation_source_client_id)
                    .unwrap_or_default(),
                shell: SnapshotShellMetadata {
                    path: session.shell.path().display().to_string(),
                    source: session.shell.source_name().to_string(),
                    used_fallback: session.shell.used_fallback(),
                },
            },
            context,
        )
    }

    /// Projects captured topology and metadata into the current payload shape.
    pub fn from_captured_topology(
        topology: SnapshotTopology<'_>,
        context: SnapshotCreationContext<'_>,
    ) -> Self {
        let landing = topology.landing;
        let active_window_id = landing.active_window_id.as_ref().map(ToString::to_string);
        let active_pane_id = landing.active_pane_id.as_ref().map(ToString::to_string);
        let windows = topology
            .windows
            .iter()
            .map(|window| {
                let pane_geometries = window.pane_geometries();
                WindowSnapshotPayload {
                    window_id: window.id.to_string(),
                    index: window.index,
                    name: window.name.clone(),
                    active: Some(window.id.to_string()) == active_window_id,
                    columns: window.size.columns,
                    rows: window.size.rows,
                    layout_policy: window.layout_policy().name().to_string(),
                    layout_root: SnapshotLayoutNode::from_layout_node(
                        window.layout_root(),
                        window.panes(),
                    )
                    .ok(),
                    panes: window
                        .panes()
                        .iter()
                        .map(|pane| {
                            let pane_id = pane.id.to_string();
                            let current_working_directory = context
                                .pane_captures
                                .iter()
                                .find(|capture| capture.pane_id == pane_id)
                                .and_then(|capture| capture.current_working_directory.clone());
                            PaneSnapshotPayload {
                                pane_id,
                                index: pane.index,
                                title: pane.title.clone(),
                                active: active_pane_id.as_deref() == Some(pane.id.as_str())
                                    || (active_window_id.as_deref() != Some(window.id.as_str())
                                        && pane.index == 0),
                                live_at_snapshot: false,
                                columns: pane.size.columns,
                                rows: pane.size.rows,
                                primary_pid: None,
                                process_state: default_pane_process_state(false).to_string(),
                                current_working_directory,
                                readiness_state: "unknown".to_string(),
                                exit_status: None,
                                geometry: pane_geometries
                                    .iter()
                                    .find(|geometry| geometry.index == pane.index)
                                    .map(|geometry| SnapshotPaneGeometry {
                                        column: geometry.column,
                                        row: geometry.row,
                                        columns: geometry.columns,
                                        rows: geometry.rows,
                                    }),
                                terminal_modes: TerminalModeState::default(),
                                terminal_saved_state: TerminalSavedState::default(),
                                terminal_history: Vec::new(),
                                terminal_history_line_style_spans: Vec::new(),
                                visible_lines: Vec::new(),
                                visible_line_style_spans: Vec::new(),
                                alternate_screen_active: false,
                                transcript_refs: Vec::new(),
                            }
                        })
                        .collect(),
                }
            })
            .collect();
        let active_group_id = landing.active_group_id.as_ref().map(ToString::to_string);
        let window_groups = topology
            .window_groups
            .iter()
            .map(|group| {
                let active = Some(group.id.to_string()) == active_group_id;
                WindowGroupSnapshotPayload {
                    group_id: group.id.to_string(),
                    index: group.index,
                    name: group.name.clone(),
                    window_ids: group.window_ids.iter().map(ToString::to_string).collect(),
                    active_window_id: if active {
                        active_window_id.clone()
                    } else {
                        group.window_ids.first().map(ToString::to_string)
                    },
                    last_active_window_id: None,
                    active,
                }
            })
            .collect();

        Self {
            payload_version: super::SNAPSHOT_PAYLOAD_FORMAT_VERSION,
            session_id: topology.session_id.to_string(),
            name: topology.name.to_owned(),
            state: SnapshotSessionState::from_session_state(topology.state),
            authoritative_columns: topology.size.columns,
            authoritative_rows: topology.size.rows,
            active_window_id,
            landing_navigation: SnapshotLandingNavigation {
                active_group_id,
                active_window_id: landing.active_window_id.map(|id| id.to_string()),
                active_pane_id: landing.active_pane_id.map(|id| id.to_string()),
            },
            shell: topology.shell,
            active_config_layers: Vec::new(),
            frame_state: SnapshotFrameState::default(),
            agent_sessions: context.agent_sessions.to_vec(),
            approval_grants: Vec::new(),
            approval_requests: Vec::new(),
            message_state: context.message_state.cloned(),
            unsettled_peer_presentations: context.unsettled_peer_presentations.to_vec(),
            mcp_servers: Vec::new(),
            window_groups,
            windows,
        }
    }
}
