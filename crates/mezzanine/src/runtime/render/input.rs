//! Runtime terminal-input decoding and prompt submission adapters.
//!
//! This product boundary translates raw terminal byte sequences into mux-owned
//! overlay and selector events. It also retains prompt history, command
//! execution, and agent-shell response application; deterministic overlay and
//! selector state transitions remain in `mez_mux`.

use super::{
    AgentTerminalPresentationStyle, AgentTurnState, DEFAULT_READLINE_HISTORY_LIMIT,
    ReadlineOutcome, ReadlinePromptKind, Result, RuntimeAgentShellDisplayOutput,
    RuntimeSessionService, RuntimeSideEffect, SelectorCandidate, SelectorCandidateKind,
    SelectorExtraCandidate, SelectorSurface, TerminalClientLoopAction,
    agent_display_lines_are_error, agent_display_lines_are_low_level_status,
    agent_prompt_error_display_lines, agent_shell_mcp_display_state_name, current_unix_millis,
    default_runtime_agent_prompt_input, runtime_agent_shell_display_output,
    runtime_agent_shell_visibility,
};
use crate::runtime::service_state::{
    AgentPromptSelectorSource, RuntimeLiveOverlaySource, RuntimeRecordBrowserOverlayState,
};
use mez_mux::readline::{ReadlineDecodedInput, ReadlineHistoryEntry, readline_input_is_ctrl_v};
use std::sync::mpsc::TryRecvError;

#[cfg(test)]
mod shared_skills;

#[cfg(test)]
mod shared_macros;

/// Bounded status notice for the primary prompt discarding a rejected payload.
///
/// Closing the prompt drops its decoder, so the notice names that action. It
/// never echoes discarded payload text, so a malformed paste cannot print
/// attacker-chosen content into the status bar.
const PRIMARY_PROMPT_PASTE_DISCARDED_NOTICE: &str =
    "readline: discarded paste payload; Esc closes the prompt to resume input";

/// Bounded status notice for the agent prompt discarding a rejected payload.
///
/// An active turn consumes the first Escape as an interrupt, so the notice names
/// the idle-prompt reset the operator needs to reach.
const AGENT_PROMPT_PASTE_DISCARDED_NOTICE: &str =
    "readline: discarded paste payload; Esc resumes input when no task is running";

impl RuntimeSessionService {
    /// Runs the apply primary prompt terminal action operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    pub(super) fn apply_primary_prompt_terminal_action(
        &mut self,
        primary_client_id: &mez_core::ids::ClientId,
        action: &TerminalClientLoopAction,
        queue_for_adapter: bool,
    ) -> Result<bool> {
        match action {
            TerminalClientLoopAction::ForwardToPane(input) => {
                self.apply_primary_prompt_input(primary_client_id, input, queue_for_adapter)
            }
            TerminalClientLoopAction::ForwardMouseToPane { .. }
            | TerminalClientLoopAction::ExecuteMux(_)
            | TerminalClientLoopAction::ExecuteCommand(_)
            | TerminalClientLoopAction::HandleMouse(_)
            | TerminalClientLoopAction::HandleCopyMode(_)
            | TerminalClientLoopAction::EnterPrefixKeyMode
            | TerminalClientLoopAction::ReportUnboundPrefix(_) => Ok(false),
        }
    }

    /// Runs the apply primary prompt input operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    pub(crate) fn apply_primary_prompt_input(
        &mut self,
        primary_client_id: &mez_core::ids::ClientId,
        input: &[u8],
        queue_for_adapter: bool,
    ) -> Result<bool> {
        if input == b"\x1b" {
            if self
                .presentation
                .primary_prompt_input
                .as_ref()
                .is_some_and(|prompt_input| prompt_input.prompt.reverse_search_active())
            {
                // Let the prompt consume Escape to cancel incremental search.
            } else {
                if self.presentation.primary_prompt_input.take().is_some() {
                    return Ok(true);
                }
                return Ok(false);
            }
        }
        if input == b"\x0c" {
            if self.presentation.primary_prompt_input.is_some() {
                let pane_id = self.active_pane_id()?;
                self.clear_copy_state_for_presented_surface(&pane_id);
                if let Some(screen) = self.presented_pane_screen_mut(&pane_id) {
                    screen.clear_visible_into_history();
                }
                return Ok(true);
            }
            return Ok(false);
        }
        let selector_extra_candidates = self.runtime_command_selector_extra_candidates();
        let selector_working_directory = self
            .active_pane_id()
            .ok()
            .and_then(|pane_id| self.pane_current_working_directory(&pane_id));
        let Some(prompt_input) = self.presentation.primary_prompt_input.as_mut() else {
            return Ok(false);
        };
        if prompt_input.prompt.kind == ReadlinePromptKind::Command {
            prompt_input
                .prompt
                .set_selector_extra_candidates(selector_extra_candidates);
            prompt_input
                .prompt
                .set_selector_working_directory(selector_working_directory);
        }
        let outcomes = if input == b"\x1b" && prompt_input.prompt.reverse_search_active() {
            vec![prompt_input.prompt.apply_terminal_input(input)?]
        } else {
            prompt_input
                .decoder
                .apply_to_prompt(&mut prompt_input.prompt, input)?
        };
        // The decoder's one-shot rejection report covers a payload whose closing
        // delimiter resolved discard framing inside this same read, and the pending
        // state keeps the notice visible while later bytes are still discarded.
        let paste_discarded = prompt_input.decoder.take_bracketed_paste_rejection()
            || prompt_input
                .decoder
                .bracketed_paste_resynchronization_pending();
        // A rejected payload discards the bytes that follow it until the closing
        // delimiter, and closing the prompt drops the decoder, which is this
        // surface's trusted reset.
        let prompt_kind = prompt_input.prompt.kind;
        let mut changed = false;
        if paste_discarded {
            self.show_primary_notice_overlay(vec![
                PRIMARY_PROMPT_PASTE_DISCARDED_NOTICE.to_string(),
            ])?;
        }
        for outcome in outcomes {
            match outcome {
                ReadlineOutcome::Submitted(command) => {
                    self.presentation.primary_prompt_input = None;
                    changed = true;
                    if !command.trim().is_empty() {
                        if prompt_kind == ReadlinePromptKind::Command {
                            self.remember_primary_command_prompt_submission(
                                ReadlineHistoryEntry::literal(command.clone()),
                                queue_for_adapter,
                            )?;
                        }
                        match self.execute_and_present_terminal_command(primary_client_id, &command)
                        {
                            Ok(_) => {}
                            Err(error) => {
                                self.show_primary_display_overlay(vec![format!(
                                    "error: {error} - press Esc to return"
                                )])?;
                            }
                        }
                    }
                    return Ok(changed);
                }
                ReadlineOutcome::SubmittedWithDisplay {
                    text: command,
                    collapsed_paste_ranges,
                    ..
                } => {
                    self.presentation.primary_prompt_input = None;
                    changed = true;
                    if !command.trim().is_empty() {
                        if prompt_kind == ReadlinePromptKind::Command {
                            self.remember_primary_command_prompt_submission(
                                ReadlineHistoryEntry {
                                    text: command.clone(),
                                    collapsed_paste_ranges,
                                },
                                queue_for_adapter,
                            )?;
                        }
                        match self.execute_and_present_terminal_command(primary_client_id, &command)
                        {
                            Ok(_) => {}
                            Err(error) => {
                                self.show_primary_display_overlay(vec![format!(
                                    "error: {error} - press Esc to return"
                                )])?;
                            }
                        }
                    }
                    return Ok(changed);
                }
                ReadlineOutcome::Cancelled | ReadlineOutcome::Eof => {
                    self.presentation.primary_prompt_input = None;
                    return Ok(true);
                }
                ReadlineOutcome::Edited => changed = true,
                ReadlineOutcome::Noop => {}
            }
        }
        Ok(changed)
    }

    /// Retains one submitted `Ctrl+A :` command for future readline history
    /// navigation and reverse search.
    fn remember_primary_command_prompt_submission(
        &mut self,
        command: ReadlineHistoryEntry,
        queue_for_adapter: bool,
    ) -> Result<()> {
        if command.text.trim().is_empty() {
            return Ok(());
        }
        if let Some(previous) = self.presentation.primary_command_prompt_history.last_mut()
            && previous.text == command.text
        {
            *previous = command.clone();
        } else {
            self.presentation
                .primary_command_prompt_history
                .push(command.clone());
            while self.presentation.primary_command_prompt_history.len()
                > DEFAULT_READLINE_HISTORY_LIMIT
            {
                self.presentation.primary_command_prompt_history.remove(0);
            }
        }
        let Some(store) = self.persistence.cloned_transcript_store() else {
            return Ok(());
        };
        if queue_for_adapter {
            self.persistence
                .queue_transcript(RuntimeSideEffect::PersistCommandPromptHistory {
                    path: store.command_prompt_history_file(),
                    store,
                    command,
                });
            return Ok(());
        }
        let _ = store.append_structured_command_prompt_history(&command)?;
        Ok(())
    }

    /// Reloads persisted primary command prompt history into the live prompt
    /// cache.
    pub(super) fn reload_primary_command_prompt_history(&mut self) -> Result<()> {
        let Some(store) = self.persistence.transcript_store() else {
            return Ok(());
        };
        self.presentation.primary_command_prompt_history =
            store.structured_command_prompt_history()?;
        Ok(())
    }

    /// Applies attached agent prompt input to an explicit pane.
    ///
    /// This is used by the ordinary focused-pane input path and by mouse
    /// paste routing, where the click can intentionally target a different
    /// pane-local prompt before bytes are decoded by readline.
    pub(crate) fn apply_attached_agent_prompt_input_for_pane(
        &mut self,
        primary_client_id: &mez_core::ids::ClientId,
        pane_id: &str,
        input: &[u8],
    ) -> Result<bool> {
        self.apply_attached_agent_prompt_input_for_pane_inner(
            primary_client_id,
            pane_id,
            input,
            false,
        )
    }

    /// Applies agent prompt input with the attached-terminal worker handoff policy.
    /// Pending native navigation permits editing so split-packet `/stop` can
    /// reach its existing command guard. Other command families retain their
    /// composer lock; navigation still rejects new prompts and mutations.
    pub(super) fn apply_attached_agent_prompt_input_for_pane_inner(
        &mut self,
        primary_client_id: &mez_core::ids::ClientId,
        pane_id: &str,
        input: &[u8],
        queue_external_effects_for_adapter: bool,
    ) -> Result<bool> {
        if input.is_empty() {
            return Ok(false);
        }
        self.clear_draft_selection(pane_id);
        let navigating = self.native_directory_command_is_pending(pane_id);
        if self.agent_command_is_active(pane_id) && !navigating {
            self.show_primary_error_overlay(vec![
                "command is still running in this pane".to_string(),
            ])?;
            return Ok(true);
        }
        if self.defer_agent_prompt_input_for_pending_clipboard(pane_id, input) {
            return Ok(true);
        }
        if input == b"\x1b" {
            self.clear_agent_prompt_pending_ctrl_c_exit(pane_id);
            if self.agent_shell_pane_has_active_turn(pane_id) || navigating {
                return self.apply_agent_prompt_interrupt_or_exit(primary_client_id, pane_id);
            }
        }
        if input == b"\x1b"
            && self
                .presentation
                .agent_prompt_inputs
                .get(pane_id)
                .is_some_and(|state| state.decoder.bracketed_paste_resynchronization_pending())
        {
            // Escape at an idle agent prompt otherwise clears the draft, so the
            // discard reset takes precedence while a rejected payload is being
            // discarded: the discarded bytes are dropped rather than replayed,
            // and ordinary decoding resumes immediately. An active turn still
            // handles Escape as an interrupt first.
            if let Some(state) = self.presentation.agent_prompt_inputs.get_mut(pane_id) {
                state.decoder.abandon_bracketed_paste_framing();
            }
            self.show_primary_notice_overlay(vec![
                AGENT_PROMPT_PASTE_DISCARDED_NOTICE.to_string(),
            ])?;
            return Ok(true);
        }
        if input == b"\x0c" {
            self.clear_agent_prompt_pending_ctrl_c_exit(pane_id);
            self.clear_agent_shell_terminal_view(pane_id)?;
            return Ok(true);
        }
        if input != b"\x03" {
            self.clear_agent_prompt_pending_ctrl_c_exit(pane_id);
        }
        self.initialize_interactive_agent_prompt(pane_id);
        self.poll_agent_prompt_selector_extra_candidates_refresh(pane_id);
        self.initialize_agent_prompt_in_memory_selector_candidates(pane_id);
        let selector_working_directory = self.agent_effective_working_directory(pane_id);
        let prompt_body_columns = self
            .agent_prompt_editable_body_width(pane_id)
            .unwrap_or(1)
            .max(1);

        let decoded_input = if input == b"\x1b" {
            Vec::new()
        } else {
            let state = self
                .presentation
                .agent_prompt_inputs
                .entry(pane_id.to_string())
                .or_insert_with(|| default_runtime_agent_prompt_input().into());
            state.decoder.decode(input)?
        };
        let mut clipboard_requested = false;
        let mut deferred_clipboard_input = Vec::new();
        let mut prompt_input = Vec::with_capacity(decoded_input.len());
        for decoded in decoded_input {
            if clipboard_requested {
                decoded.append_terminal_bytes(&mut deferred_clipboard_input);
                continue;
            }
            match decoded {
                ReadlineDecodedInput::Sequence(sequence) if readline_input_is_ctrl_v(&sequence) => {
                    self.queue_host_clipboard_paste(
                        crate::runtime::HostClipboardPasteTarget::AgentPrompt {
                            client_id: primary_client_id.clone(),
                            pane_id: pane_id.to_string(),
                            deferred_input: Vec::new(),
                        },
                    );
                    clipboard_requested = true;
                }
                decoded => prompt_input.push(decoded),
            }
        }
        if clipboard_requested && !deferred_clipboard_input.is_empty() {
            self.defer_agent_prompt_input_for_pending_clipboard(pane_id, &deferred_clipboard_input);
        }
        let mut paste_discarded = false;
        let outcomes = {
            let state = self
                .presentation
                .agent_prompt_inputs
                .entry(pane_id.to_string())
                .or_insert_with(|| default_runtime_agent_prompt_input().into());
            state.prompt.set_prompt_body_columns(prompt_body_columns);
            state
                .prompt
                .set_selector_working_directory(selector_working_directory);
            if input == b"\x1b" {
                vec![state.prompt.apply_terminal_input(input)?]
            } else {
                let mut outcomes = Vec::new();
                for decoded in prompt_input {
                    outcomes.push(
                        crate::ui::readline::ReadlineInputDecoder::apply_decoded_to_prompt(
                            &mut state.prompt,
                            decoded,
                        )?,
                    );
                }
                // A rejected payload discards the bytes that follow it until the
                // closing delimiter, so the pane says why input is being ignored
                // and names the reset instead of swallowing keystrokes. The
                // decoder's one-shot report covers a rejection whose delimiter
                // arrived in this same batch, and the pending state keeps the
                // notice visible while later bytes are still discarded.
                paste_discarded |= state.decoder.take_bracketed_paste_rejection();
                paste_discarded |= state.decoder.bracketed_paste_resynchronization_pending();
                outcomes
            }
        };
        if paste_discarded {
            self.show_primary_notice_overlay(vec![
                AGENT_PROMPT_PASTE_DISCARDED_NOTICE.to_string(),
            ])?;
        }

        let mut changed = clipboard_requested;
        for outcome in outcomes {
            match outcome {
                ReadlineOutcome::Submitted(command) => {
                    changed = true;
                    if command.trim().is_empty() {
                        continue;
                    }
                    if let Some(refresh) = self.prepare_agent_prompt_provider_info_refresh(
                        primary_client_id,
                        pane_id,
                        &command,
                    )? {
                        self.presentation
                            .pending_agent_prompt_provider_info_refreshes
                            .push(refresh);
                        continue;
                    }
                    let mut capture = self.prepare_agent_prompt_command_capture(
                        primary_client_id,
                        pane_id,
                        &command,
                        queue_external_effects_for_adapter,
                    );
                    let body =
                        match if queue_external_effects_for_adapter || capture.browser_requested {
                            self.execute_attached_agent_shell_command(
                                primary_client_id,
                                pane_id,
                                &command,
                                &mut capture,
                            )
                        } else {
                            self.execute_agent_shell_command(primary_client_id, &command)
                        } {
                            Ok(body) => body,
                            Err(error) => {
                                self.show_primary_error_overlay(agent_prompt_error_display_lines(
                                    &error,
                                ))?;
                                continue;
                            }
                        };
                    match runtime_agent_shell_display_output(
                        &body,
                        &self.presentation.settings.ui_theme,
                        usize::from(self.session.authoritative_size.columns),
                        self.presentation.settings.terminal_agent_wrap_column_cap,
                    ) {
                        Ok(display_output) => {
                            self.present_captured_agent_prompt_display_output(
                                primary_client_id,
                                pane_id,
                                capture,
                                display_output,
                            )?;
                        }
                        Err(error) => {
                            self.show_primary_error_overlay(agent_prompt_error_display_lines(
                                &error,
                            ))?;
                        }
                    }
                    if runtime_agent_shell_visibility(&body).as_deref() == Some("hidden") {
                        self.remove_agent_prompt_input(pane_id);
                    }
                }
                ReadlineOutcome::SubmittedWithDisplay {
                    text,
                    display,
                    collapsed_paste_ranges,
                } => {
                    changed = true;
                    if text.trim().is_empty() {
                        continue;
                    }
                    let mut capture = self.prepare_agent_prompt_command_capture(
                        primary_client_id,
                        pane_id,
                        &text,
                        queue_external_effects_for_adapter,
                    );
                    let body =
                        match if queue_external_effects_for_adapter || capture.browser_requested {
                            self.execute_attached_agent_shell_command_with_display(
                                primary_client_id,
                                pane_id,
                                &text,
                                &display,
                                &collapsed_paste_ranges,
                                &mut capture,
                            )
                        } else {
                            self.execute_agent_shell_command_with_display(
                                primary_client_id,
                                &text,
                                &display,
                                &collapsed_paste_ranges,
                            )
                        } {
                            Ok(body) => body,
                            Err(error) => {
                                self.show_primary_error_overlay(agent_prompt_error_display_lines(
                                    &error,
                                ))?;
                                continue;
                            }
                        };
                    match runtime_agent_shell_display_output(
                        &body,
                        &self.presentation.settings.ui_theme,
                        usize::from(self.session.authoritative_size.columns),
                        self.presentation.settings.terminal_agent_wrap_column_cap,
                    ) {
                        Ok(display_output) => {
                            self.present_captured_agent_prompt_display_output(
                                primary_client_id,
                                pane_id,
                                capture,
                                display_output,
                            )?;
                        }
                        Err(error) => {
                            self.show_primary_error_overlay(agent_prompt_error_display_lines(
                                &error,
                            ))?;
                        }
                    }
                    if runtime_agent_shell_visibility(&body).as_deref() == Some("hidden") {
                        self.remove_agent_prompt_input(pane_id);
                    }
                }
                ReadlineOutcome::Cancelled => {
                    changed = self.apply_agent_prompt_ctrl_c_interrupt_or_confirm_exit(
                        primary_client_id,
                        pane_id,
                    )?;
                }
                ReadlineOutcome::Eof => {
                    changed = true;
                    let _ = self.execute_agent_shell_command(primary_client_id, "/exit")?;
                    self.remove_agent_prompt_input(pane_id);
                }
                ReadlineOutcome::Edited => changed = true,
                ReadlineOutcome::Noop => {}
            }
        }
        Ok(changed)
    }

    /// Clears any pending idle Ctrl+C exit confirmation for one agent prompt.
    fn clear_agent_prompt_pending_ctrl_c_exit(&mut self, pane_id: &str) {
        if let Some(state) = self.presentation.agent_prompt_inputs.get_mut(pane_id) {
            state.pending_ctrl_c_exit_at_unix_ms = None;
        }
    }

    /// Applies the interrupt/exit contract for pane-local agent prompts.
    ///
    /// Ctrl+C confirmation and EOF exits share this helper so active work is
    /// stopped consistently before the pane-local prompt is hidden.
    fn apply_agent_prompt_interrupt_or_exit(
        &mut self,
        primary_client_id: &mez_core::ids::ClientId,
        pane_id: &str,
    ) -> Result<bool> {
        let navigating = self.native_directory_command_is_pending(pane_id);
        let command = if self.agent_shell_pane_has_active_turn(pane_id) || navigating {
            "/stop"
        } else {
            "/exit"
        };
        let body = if navigating {
            // Targeted prompt input may belong to an unfocused pane. The
            // allowlisted exact-pane Stop route cannot cancel another owner.
            self.execute_agent_shell_command_for_pane(primary_client_id, pane_id, command)?
        } else {
            self.execute_agent_shell_command(primary_client_id, command)?
        };
        match runtime_agent_shell_display_output(
            &body,
            &self.presentation.settings.ui_theme,
            usize::from(self.session.authoritative_size.columns),
            self.presentation.settings.terminal_agent_wrap_column_cap,
        ) {
            Ok(display_output) => self.set_agent_prompt_display_output(pane_id, display_output)?,
            Err(error) => {
                self.show_primary_error_overlay(agent_prompt_error_display_lines(&error))?
            }
        }
        if runtime_agent_shell_visibility(&body).as_deref() == Some("hidden") {
            self.remove_agent_prompt_input(pane_id);
        }
        Ok(true)
    }

    /// Applies the Ctrl+C interrupt or double-confirm idle exit contract.
    fn apply_agent_prompt_ctrl_c_interrupt_or_confirm_exit(
        &mut self,
        primary_client_id: &mez_core::ids::ClientId,
        pane_id: &str,
    ) -> Result<bool> {
        const CTRL_C_EXIT_CONFIRM_WINDOW_MS: u64 = 3_000;
        if self.agent_shell_pane_has_active_turn(pane_id)
            || self.native_directory_command_is_pending(pane_id)
        {
            self.clear_agent_prompt_pending_ctrl_c_exit(pane_id);
            return self.apply_agent_prompt_interrupt_or_exit(primary_client_id, pane_id);
        }

        if let Some(state) = self.presentation.agent_prompt_inputs.get_mut(pane_id)
            && !state.prompt.buffer.line().is_empty()
        {
            state.prompt.buffer.set_line("");
            state.pending_ctrl_c_exit_at_unix_ms = None;
            state.display_lines.clear();
            return Ok(true);
        }

        let now = current_unix_millis();
        let confirmed = {
            let state = self
                .presentation
                .agent_prompt_inputs
                .entry(pane_id.to_string())
                .or_insert_with(|| default_runtime_agent_prompt_input().into());
            state
                .pending_ctrl_c_exit_at_unix_ms
                .is_some_and(|started| now.saturating_sub(started) <= CTRL_C_EXIT_CONFIRM_WINDOW_MS)
        };
        if confirmed {
            self.clear_agent_prompt_pending_ctrl_c_exit(pane_id);
            return self.apply_agent_prompt_interrupt_or_exit(primary_client_id, pane_id);
        }

        if let Some(state) = self.presentation.agent_prompt_inputs.get_mut(pane_id) {
            state.pending_ctrl_c_exit_at_unix_ms = Some(now);
        }
        self.show_primary_notice_overlay(vec![
            "press ctrl-c again within 3s to exit agent mode".to_string(),
        ])?;
        Ok(true)
    }

    /// Reports whether a pane-local agent shell currently owns a live turn.
    pub(crate) fn agent_shell_pane_has_live_turn(&self, pane_id: &str) -> bool {
        self.agent_shell_store()
            .get(pane_id)
            .and_then(|session| session.running_turn_id.as_deref())
            .is_some()
            || self.agent_turn_ledger().turns().iter().any(|turn| {
                turn.pane_id == pane_id
                    && matches!(
                        turn.state,
                        AgentTurnState::Queued | AgentTurnState::Running | AgentTurnState::Blocked
                    )
            })
    }

    /// Reports whether a pane-local agent shell currently owns interruptible work.
    pub(crate) fn agent_shell_pane_has_active_turn(&self, pane_id: &str) -> bool {
        self.agent_shell_pane_has_live_turn(pane_id) || self.agent_is_compacting(pane_id)
    }

    /// Builds dynamic primary command prompt selector candidates.
    pub(super) fn runtime_command_selector_extra_candidates(&self) -> Vec<SelectorExtraCandidate> {
        crate::runtime::runtime_effective_config_value(self.integration.config_layers())
            .ok()
            .and_then(|root| {
                root.get("key_presets")
                    .and_then(serde_json::Value::as_object)
                    .cloned()
            })
            .into_iter()
            .flat_map(|presets| presets.into_iter().map(|(name, _)| name))
            .map(|name| {
                SelectorExtraCandidate::new(
                    SelectorSurface::MezzanineCommand,
                    "set-key-preset",
                    SelectorCandidate::new(name, SelectorCandidateKind::Value, true)
                        .with_detail("configured key preset"),
                )
            })
            .collect()
    }

    /// Installs selector candidates that require no filesystem or database I/O.
    ///
    /// This fallback keeps direct prompt construction usable in tests and
    /// synchronous adapters that do not pass through agent-mode entry. It is
    /// safe on the input path because personalities and MCP server summaries
    /// are copied from runtime-owned in-memory registries only.
    fn initialize_agent_prompt_in_memory_selector_candidates(&mut self, pane_id: &str) {
        if self
            .presentation
            .agent_prompt_inputs
            .get(pane_id)
            .is_some_and(|state| state.selector_extra_candidates_initialized)
        {
            return;
        }
        let candidates = self.runtime_agent_in_memory_selector_extra_candidates();
        let state = self
            .presentation
            .agent_prompt_inputs
            .entry(pane_id.to_string())
            .or_insert_with(|| default_runtime_agent_prompt_input().into());
        state.prompt.set_selector_extra_candidates(candidates);
        state.selector_extra_candidates_initialized = true;
    }

    /// Builds selector candidates from runtime-owned in-memory configuration.
    fn runtime_agent_in_memory_selector_extra_candidates(&self) -> Vec<SelectorExtraCandidate> {
        let mut candidates = self
            .integration
            .agent_personality_profiles()
            .iter()
            .map(|(profile_id, profile)| {
                SelectorExtraCandidate::new(
                    SelectorSurface::AgentCommand,
                    "personality",
                    SelectorCandidate::new(profile_id.clone(), SelectorCandidateKind::Value, true)
                        .with_detail(
                            profile
                                .name
                                .clone()
                                .unwrap_or_else(|| "personality profile".to_string()),
                        ),
                )
            })
            .collect::<Vec<_>>();
        candidates.extend(
            self.mcp_registry()
                .list_servers()
                .into_iter()
                .flat_map(|server| {
                    let detail = agent_shell_mcp_display_state_name(
                        server.configured.enabled,
                        server.status,
                    );
                    let list_candidate = SelectorCandidate::new(
                        server.configured.id.clone(),
                        SelectorCandidateKind::Value,
                        true,
                    )
                    .with_detail(detail);
                    let prompt_candidate = SelectorCandidate::new(
                        format!("@{}", server.configured.id),
                        SelectorCandidateKind::Value,
                        true,
                    )
                    .with_detail(detail);
                    [
                        SelectorExtraCandidate::new(
                            SelectorSurface::AgentCommand,
                            "list-mcp",
                            list_candidate,
                        ),
                        SelectorExtraCandidate::new(
                            SelectorSurface::AgentCommand,
                            "@",
                            prompt_candidate,
                        ),
                    ]
                }),
        );
        candidates
    }

    /// Starts one pane-scoped selector refresh without blocking prompt input.
    ///
    /// Actor-owned configuration is copied before the worker starts. Filesystem
    /// traversal, SQLite access, and transcript enumeration then run entirely
    /// on the worker, while duplicate requests for the same generation are
    /// suppressed.
    pub(crate) fn request_agent_prompt_selector_extra_candidates_refresh(&mut self, pane_id: &str) {
        let Some(client_id) = self.presentation.projected_client_id.clone() else {
            return;
        };
        let refresh_key = (client_id, pane_id.to_string());
        let source = self.agent_prompt_selector_source(pane_id);
        let state = self
            .presentation
            .agent_prompt_inputs
            .entry(pane_id.to_string())
            .or_insert_with(|| default_runtime_agent_prompt_input().into());
        if state.selector_source.as_ref() != Some(&source) {
            // Discard both a stale result channel and the previous catalog;
            // a changed workspace may no longer be trusted. Do not touch draft
            // or decoder state when only the selector source changes.
            state.selector_source = Some(source);
            state.selector_extra_candidates_generation =
                state.selector_extra_candidates_generation.saturating_add(1);
            state.selector_extra_candidates_loaded = false;
            state.selector_extra_candidates_initialized = false;
            self.presentation
                .agent_prompt_selector_refreshes
                .remove(&refresh_key);
        }
        if state.selector_extra_candidates_loaded {
            return;
        }
        let generation = state.selector_extra_candidates_generation;
        let saturation = state.selector_saturation;
        if self
            .presentation
            .agent_prompt_selector_refreshes
            .get(&refresh_key)
            .is_some_and(|refresh| refresh.generation == generation)
        {
            return;
        }

        // Sample before attempting submission so a concurrent dequeue after a
        // full-queue result cannot be lost. Skip snapshot construction entirely
        // when neither the editor source nor the worker queue has progressed.
        let dequeue_generation = self
            .agent_prompt_selector_refresh_pool()
            .dequeue_generation();
        if saturation == Some((generation, dequeue_generation)) {
            return;
        }
        let candidates = self.runtime_agent_in_memory_selector_extra_candidates();
        if !self
            .presentation
            .agent_prompt_inputs
            .get(pane_id)
            .is_some_and(|state| state.selector_extra_candidates_initialized)
            && let Some(state) = self.presentation.agent_prompt_inputs.get_mut(pane_id)
        {
            state
                .prompt
                .set_selector_extra_candidates(candidates.clone());
            state.selector_extra_candidates_initialized = true;
        }
        let user_config_root = self.integration.config_root().map(ToOwned::to_owned);
        let project_root = self.trusted_skill_project_root_for_pane(pane_id);
        let issue_database_path = (crate::runtime::commands::runtime_issues_enabled(self))
            .then(|| {
                user_config_root.as_ref().map(|config_root| {
                    crate::runtime::commands::runtime_issue_database_path(self, config_root)
                })
            })
            .flatten();
        let transcript_store = self.persistence.cloned_transcript_store();
        let session_title_policy = self.agent_session_title_policy();
        let (sender, receiver) = std::sync::mpsc::sync_channel(1);
        let snapshot = super::selector_pool::RuntimeAgentSelectorRefreshSnapshot {
            candidates,
            user_config_root,
            project_root,
            issue_database_path,
            transcript_store,
            session_title_policy,
            #[cfg(test)]
            test_gate: None,
            #[cfg(test)]
            test_claimed: None,
        };
        let outcome = self.agent_prompt_selector_refresh_pool().submit(
            refresh_key.clone(),
            generation,
            snapshot,
            sender,
        );
        match outcome {
            super::selector_pool::RuntimeAgentSelectorRefreshOutcome::Queued => {
                self.presentation.agent_prompt_selector_refreshes.insert(
                    refresh_key,
                    super::RuntimeAgentSelectorCandidateRefresh {
                        generation,
                        receiver,
                    },
                );
            }
            super::selector_pool::RuntimeAgentSelectorRefreshOutcome::Saturated => {
                if let Some(state) = self.presentation.agent_prompt_inputs.get_mut(pane_id) {
                    state.selector_saturation = Some((generation, dequeue_generation));
                }
            }
            super::selector_pool::RuntimeAgentSelectorRefreshOutcome::Stopped => {
                if let Some(state) = self.presentation.agent_prompt_inputs.get_mut(pane_id)
                    && state.selector_extra_candidates_generation == generation
                {
                    state.selector_extra_candidates_loaded = true;
                }
            }
        }
    }

    /// Applies a completed selector refresh when one is immediately available.
    ///
    /// The operation never waits. Disconnected workers retain the prior prompt
    /// snapshot, and stale generations are discarded without mutating the
    /// current prompt.
    fn poll_agent_prompt_selector_extra_candidates_refresh(&mut self, pane_id: &str) -> bool {
        let Some(client_id) = self.presentation.projected_client_id.clone() else {
            return false;
        };
        let refresh_key = (client_id, pane_id.to_string());
        let completion = {
            let Some(refresh) = self
                .presentation
                .agent_prompt_selector_refreshes
                .get(&refresh_key)
            else {
                return false;
            };
            match refresh.receiver.try_recv() {
                Ok(candidates) => Some((refresh.generation, Some(candidates))),
                Err(TryRecvError::Disconnected) => Some((refresh.generation, None)),
                Err(TryRecvError::Empty) => None,
            }
        };
        let Some((generation, candidates)) = completion else {
            return false;
        };
        let source = self.agent_prompt_selector_source(pane_id);
        self.presentation
            .agent_prompt_selector_refreshes
            .remove(&refresh_key);
        let Some(state) = self.presentation.agent_prompt_inputs.get_mut(pane_id) else {
            return false;
        };
        if state.selector_extra_candidates_generation != generation
            || state.selector_source.as_ref() != Some(&source)
        {
            return false;
        }
        if let Some(candidates) = candidates {
            state.prompt.set_selector_extra_candidates(candidates);
            state.selector_extra_candidates_initialized = true;
        }
        state.selector_extra_candidates_loaded = true;
        true
    }

    pub(super) fn agent_prompt_selector_source(&self, pane_id: &str) -> AgentPromptSelectorSource {
        AgentPromptSelectorSource {
            conversation_id: self
                .agent_shell_store()
                .get(pane_id)
                .map(|s| s.session_id.clone()),
            working_directory: self.agent_effective_working_directory(pane_id),
            config_generation: self.session.config_generation,
            backing_source_epoch: self.presentation.agent_prompt_selector_source_epoch,
        }
    }

    /// Waits for one selector refresh in focused tests and applies its result.
    #[cfg(test)]
    pub(crate) fn complete_agent_prompt_selector_refresh_for_tests(&mut self, pane_id: &str) {
        for _ in 0..1_000 {
            if self.poll_agent_prompt_selector_extra_candidates_refresh(pane_id) {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        panic!("agent prompt selector refresh did not complete");
    }

    /// Installs an intentionally unresolved selector refresh for input tests.
    #[cfg(test)]
    pub(crate) fn hold_agent_prompt_selector_refresh_for_tests(
        &mut self,
        pane_id: &str,
    ) -> std::sync::mpsc::SyncSender<Vec<SelectorExtraCandidate>> {
        let client_id = self
            .presentation
            .projected_client_id
            .clone()
            .expect("agent prompt selector refresh requires an active client");
        let source = self.agent_prompt_selector_source(pane_id);
        let state = self
            .presentation
            .agent_prompt_inputs
            .entry(pane_id.to_string())
            .or_insert_with(|| default_runtime_agent_prompt_input().into());
        state.selector_source = Some(source);
        state.selector_extra_candidates_loaded = false;
        let generation = state.selector_extra_candidates_generation;
        let (sender, receiver) = std::sync::mpsc::sync_channel(1);
        self.presentation.agent_prompt_selector_refreshes.insert(
            (client_id, pane_id.to_string()),
            super::RuntimeAgentSelectorCandidateRefresh {
                generation,
                receiver,
            },
        );
        sender
    }
}

/// Builds expensive selector candidates from an immutable runtime snapshot.
///
/// This function is intentionally independent of `RuntimeSessionService` so it
/// can run on a blocking worker without touching serialized actor-owned state.
pub(super) fn runtime_agent_selector_extra_candidates_from_snapshot(
    mut candidates: Vec<SelectorExtraCandidate>,
    user_config_root: Option<std::path::PathBuf>,
    project_root: Option<std::path::PathBuf>,
    issue_database_path: Option<crate::storage::issues::IssueDatabasePath>,
    transcript_store: Option<crate::storage::transcript::AgentTranscriptStore>,
    session_title_policy: crate::session_title::SessionTitlePolicy,
) -> Vec<SelectorExtraCandidate> {
    let catalog = crate::integrations::skills::discover_skill_catalog(
        user_config_root.as_deref(),
        project_root.as_deref(),
    );
    candidates.extend(catalog.skills.into_iter().map(|skill| {
        SelectorExtraCandidate::new(
            SelectorSurface::AgentCommand,
            "$",
            SelectorCandidate::new(
                format!("${}", skill.name),
                SelectorCandidateKind::Value,
                true,
            )
            .with_detail(format!("{} ({})", skill.description, skill.source.as_str())),
        )
    }));
    let macro_catalog = crate::integrations::macros::discover_macro_catalog(
        user_config_root.as_deref(),
        project_root.as_deref(),
    );
    candidates.extend(macro_catalog.macros.into_iter().map(|macro_summary| {
        SelectorExtraCandidate::new(
            SelectorSurface::AgentCommand,
            "#",
            SelectorCandidate::new(
                format!("#{}", macro_summary.name),
                SelectorCandidateKind::Value,
                true,
            )
            .with_detail(format!(
                "{} ({}; {} steps)",
                macro_summary.description,
                macro_summary.source.as_str(),
                macro_summary.step_count
            )),
        )
    }));
    if let Some(issue_database_path) = issue_database_path {
        let store = crate::storage::issues::IssueStore::from_database_path(issue_database_path);
        candidates.extend(
            store
                .list_issue_projects()
                .unwrap_or_default()
                .into_iter()
                .flat_map(|project| {
                    ["--project", "--project-glob"]
                        .into_iter()
                        .map(move |option| {
                            SelectorExtraCandidate::after_option(
                                SelectorSurface::AgentCommand,
                                "show-issues",
                                option,
                                SelectorCandidate::new(
                                    project.clone(),
                                    SelectorCandidateKind::Value,
                                    true,
                                ),
                            )
                        })
                }),
        );
    }
    let Some(store) = transcript_store else {
        return candidates;
    };
    candidates.extend(
        store
            .root_session_completions("", 200)
            .unwrap_or_default()
            .into_iter()
            .map(|session| {
                let resolved_title = crate::session_title::resolve_saved_session_title(
                    &session,
                    session_title_policy,
                );
                let summary = session.summary;
                let detail = match session.name {
                    Some(name) => format!(
                        "{name} — {} entries, pane {}, agent {}",
                        summary.entries, summary.pane_id, summary.agent_id
                    ),
                    None => match resolved_title {
                        Some(title) => format!(
                            "{} — {} entries, pane {}, agent {}",
                            title.text, summary.entries, summary.pane_id, summary.agent_id
                        ),
                        None => format!(
                            "{} entries, pane {}, agent {}",
                            summary.entries, summary.pane_id, summary.agent_id
                        ),
                    },
                };
                SelectorExtraCandidate::new(
                    SelectorSurface::AgentCommand,
                    "resume",
                    SelectorCandidate::new(
                        summary.conversation_id.clone(),
                        SelectorCandidateKind::Value,
                        true,
                    )
                    .with_detail(detail),
                )
            }),
    );
    candidates
}

impl RuntimeSessionService {
    /// Initialize recall for this projected client's editor, without bringing
    /// over another client's editor state or walking completion catalogs inline.
    fn initialize_interactive_agent_prompt(&mut self, pane_id: &str) {
        let Some(session) = self.agent_shell_store().get(pane_id) else {
            return;
        };
        if !self
            .presentation
            .agent_prompt_inputs
            .get(pane_id)
            .is_some_and(|state| {
                state.history_conversation_id.as_deref() == Some(session.session_id.as_str())
            })
            && let Err(error) = self.reload_agent_prompt_history_for_pane(pane_id)
        {
            // Keep editing available and report the failure once in the
            // client's transient status, not in the pane or its replay log.
            self.set_agent_prompt_history_for_pane(pane_id, Vec::new());
            let _ = self.show_primary_notice_overlay(vec![format!(
                "agent: prompt history unavailable: {}",
                error.message()
            )]);
        }
        self.request_agent_prompt_selector_extra_candidates_refresh(pane_id);
    }

    /// Runs the reload agent prompt history for pane operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    pub(crate) fn reload_agent_prompt_history_for_pane(&mut self, pane_id: &str) -> Result<()> {
        let Some(session_id) = self
            .agent_shell_store()
            .get(pane_id)
            .map(|session| session.session_id.clone())
        else {
            return Ok(());
        };
        let history = match self.persistence.transcript_store() {
            Some(store) => match store.structured_prompt_history(&session_id) {
                Ok(history) => history,
                Err(error)
                    if crate::error::MezErrorKind::from(error.kind())
                        == crate::error::MezErrorKind::NotFound =>
                {
                    Vec::new()
                }
                Err(error) => return Err(error.into()),
            },
            None => Vec::new(),
        };
        self.set_agent_prompt_history_for_pane(pane_id, history);
        Ok(())
    }

    /// Replaces one pane's prompt history with previously loaded durable state.
    pub(crate) fn set_agent_prompt_history_for_pane(
        &mut self,
        pane_id: &str,
        history: Vec<ReadlineHistoryEntry>,
    ) {
        let conversation = self
            .agent_shell_store()
            .get(pane_id)
            .map(|session| session.session_id.clone());
        let state = self
            .presentation
            .agent_prompt_inputs
            .entry(pane_id.to_string())
            .or_insert_with(|| default_runtime_agent_prompt_input().into());
        state.prompt.buffer.set_structured_history(history);
        state.history_conversation_id = conversation;
    }

    /// Runs the set agent prompt display lines operation for this subsystem.
    ///
    /// The function keeps parsing, state changes, and error propagation in
    /// the owning module so callers receive typed results instead of relying
    /// on duplicated control-flow logic.
    pub(crate) fn set_agent_prompt_display_lines(
        &mut self,
        pane_id: &str,
        display_lines: Vec<String>,
    ) -> Result<()> {
        let style = if agent_display_lines_are_error(&display_lines) {
            AgentTerminalPresentationStyle::Error
        } else {
            AgentTerminalPresentationStyle::Assistant
        };
        if style == AgentTerminalPresentationStyle::Error
            || self.agent_verbose_enabled(pane_id)
            || !agent_display_lines_are_low_level_status(&display_lines)
        {
            self.append_agent_terminal_lines_to_buffer(pane_id, &display_lines, style)?;
        }
        let state = self
            .presentation
            .agent_prompt_inputs
            .entry(pane_id.to_string())
            .or_insert_with(|| default_runtime_agent_prompt_input().into());
        state.display_lines.clear();
        Ok(())
    }

    /// Applies a completed provider refresh to the prompt that submitted it.
    pub(crate) fn complete_agent_prompt_provider_info_refresh(
        &mut self,
        refresh: crate::runtime::RuntimeAgentPromptProviderInfoRefresh,
        outcome: crate::runtime::RuntimeProviderInfoRefreshOutcome,
    ) -> Result<()> {
        self.prepare_client_render(
            &refresh.primary_client_id,
            mez_mux::presentation::ClientViewRole::Primary,
        )?;
        let result = self
            .complete_agent_shell_provider_info_refresh(
                &refresh.primary_client_id,
                &refresh.input,
                outcome,
            )
            .and_then(|body| {
                self.set_agent_prompt_response_display_output_for_refresh(&refresh.pane_id, &body)
            });
        self.presentation.capture_projected_client_state();
        result
    }

    /// Renders a completed prompt refresh response at its original pane.
    fn set_agent_prompt_response_display_output_for_refresh(
        &mut self,
        pane_id: &str,
        response: &str,
    ) -> Result<()> {
        let display_output = runtime_agent_shell_display_output(
            response,
            &self.presentation.settings.ui_theme,
            usize::from(self.session.authoritative_size.columns),
            self.presentation.settings.terminal_agent_wrap_column_cap,
        )?;
        self.set_agent_prompt_display_output(pane_id, display_output)
    }

    /// Applies one deferred slash-command response body to the agent prompt.
    ///
    /// The deferred executor returns the same response body the inline path
    /// produced, so parsing it through the inline display path keeps
    /// presentation byte-identical while the store read itself stayed off the
    /// serialized actor. Stale outcomes never reach this call: the completion
    /// compares the claim generation first.
    pub(crate) fn apply_deferred_agent_shell_response_body(
        &mut self,
        pane_id: &str,
        body: &str,
    ) -> Result<()> {
        let display_output = runtime_agent_shell_display_output(
            body,
            &self.presentation.settings.ui_theme,
            usize::from(self.session.authoritative_size.columns),
            self.presentation.settings.terminal_agent_wrap_column_cap,
        )?;
        self.set_agent_prompt_display_output(pane_id, display_output)?;
        if runtime_agent_shell_visibility(body).as_deref() == Some("hidden") {
            self.remove_agent_prompt_input(pane_id);
        }
        Ok(())
    }

    /// Installs an already-resolved deferred command display projection.
    pub(crate) fn apply_deferred_agent_shell_display_output(
        &mut self,
        pane_id: &str,
        display_output: RuntimeAgentShellDisplayOutput,
        hide_prompt: bool,
    ) -> Result<()> {
        self.set_agent_prompt_display_output(pane_id, display_output)?;
        if hide_prompt {
            self.remove_agent_prompt_input(pane_id);
        }
        Ok(())
    }

    /// Appends agent shell display output using the declared content renderer.
    pub(super) fn set_agent_prompt_display_output(
        &mut self,
        pane_id: &str,
        display_output: RuntimeAgentShellDisplayOutput,
    ) -> Result<()> {
        match display_output {
            RuntimeAgentShellDisplayOutput::Suppressed => {
                let state = self
                    .presentation
                    .agent_prompt_inputs
                    .entry(pane_id.to_string())
                    .or_insert_with(|| default_runtime_agent_prompt_input().into());
                state.display_lines.clear();
            }
            RuntimeAgentShellDisplayOutput::TransientStatus(display_lines) => {
                self.show_primary_notice_overlay(display_lines)?;
                let state = self
                    .presentation
                    .agent_prompt_inputs
                    .entry(pane_id.to_string())
                    .or_insert_with(|| default_runtime_agent_prompt_input().into());
                state.display_lines.clear();
            }
            RuntimeAgentShellDisplayOutput::TransientErrorStatus(display_lines) => {
                self.show_primary_error_overlay(display_lines)?;
                let state = self
                    .presentation
                    .agent_prompt_inputs
                    .entry(pane_id.to_string())
                    .or_insert_with(|| default_runtime_agent_prompt_input().into());
                state.display_lines.clear();
            }
            RuntimeAgentShellDisplayOutput::Lines(display_lines) => {
                if agent_display_lines_are_error(&display_lines) {
                    self.show_primary_error_overlay(display_lines)?;
                } else {
                    self.show_primary_notice_overlay(display_lines)?;
                }
                let state = self
                    .presentation
                    .agent_prompt_inputs
                    .entry(pane_id.to_string())
                    .or_insert_with(|| default_runtime_agent_prompt_input().into());
                state.display_lines.clear();
            }
            RuntimeAgentShellDisplayOutput::Overlay(content) => {
                let live_source = content.live_source.clone();
                let status_owner = live_source.as_ref().and_then(|source| match source {
                    crate::runtime::service_state::RuntimeLiveOverlaySourceKind::AgentStatus {
                        pane_id,
                        ..
                    } => Some(self.status_live_owner(pane_id)),
                    _ => None,
                });
                let record_browser = content.command.as_ref().and_then(|command| {
                    let key = (pane_id.to_string(), command.clone());
                    let source = self
                        .presentation
                        .pending_record_browser_overlay_sources
                        .remove(&key);
                    let stack = self
                        .presentation
                        .pending_record_browser_overlay_stacks
                        .remove(&key)
                        .unwrap_or_default();
                    self.presentation
                        .pending_record_browser_overlays
                        .remove(&key)
                        .map(|browser| RuntimeRecordBrowserOverlayState {
                            pane_id: pane_id.to_string(),
                            command: command.clone(),
                            source,
                            browser,
                            stack,
                        })
                });
                self.show_primary_display_overlay_inner(
                    content.lines,
                    content.line_style_spans,
                    content.line_copy_texts,
                    content.actions,
                    false,
                )?;
                if let (Some(overlay), Some(record_browser)) = (
                    self.presentation.primary_display_overlay.as_mut(),
                    record_browser,
                ) {
                    overlay.record_browser = Some(record_browser);
                }
                if let (Some(overlay), Some(source)) = (
                    self.presentation.primary_display_overlay.as_mut(),
                    live_source,
                ) {
                    const LIVE_STATUS_REFRESH_INTERVAL_MS: u64 = 1_000;
                    overlay.live_source = Some(RuntimeLiveOverlaySource {
                        source,
                        status_owner,
                        refresh_interval_ms: LIVE_STATUS_REFRESH_INTERVAL_MS,
                        next_due_ms: current_unix_millis()
                            .saturating_add(LIVE_STATUS_REFRESH_INTERVAL_MS),
                    });
                }
                self.reflow_primary_record_browser_overlay();
                let state = self
                    .presentation
                    .agent_prompt_inputs
                    .entry(pane_id.to_string())
                    .or_insert_with(|| default_runtime_agent_prompt_input().into());
                state.display_lines.clear();
            }
        }
        Ok(())
    }

    /// Presents one encoded agent-shell display response through the same
    /// renderer path used by live terminal input.
    #[cfg(test)]
    pub(crate) fn set_agent_prompt_response_display_output_for_tests(
        &mut self,
        pane_id: &str,
        response: &str,
    ) -> Result<()> {
        let display_output = runtime_agent_shell_display_output(
            response,
            &self.presentation.settings.ui_theme,
            usize::from(self.session.authoritative_size.columns),
            self.presentation.settings.terminal_agent_wrap_column_cap,
        )?;
        self.set_agent_prompt_display_output(pane_id, display_output)
    }
}
