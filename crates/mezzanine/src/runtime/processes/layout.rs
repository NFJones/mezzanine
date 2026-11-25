//! Runtime process helpers for pane layout creation and resize synchronization.
//!
//! This module owns runtime-backed window, group, pane-split, pane-resize, and
//! primary-terminal resize operations that mutate session layout while keeping
//! tracked PTY sizes synchronized. The parent processes module keeps lower-level
//! pane I/O, output, lifecycle, and transaction coordination while this child
//! module keeps layout rollback and size validation rules together.

use super::{
    EventKind, MezError, PaneDescriptor, PaneId, PaneProcessStart, PaneResizeUpdate, PaneSizeSpec,
    PaneSpawnDirectoryPolicy, PaneSpawnViewPolicy, Path, PathBuf, Result,
    RuntimePaneProcessPurpose, RuntimeSessionService, RuntimeSideEffect, Size, SplitDirection,
    WindowId, current_unix_seconds, json_escape, new_window_pane_size, validate_pane_size,
};
use crate::runtime::{PaneCloseLifecycleOrigin, PaneProcessIoEffect};

impl RuntimeSessionService {
    /// Runs the create window with pane process operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    pub fn create_window_with_pane_process(
        &mut self,
        primary_client_id: &mez_core::ids::ClientId,
        name: impl Into<String>,
        select: bool,
        explicit_command: Option<&str>,
    ) -> Result<PaneProcessStart> {
        self.create_window_with_pane_process_with_options(
            primary_client_id,
            name,
            select,
            explicit_command,
            None,
            None,
        )
    }

    /// Creates a window with one pane and starts the pane process with creation options.
    ///
    /// The caller must be the active primary client. `start_directory`, when
    /// present, is applied to the spawned shell. `requested_size`, when present,
    /// resizes the created pane before the PTY is opened.
    pub fn create_window_with_pane_process_with_options(
        &mut self,
        primary_client_id: &mez_core::ids::ClientId,
        name: impl Into<String>,
        select: bool,
        explicit_command: Option<&str>,
        start_directory: Option<&Path>,
        requested_size: Option<PaneSizeSpec>,
    ) -> Result<PaneProcessStart> {
        self.require_live()?;
        if !self.session.is_attached_primary(primary_client_id) {
            return Err(MezError::forbidden(
                "operation requires an attached primary client",
            ));
        }
        let source_pane_id = self
            .session
            .active_window()
            .map(|window| window.active_pane().id.to_string());
        let resolved_start_directory =
            self.resolve_pane_spawn_start_directory(start_directory, source_pane_id.as_deref())?;
        let requested_size = requested_size
            .map(|spec| new_window_pane_size(self.session.authoritative_size, spec))
            .transpose()?;
        let previous_session = self.session.clone();
        let window_id = self.session.new_window(primary_client_id, name, select)?;
        self.session
            .window_created_at_unix_seconds_mut()
            .insert(window_id.to_string(), current_unix_seconds());
        if let Some(size) = requested_size {
            let pane_id = self
                .session
                .windows()
                .iter()
                .find(|window| window.id == window_id)
                .and_then(|window| window.panes().first())
                .map(|pane| pane.id.clone())
                .ok_or_else(|| {
                    MezError::new(
                        crate::error::MezErrorKind::NotFound,
                        "created pane not found",
                    )
                })?;
            let pane = self.session.resize_pane_in_window(
                primary_client_id,
                &window_id,
                &pane_id,
                size,
            )?;
            validate_pane_size(pane.size)?;
        }
        let window = self
            .session
            .windows()
            .iter()
            .find(|window| window.id == window_id)
            .ok_or_else(|| {
                MezError::new(
                    crate::error::MezErrorKind::NotFound,
                    "created window not found",
                )
            })?;
        let pane = window.active_pane();
        let size = self
            .pane_process_size_for(window, pane.id.as_str())
            .unwrap_or(pane.size);
        let descriptor = PaneDescriptor {
            window_id: window.id.clone(),
            pane_id: pane.id.clone(),
            size,
        };
        let started = match self.start_pane_process_with_start_directory(
            descriptor,
            explicit_command,
            Some(resolved_start_directory.as_path()),
        ) {
            Ok(started) => started,
            Err(error) => {
                self.session = previous_session;
                return Err(error);
            }
        };
        if let Err(error) = self.apply_ordinary_pane_spawn_view(&started.pane_id) {
            let termination = self.terminate_runtime_pane_process(&started.pane_id, true);
            self.session = previous_session;
            let cleanup = self.cleanup_removed_pane_runtime_state(&started.pane_id);
            let resize_sync = self.sync_tracked_pty_sizes().map(|_| ());
            if let Err(rollback_error) = termination.and(cleanup).and(resize_sync) {
                return Err(MezError::invalid_state(format!(
                    "pane spawn view initialization failed: {error}; rollback failed: {rollback_error}"
                )));
            }
            return Err(error);
        }
        self.append_lifecycle_event(
            EventKind::WindowChanged,
            format!(
                r#"{{"window_id":"{}","state":"created","pane_id":"{}"}}"#,
                json_escape(&started.window_id),
                json_escape(&started.pane_id)
            ),
        )?;
        Ok(started)
    }

    /// Creates a window in a specific group and starts its initial pane process.
    ///
    /// Unlike the normal window creation path, this helper does not require the
    /// target group to be active and never focuses the created window. It is
    /// used for subagent windows that should belong beside their controller
    /// without stealing user focus.
    pub fn create_unfocused_window_in_group_with_pane_process(
        &mut self,
        primary_client_id: &mez_core::ids::ClientId,
        group_id: &mez_core::ids::WindowGroupId,
        name: impl Into<String>,
        layout_policy: mez_mux::layout::LayoutPolicy,
        start_directory: Option<&Path>,
        purpose: RuntimePaneProcessPurpose,
    ) -> Result<PaneProcessStart> {
        self.require_live()?;
        if !self.session.is_attached_primary(primary_client_id) {
            return Err(MezError::forbidden(
                "operation requires an attached primary client",
            ));
        }
        self.create_unfocused_window_in_group_with_pane_process_internal(
            Some(primary_client_id),
            group_id,
            name,
            layout_policy,
            start_directory,
            purpose,
            PaneCloseLifecycleOrigin::Ordinary,
        )
    }

    /// Creates an unfocused window and pane process for session-owned orchestration.
    pub(crate) fn create_unfocused_window_in_group_with_pane_process_session_owned(
        &mut self,
        group_id: &mez_core::ids::WindowGroupId,
        name: impl Into<String>,
        layout_policy: mez_mux::layout::LayoutPolicy,
        start_directory: Option<&Path>,
        purpose: RuntimePaneProcessPurpose,
        budget_claimed: bool,
    ) -> Result<PaneProcessStart> {
        self.require_live()?;
        self.create_unfocused_window_in_group_with_pane_process_internal(
            None,
            group_id,
            name,
            layout_policy,
            start_directory,
            purpose,
            PaneCloseLifecycleOrigin::for_spawn(budget_claimed),
        )
    }

    /// Implements authenticated and session-owned unfocused window creation.
    #[allow(clippy::too_many_arguments)]
    fn create_unfocused_window_in_group_with_pane_process_internal(
        &mut self,
        primary_client_id: Option<&mez_core::ids::ClientId>,
        group_id: &mez_core::ids::WindowGroupId,
        name: impl Into<String>,
        layout_policy: mez_mux::layout::LayoutPolicy,
        start_directory: Option<&Path>,
        purpose: RuntimePaneProcessPurpose,
        origin: PaneCloseLifecycleOrigin,
    ) -> Result<PaneProcessStart> {
        validate_runtime_start_directory(start_directory)?;
        let previous_session = self.session.clone();
        let window_id = if let Some(primary_client_id) = primary_client_id {
            self.session
                .new_window_in_group(primary_client_id, group_id, name, false)?
        } else {
            self.session
                .new_window_in_group_session_owned(group_id, name, false)?
        };
        self.session
            .window_created_at_unix_seconds_mut()
            .insert(window_id.to_string(), current_unix_seconds());
        if let Some(primary_client_id) = primary_client_id {
            self.session
                .set_window_layout_policy(primary_client_id, &window_id, layout_policy)?;
        } else {
            self.session
                .set_window_layout_policy_session_owned(&window_id, layout_policy)?;
        }
        let window = self
            .session
            .windows()
            .iter()
            .find(|window| window.id == window_id)
            .ok_or_else(|| {
                MezError::new(
                    crate::error::MezErrorKind::NotFound,
                    "created window not found",
                )
            })?;
        let pane = window.active_pane();
        let size = self
            .pane_process_size_for(window, pane.id.as_str())
            .unwrap_or(pane.size);
        let descriptor = PaneDescriptor {
            window_id: window.id.clone(),
            pane_id: pane.id.clone(),
            size,
        };
        let started = match self.start_pane_process_with_topology_origin(
            descriptor,
            None,
            start_directory,
            purpose,
            origin,
        ) {
            Ok(started) => started,
            Err(error) => {
                self.session = previous_session;
                return Err(error);
            }
        };
        self.append_close_lifecycle_event(
            EventKind::WindowChanged,
            format!(
                r#"{{"window_id":"{}","group_id":"{}","state":"created","pane_id":"{}","layout_policy":"{}"}}"#,
                json_escape(&started.window_id),
                json_escape(group_id.as_str()),
                json_escape(&started.pane_id),
                layout_policy.name()
            ),
            origin,
        )?;
        Ok(started)
    }

    /// Creates a new window group with one landing pane and starts its process.
    ///
    /// This follows the same runtime path as `window/create`: the in-memory
    /// session mutation is rolled back if the pane process cannot be spawned.
    pub fn create_group_with_pane_process(
        &mut self,
        primary_client_id: &mez_core::ids::ClientId,
        name: impl Into<String>,
        select: bool,
        explicit_command: Option<&str>,
        start_directory: Option<&Path>,
    ) -> Result<PaneProcessStart> {
        self.require_live()?;
        if !self.session.is_attached_primary(primary_client_id) {
            return Err(MezError::forbidden(
                "operation requires an attached primary client",
            ));
        }
        let source_pane_id = self
            .session
            .active_window()
            .map(|window| window.active_pane().id.to_string());
        let resolved_start_directory =
            self.resolve_pane_spawn_start_directory(start_directory, source_pane_id.as_deref())?;
        let previous_session = self.session.clone();
        let (group_id, window_id) = self.session.new_group(primary_client_id, name, select)?;
        self.session
            .window_created_at_unix_seconds_mut()
            .insert(window_id.to_string(), current_unix_seconds());
        let window = self
            .session
            .windows()
            .iter()
            .find(|window| window.id == window_id)
            .ok_or_else(|| {
                MezError::new(
                    crate::error::MezErrorKind::NotFound,
                    "created group window not found",
                )
            })?;
        let pane = window.active_pane();
        let size = self
            .pane_process_size_for(window, pane.id.as_str())
            .unwrap_or(pane.size);
        let descriptor = PaneDescriptor {
            window_id: window.id.clone(),
            pane_id: pane.id.clone(),
            size,
        };
        let started = match self.start_pane_process_with_start_directory(
            descriptor,
            explicit_command,
            Some(resolved_start_directory.as_path()),
        ) {
            Ok(started) => started,
            Err(error) => {
                self.session = previous_session;
                return Err(error);
            }
        };
        if let Err(error) = self.apply_ordinary_pane_spawn_view(&started.pane_id) {
            let termination = self.terminate_runtime_pane_process(&started.pane_id, true);
            self.session = previous_session;
            let cleanup = self.cleanup_removed_pane_runtime_state(&started.pane_id);
            let resize_sync = self.sync_tracked_pty_sizes().map(|_| ());
            if let Err(rollback_error) = termination.and(cleanup).and(resize_sync) {
                return Err(MezError::invalid_state(format!(
                    "pane spawn view initialization failed: {error}; rollback failed: {rollback_error}"
                )));
            }
            return Err(error);
        }
        self.append_lifecycle_event(
            EventKind::WindowChanged,
            format!(
                r#"{{"group_id":"{}","window_id":"{}","state":"created","pane_id":"{}"}}"#,
                json_escape(group_id.as_str()),
                json_escape(&started.window_id),
                json_escape(&started.pane_id)
            ),
        )?;
        Ok(started)
    }

    /// Runs the split pane with process operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    pub fn split_pane_with_process(
        &mut self,
        primary_client_id: &mez_core::ids::ClientId,
        direction: SplitDirection,
        explicit_command: Option<&str>,
    ) -> Result<PaneProcessStart> {
        self.split_pane_with_process_with_options(
            primary_client_id,
            direction,
            true,
            explicit_command,
            None,
            None,
        )
    }

    /// Splits the active pane and starts the new pane process with creation options.
    ///
    /// The caller must be the active primary client. The new pane inherits the
    /// normal split geometry unless `requested_size` is provided, in which case
    /// the pane and PTY are resized before process spawn.
    pub fn split_pane_with_process_with_options(
        &mut self,
        primary_client_id: &mez_core::ids::ClientId,
        direction: SplitDirection,
        select_new: bool,
        explicit_command: Option<&str>,
        start_directory: Option<&Path>,
        requested_size: Option<PaneSizeSpec>,
    ) -> Result<PaneProcessStart> {
        self.require_live()?;
        if !self.session.is_attached_primary(primary_client_id) {
            return Err(MezError::forbidden(
                "operation requires an attached primary client",
            ));
        }
        let source_pane_id = self
            .session
            .active_window()
            .map(|window| window.active_pane().id.to_string());
        let resolved_start_directory =
            self.resolve_pane_spawn_start_directory(start_directory, source_pane_id.as_deref())?;
        let previous_session = self.session.clone();
        let pane_id = match requested_size {
            Some(spec) => self.session.split_active_pane_with_size_spec_select(
                primary_client_id,
                direction,
                spec,
                select_new,
            )?,
            None => {
                self.session
                    .split_active_pane_select(primary_client_id, direction, select_new)?
            }
        };
        if let Err(error) = self.sync_tracked_pty_sizes() {
            self.session = previous_session;
            let _ = self.sync_tracked_pty_sizes();
            return Err(error);
        }
        let descriptor = match self.find_pane_descriptor(pane_id.as_str()) {
            Some(descriptor) => descriptor,
            None => {
                self.session = previous_session;
                let _ = self.sync_tracked_pty_sizes();
                return Err(MezError::new(
                    crate::error::MezErrorKind::NotFound,
                    "created pane not found",
                ));
            }
        };
        let started = match self.start_pane_process_with_start_directory(
            descriptor,
            explicit_command,
            Some(resolved_start_directory.as_path()),
        ) {
            Ok(started) => started,
            Err(error) => {
                self.session = previous_session;
                let _ = self.sync_tracked_pty_sizes();
                return Err(error);
            }
        };
        if let Err(error) = self.apply_ordinary_pane_spawn_view(&started.pane_id) {
            let termination = self.terminate_runtime_pane_process(&started.pane_id, true);
            self.session = previous_session;
            let cleanup = self.cleanup_removed_pane_runtime_state(&started.pane_id);
            let resize_sync = self.sync_tracked_pty_sizes().map(|_| ());
            if let Err(rollback_error) = termination.and(cleanup).and(resize_sync) {
                return Err(MezError::invalid_state(format!(
                    "pane spawn view initialization failed: {error}; rollback failed: {rollback_error}"
                )));
            }
            return Err(error);
        }
        Ok(started)
    }

    /// Splits a target window and starts a process in the created pane.
    ///
    /// The session-level focused window is left untouched. This lets background
    /// orchestration append panes to a hidden or non-focused window while still
    /// reusing the normal process, PTY-size synchronization, and rollback path.
    pub fn split_pane_in_window_with_process(
        &mut self,
        primary_client_id: &mez_core::ids::ClientId,
        window_id: &WindowId,
        direction: SplitDirection,
        select_new: bool,
        start_directory: Option<&Path>,
        purpose: RuntimePaneProcessPurpose,
    ) -> Result<PaneProcessStart> {
        self.require_live()?;
        if !self.session.is_attached_primary(primary_client_id) {
            return Err(MezError::forbidden(
                "operation requires an attached primary client",
            ));
        }
        self.split_pane_in_window_with_process_internal(
            Some(primary_client_id),
            window_id,
            direction,
            select_new,
            start_directory,
            purpose,
            PaneCloseLifecycleOrigin::Ordinary,
        )
    }

    /// Splits a background window and starts its pane process for session-owned orchestration.
    pub(crate) fn split_pane_in_window_with_process_session_owned(
        &mut self,
        window_id: &WindowId,
        direction: SplitDirection,
        select_new: bool,
        start_directory: Option<&Path>,
        purpose: RuntimePaneProcessPurpose,
        budget_claimed: bool,
    ) -> Result<PaneProcessStart> {
        self.require_live()?;
        self.split_pane_in_window_with_process_internal(
            None,
            window_id,
            direction,
            select_new,
            start_directory,
            purpose,
            PaneCloseLifecycleOrigin::for_spawn(budget_claimed),
        )
    }

    /// Implements authenticated and session-owned background pane creation.
    #[allow(clippy::too_many_arguments)]
    fn split_pane_in_window_with_process_internal(
        &mut self,
        primary_client_id: Option<&mez_core::ids::ClientId>,
        window_id: &WindowId,
        direction: SplitDirection,
        select_new: bool,
        start_directory: Option<&Path>,
        purpose: RuntimePaneProcessPurpose,
        origin: PaneCloseLifecycleOrigin,
    ) -> Result<PaneProcessStart> {
        validate_runtime_start_directory(start_directory)?;
        let previous_session = self.session.clone();
        let pane_id = if let Some(primary_client_id) = primary_client_id {
            self.session.split_pane_in_window_select(
                primary_client_id,
                window_id,
                direction,
                select_new,
            )?
        } else {
            self.session
                .split_pane_in_window_select_session_owned(window_id, direction, select_new)?
        };
        if let Err(error) = self.sync_tracked_pty_sizes_with_topology_origin(origin) {
            self.session = previous_session;
            let _ = self.sync_tracked_pty_sizes_with_topology_origin(origin);
            return Err(error);
        }
        let descriptor = match self.find_pane_descriptor(pane_id.as_str()) {
            Some(descriptor) => descriptor,
            None => {
                self.session = previous_session;
                let _ = self.sync_tracked_pty_sizes_with_topology_origin(origin);
                return Err(MezError::new(
                    crate::error::MezErrorKind::NotFound,
                    "created pane not found",
                ));
            }
        };
        match self.start_pane_process_with_topology_origin(
            descriptor,
            None,
            start_directory,
            purpose,
            origin,
        ) {
            Ok(started) => Ok(started),
            Err(error) => {
                self.session = previous_session;
                let _ = self.sync_tracked_pty_sizes_with_topology_origin(origin);
                Err(error)
            }
        }
    }

    /// Runs the resize pane pty operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    pub fn resize_pane_pty(
        &mut self,
        primary_client_id: &mez_core::ids::ClientId,
        target: Option<&str>,
        size: Size,
    ) -> Result<PaneResizeUpdate> {
        self.require_live()?;
        if !self.session.is_attached_primary(primary_client_id) {
            return Err(MezError::forbidden(
                "operation requires an attached primary client",
            ));
        }
        validate_pane_size(size)?;
        let descriptor = self.active_window_pane_descriptor(target)?;
        let target_pane_id = descriptor.pane_id.to_string();
        if self
            .primary_pid_for_live_pane_process(descriptor.pane_id.as_str())
            .is_none()
        {
            return Err(MezError::new(
                crate::error::MezErrorKind::NotFound,
                "pane process not found",
            ));
        }

        let mut next_session = self.session.clone();
        let transition = next_session.resize_pane_transition(primary_client_id, target, size)?;
        self.session = next_session;
        self.sync_pane_resize_effects(&transition.effects)?
            .into_iter()
            .find(|update| update.pane_id == target_pane_id)
            .ok_or_else(|| MezError::invalid_state("resized pane process was not synchronized"))
    }

    /// Resolves a size spec, resizes the pane PTY, and updates session state.
    pub fn resize_pane_pty_with_spec(
        &mut self,
        primary_client_id: &mez_core::ids::ClientId,
        target: Option<&str>,
        spec: PaneSizeSpec,
    ) -> Result<PaneResizeUpdate> {
        self.require_live()?;
        if !self.session.is_attached_primary(primary_client_id) {
            return Err(MezError::forbidden(
                "operation requires an attached primary client",
            ));
        }
        let descriptor = self.active_window_pane_descriptor(target)?;
        let size = self
            .session
            .windows()
            .iter()
            .find(|window| window.id == descriptor.window_id)
            .ok_or_else(|| MezError::invalid_state("pane window not found"))?
            .resolve_pane_size_spec(Some(descriptor.pane_id.as_str()), spec)?;
        self.resize_pane_pty(primary_client_id, target, size)
    }

    /// Runs the swap panes and sync pty sizes operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    pub fn swap_panes_and_sync_pty_sizes(
        &mut self,
        primary_client_id: &mez_core::ids::ClientId,
        source: Option<&str>,
        destination: &str,
    ) -> Result<Vec<PaneResizeUpdate>> {
        self.require_live()?;
        if !self.session.is_attached_primary(primary_client_id) {
            return Err(MezError::forbidden(
                "operation requires an attached primary client",
            ));
        }
        let effects = self
            .session
            .swap_panes_transition(primary_client_id, source, destination)?;
        self.sync_pane_resize_effects(&effects)
    }

    /// Runs the break pane and sync pty sizes operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    pub fn break_pane_and_sync_pty_sizes(
        &mut self,
        primary_client_id: &mez_core::ids::ClientId,
        target: Option<&str>,
        name: Option<String>,
        select_new_window: bool,
    ) -> Result<(WindowId, Vec<PaneResizeUpdate>)> {
        self.require_live()?;
        if !self.session.is_attached_primary(primary_client_id) {
            return Err(MezError::forbidden(
                "operation requires an attached primary client",
            ));
        }
        let transition = self.session.break_pane_transition(
            primary_client_id,
            target,
            name,
            select_new_window,
        )?;
        let window_id = transition.window_id;
        self.session
            .window_created_at_unix_seconds_mut()
            .insert(window_id.to_string(), current_unix_seconds());
        let updates = self.sync_pane_resize_effects(&transition.effects)?;
        Ok((window_id, updates))
    }

    /// Runs the join pane and sync pty sizes operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    pub fn join_pane_and_sync_pty_sizes(
        &mut self,
        primary_client_id: &mez_core::ids::ClientId,
        source: Option<&str>,
        destination: &str,
        direction: SplitDirection,
        select_joined_pane: bool,
    ) -> Result<(PaneId, Vec<PaneResizeUpdate>)> {
        self.require_live()?;
        if !self.session.is_attached_primary(primary_client_id) {
            return Err(MezError::forbidden(
                "operation requires an attached primary client",
            ));
        }
        let transition = self.session.join_pane_transition(
            primary_client_id,
            source,
            destination,
            direction,
            select_joined_pane,
        )?;
        let pane_id = transition.pane_id;
        let updates = self.sync_pane_resize_effects(&transition.effects)?;
        Ok((pane_id, updates))
    }

    /// Runs the sync tracked pty sizes operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    pub fn sync_tracked_pty_sizes(&mut self) -> Result<Vec<PaneResizeUpdate>> {
        self.sync_tracked_pty_sizes_with_topology_origin(PaneCloseLifecycleOrigin::Ordinary)
    }

    pub(in crate::runtime) fn sync_tracked_pty_sizes_with_topology_origin(
        &mut self,
        origin: PaneCloseLifecycleOrigin,
    ) -> Result<Vec<PaneResizeUpdate>> {
        self.require_live()?;
        let effects = self
            .tracked_pane_descriptors()
            .into_iter()
            .map(|descriptor| mez_mux::session::PaneResizeEffect {
                pane_id: descriptor.pane_id,
                size: descriptor.size,
            })
            .collect::<Vec<_>>();
        self.sync_pane_resize_effects_with_lifecycle_origin(&effects, origin)
    }

    /// Applies process-neutral session resize effects to product-owned PTYs and screens.
    pub(crate) fn sync_pane_resize_effects(
        &mut self,
        effects: &[mez_mux::session::PaneResizeEffect],
    ) -> Result<Vec<PaneResizeUpdate>> {
        self.sync_pane_resize_effects_with_lifecycle_origin(
            effects,
            PaneCloseLifecycleOrigin::Ordinary,
        )
    }

    pub(in crate::runtime) fn sync_pane_resize_effects_with_lifecycle_origin(
        &mut self,
        effects: &[mez_mux::session::PaneResizeEffect],
        origin: PaneCloseLifecycleOrigin,
    ) -> Result<Vec<PaneResizeUpdate>> {
        let mut updates = Vec::new();

        for effect in effects {
            let descriptor = self
                .find_pane_descriptor(effect.pane_id.as_str())
                .ok_or_else(|| MezError::invalid_state("resized pane descriptor was not found"))?;
            let pane_id = descriptor.pane_id.as_str();
            self.sync_external_editor_size(pane_id)?;
            let Some(primary_pid) = self.primary_pid_for_live_pane_process(pane_id) else {
                continue;
            };
            let process_size = self
                .session
                .windows()
                .iter()
                .find(|window| window.id == descriptor.window_id)
                .and_then(|window| self.pane_process_size_for(window, pane_id))
                .unwrap_or(effect.size);
            let process_presentation_size = self
                .session
                .windows()
                .iter()
                .find(|window| window.id == descriptor.window_id)
                .and_then(|window| self.pane_presentation_size_for(window, pane_id))
                .unwrap_or(effect.size);
            if self.process.pane_processes.contains_pane(pane_id) {
                self.process
                    .pane_processes
                    .resize_pane(pane_id, process_size)?;
            } else if let Some(instance) = self.adapter_owned_pane_process_instance(pane_id) {
                self.persistence.queue_pane_resize(
                    pane_id.to_string(),
                    RuntimeSideEffect::PaneProcessIo {
                        instance,
                        effect: PaneProcessIoEffect::Resize { size: process_size },
                    },
                );
            }
            let synchronized_output_released = self.force_release_pane_synchronized_output(pane_id);
            let process_presentation_geometry_changed = synchronized_output_released
                || self
                    .process_pane_screen(pane_id)
                    .is_some_and(|screen| screen.size() != process_presentation_size);
            if let Some(screen) = self
                .process
                .process_pane_screens
                .get_mut(descriptor.pane_id.as_str())
            {
                screen.resize(process_presentation_size)?;
            }
            let agent_screen_size = self.agent_pane_screen(pane_id).map(|screen| screen.size());
            let agent_screen_width_changed =
                agent_screen_size.is_some_and(|size| size.columns != process_size.columns);
            let agent_screen_geometry_changed =
                agent_screen_size.is_some_and(|size| size != process_size);
            let agent_geometry_should_update =
                self.agent_shell_store()
                    .get(pane_id)
                    .is_some_and(|session| {
                        session.visibility != crate::runtime::AgentShellVisibility::Hidden
                    })
                    || process_presentation_geometry_changed;
            if agent_geometry_should_update && agent_screen_geometry_changed {
                if agent_screen_width_changed {
                    self.presentation
                        .defer_agent_presentation_resize(pane_id, process_size);
                }
                self.resize_agent_screen_with_pending_steering(pane_id, process_size)?;
            }
            if let Some(screen) = self
                .process
                .pane_transaction_osc_screens
                .get_mut(descriptor.pane_id.as_str())
            {
                screen.resize(process_size)?;
            }
            let update = PaneResizeUpdate {
                session_id: self.session.id.to_string(),
                window_id: descriptor.window_id.to_string(),
                pane_id: descriptor.pane_id.to_string(),
                primary_pid,
                size: process_size,
                registry_update: self.registry_update_plan(),
            };
            self.append_pane_resize_event(&update, origin)?;
            updates.push(update);
        }

        self.refresh_active_copy_mode_viewports()?;
        Ok(updates)
    }

    /// Applies a primary terminal resize to session geometry and tracked pane PTYs.
    pub fn resize_attached_primary_terminal(
        &mut self,
        primary_client_id: &mez_core::ids::ClientId,
        size: Size,
    ) -> Result<Vec<PaneResizeUpdate>> {
        self.require_live()?;
        validate_pane_size(size)?;
        let effects = self
            .session
            .resize_authoritative_terminal_transition(primary_client_id, size)?;
        self.presentation.clear_mouse_resize_drag_state();
        self.reflow_primary_record_browser_overlay();
        self.reflow_live_overlay_for_client(primary_client_id)?;
        let updates = self.sync_pane_resize_effects(&effects)?;
        self.append_lifecycle_event(
            EventKind::PaneChanged,
            format!(
                r#"{{"terminal_resize":"primary","columns":{},"rows":{},"resized_panes":{}}}"#,
                size.columns,
                size.rows,
                updates.len()
            ),
        )?;
        Ok(updates)
    }

    /// Resolves the start directory for ordinary pane creation before layout mutation.
    fn resolve_pane_spawn_start_directory(
        &self,
        explicit_directory: Option<&Path>,
        source_pane_id: Option<&str>,
    ) -> Result<PathBuf> {
        if let Some(explicit_directory) = explicit_directory {
            validate_runtime_start_directory(Some(explicit_directory))?;
            return Ok(explicit_directory.to_path_buf());
        }
        if self.process.settings.pane_spawn_policy.directory
            == PaneSpawnDirectoryPolicy::SameDirectory
            && let Some(source_directory) = source_pane_id
                .and_then(|pane_id| self.pane_current_working_directory(pane_id))
                .filter(|directory| validate_runtime_start_directory(Some(directory)).is_ok())
        {
            return Ok(source_directory);
        }
        let home_directory = std::env::var_os("HOME")
            .filter(|home| !home.is_empty())
            .map(PathBuf::from)
            .ok_or_else(|| MezError::invalid_state("HOME is unavailable for pane creation"))?;
        validate_runtime_start_directory(Some(&home_directory)).map_err(|error| {
            MezError::invalid_state(format!(
                "home directory cannot be used for pane creation: {error}"
            ))
        })?;
        Ok(home_directory)
    }

    /// Applies the configured initial surface after an ordinary pane shell starts.
    fn apply_ordinary_pane_spawn_view(&mut self, pane_id: &str) -> Result<()> {
        if self.process.settings.pane_spawn_policy.view == PaneSpawnViewPolicy::Agent {
            self.enter_agent_mode_for_pane(pane_id)?;
        }
        Ok(())
    }

    /// Refreshes retained copy-mode viewport heights after pane geometry changes.
    fn refresh_active_copy_mode_viewports(&mut self) -> Result<()> {
        let keys = self.active_copy_modes().keys().cloned().collect::<Vec<_>>();
        for key in keys {
            let pane_id = &key.0;
            let surface = key.1;
            let viewport_rows = if surface == crate::runtime::PaneSurfaceKind::Agent
                && self.presented_pane_surface(pane_id) == surface
            {
                self.copy_mode_viewport_rows_for_pane(pane_id)
            } else {
                match surface {
                    crate::runtime::PaneSurfaceKind::Process => self.process_pane_screen(pane_id),
                    crate::runtime::PaneSurfaceKind::Agent => self.agent_pane_screen(pane_id),
                }
                .map(|screen| usize::from(screen.size().rows))
                .unwrap_or_else(|| self.copy_mode_viewport_rows_for_pane(pane_id))
            };
            if let Some(copy_mode) = self.active_copy_modes_mut().get_mut(&key) {
                copy_mode.resize_viewport_rows(viewport_rows)?;
            }
        }
        Ok(())
    }
}

fn validate_runtime_start_directory(start_directory: Option<&Path>) -> Result<()> {
    let Some(start_directory) = start_directory else {
        return Ok(());
    };
    let metadata = std::fs::metadata(start_directory).map_err(|error| {
        MezError::invalid_args(format!(
            "start_directory `{}` is not accessible: {error}",
            start_directory.display()
        ))
    })?;
    if !metadata.is_dir() {
        return Err(MezError::invalid_args(format!(
            "start_directory `{}` is not a directory",
            start_directory.display()
        )));
    }
    Ok(())
}
