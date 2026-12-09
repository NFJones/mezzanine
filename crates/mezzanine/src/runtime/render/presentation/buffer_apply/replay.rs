//! Durable presentation reconstruction and transient restoration after resize.
//!
//! Semantic sources are replayed through the ordinary renderers on the existing
//! conversation screen. Reconstruction preserves exact transient lineage and
//! restores the prior screen and ownership maps if any replay step fails.

use super::*;

/// Order streamed sender echoes within the slots occupied by their exact
/// response. Legacy rows, receiver receipts and intervening entries keep their
/// sequence positions. Conflicting ordinals leave the whole group unchanged.
fn order_streamed_sender_echoes(entries: &mut [&AgentPresentationEntry]) {
    let mut groups = std::collections::BTreeMap::<_, Vec<_>>::new();
    for (position, &entry) in entries.iter().enumerate() {
        if entry.source_content_type.as_deref()
            != Some(AGENT_PRESENTATION_PEER_MESSAGE_CONTENT_TYPE)
        {
            continue;
        }
        let Some(turn_id) = entry.turn_id.as_deref() else {
            continue;
        };
        if let Some(source) = entry
            .source_text
            .as_deref()
            .and_then(decoded_peer_message_presentation_source)
            && source.direction == "sent"
            && let Some(order) = source.sender_order
        {
            groups
                .entry((
                    entry.conversation_id.as_str(),
                    entry.pane_id.as_str(),
                    turn_id,
                    order.response_index,
                ))
                .or_default()
                .push((position, order.action_index, entry));
        }
    }
    for mut group in groups.into_values().filter(|group| group.len() > 1) {
        let positions = group
            .iter()
            .map(|(position, _, _)| *position)
            .collect::<Vec<_>>();
        group.sort_unstable_by_key(|(_, ordinal, _)| *ordinal);
        if group.windows(2).any(|pair| pair[0].1 == pair[1].1) {
            continue;
        }
        for (position, (_, _, entry)) in positions.into_iter().zip(group) {
            entries[position] = entry;
        }
    }
}

impl RuntimeSessionService {
    /// Replays persisted presentation entries into the pane terminal buffer.
    pub(crate) fn replay_agent_presentation_entries_to_terminal_buffer(
        &mut self,
        pane_id: &str,
        entries: &[AgentPresentationEntry],
    ) -> Result<bool> {
        self.replay_agent_presentation_entries_with_peer_installations(pane_id, entries)
            .map(|(replayed, _)| replayed)
    }

    /// Returns exact received identities actually installed by this replay.
    /// Media-gated rows supply no evidence; repeated copies of one identity
    /// install once. The caller may adopt evidence only after its screen commit.
    pub(crate) fn replay_agent_presentation_entries_with_peer_installations(
        &mut self,
        pane_id: &str,
        entries: &[AgentPresentationEntry],
    ) -> Result<(bool, std::collections::BTreeSet<String>)> {
        if entries.is_empty() {
            return Ok((false, Default::default()));
        }
        let mut installed_peer_identities = std::collections::BTreeSet::new();
        self.validate_agent_presentation_replay_target(pane_id, entries)?;
        let previous_occurrence = self.presentation.occurrence_override.take();
        self.presentation
            .agent_presentation_replay_panes
            .insert(pane_id.to_string());
        let result = (|| -> Result<bool> {
            let mut sorted_entries = entries.iter().collect::<Vec<_>>();
            sorted_entries.sort_by_key(|entry| entry.sequence);
            order_streamed_sender_echoes(&mut sorted_entries);
            for entry in sorted_entries {
                if entry.source_content_type.as_deref()
                    == Some(crate::storage::transcript::fallback::CONTENT_TYPE)
                {
                    use crate::storage::transcript::fallback::{Content, Source};
                    let source = Source::decode(entry.source_text.as_deref().unwrap_or_default())?;
                    let lines = match source.content {
                        Content::Records {
                            transcript_entries,
                            records,
                        } => Self::runtime_resume_transcript_presentation(
                            &entry.conversation_id,
                            transcript_entries,
                            &Source::entries(&records)?,
                        ),
                        Content::Rows { lines } => lines,
                    };
                    self.replay_agent_transcript_fallback_to_terminal_buffer(
                        pane_id, lines, false,
                    )?;
                    continue;
                }
                self.presentation.occurrence_override = entry.source_text.as_ref().map(|_| {
                    Box::new((
                        pane_id.to_string(),
                        entry.presentation.clone().unwrap_or_else(|| {
                            mez_core::presentation::PresentationEntry {
                                id: format!("replay:{}:{}", entry.conversation_id, entry.sequence),
                                occurrence: mez_core::presentation::PresentationOccurrence::default(
                                ),
                                first_row: true,
                            }
                        }),
                    ))
                });
                if entry.source_content_type.as_deref()
                    == Some(crate::storage::transcript::steering::CONTENT_TYPE)
                {
                    let source = crate::storage::transcript::steering::Source::decode(
                        entry.source_text.as_deref().unwrap_or_default(),
                    )?;
                    if source.conversation_id != entry.conversation_id
                        || source.receipt.turn_id != entry.turn_id
                    {
                        return Err(MezError::invalid_args("steering replay ownership changed"));
                    }
                    let key = (
                        pane_id.to_string(),
                        source.conversation_id.clone(),
                        source.receipt.id.clone(),
                    );
                    self.append_settled_steering_source(pane_id, &source)?;
                    self.presentation.presented_steering_receipts.insert(key);
                    continue;
                }
                let activity = if entry.source_content_type.as_deref()
                    == Some(crate::storage::transcript::activity::ACTIVITY_CONTENT_TYPE)
                {
                    let source = crate::storage::transcript::activity::ActivitySource::decode(
                        entry.source_text.as_deref().unwrap_or_default(),
                    )?;
                    if source.conversation_id != entry.conversation_id
                        || entry.turn_id.as_deref() != Some(source.turn_id.as_str())
                    {
                        return Err(MezError::invalid_args(
                            "activity replay identity differs from presentation owner",
                        ));
                    }
                    Some(source)
                } else {
                    None
                };
                if let (Some(source_text), Some(source_content_type)) = (
                    activity
                        .as_ref()
                        .map(|source| source.preview_source.as_deref().unwrap_or(&source.source))
                        .or(entry.source_text.as_deref()),
                    activity
                        .as_ref()
                        .map(|source| source.content_type.as_str())
                        .or(entry.source_content_type.as_deref()),
                ) {
                    if source_content_type == AGENT_PRESENTATION_USER_PROMPT_CONTENT_TYPE {
                        self.append_agent_user_prompt_to_terminal_buffer(pane_id, source_text)?;
                        continue;
                    }
                    if source_content_type == AGENT_PRESENTATION_PARENT_PROMPT_CONTENT_TYPE {
                        self.append_agent_parent_prompt_to_terminal_buffer(pane_id, source_text)?;
                        continue;
                    }
                    if source_content_type == AGENT_PRESENTATION_PEER_MESSAGE_CONTENT_TYPE {
                        // A record that does not decode is dropped rather than
                        // rendered as assistant text: this content type is only
                        // ever written by the peer echo writer, so a malformed
                        // or oversized source is corrupt log state, not model
                        // output, and printing its raw bytes would invent a
                        // transcript line that never existed.
                        if let Some(encoded) = decoded_peer_message_presentation_source(source_text)
                        {
                            // Replayed peer sources use the same renderer as live
                            // presentation: normal mode admits only exact canonical
                            // plaintext, verbose mode renders every bounded raw
                            // payload, and a pre-persistence suppression leaves no
                            // presentation record for replay to resurrect.
                            if encoded.direction == "sent" {
                                let source = RuntimeStreamingMessageSource {
                                    recipient: encoded.peer.clone(),
                                    entry: None,
                                    recipient_label: encoded.peer.clone(),
                                    direct_parent: encoded.direct_parent,
                                    content_type: encoded
                                        .content_type
                                        .as_deref()
                                        .unwrap_or_default()
                                        .to_string(),
                                    text: encoded.payload.clone(),
                                    complete: true,
                                };
                                self.append_accepted_outbound_message_presentation(
                                    pane_id,
                                    encoded.action_identity.as_deref().unwrap_or_default(),
                                    &source,
                                    encoded.sender_order,
                                )?;
                            } else {
                                if encoded.direction == "received"
                                    && encoded.receive_identity.as_ref().is_some_and(|identity| {
                                        installed_peer_identities.contains(identity)
                                    })
                                {
                                    continue;
                                }
                                let installed = self
                                    .install_agent_peer_message_to_terminal_buffer(
                                        pane_id,
                                        &PeerMessagePresentation {
                                            receive_identity: encoded.receive_identity.as_deref(),
                                            peer_label: encoded.peer.as_str(),
                                            content_type: encoded.content_type.as_deref(),
                                            payload: encoded.payload.as_str(),
                                            direct_parent: encoded.direct_parent,
                                            presentation_eligible: encoded
                                                .presentation_eligible
                                                .unwrap_or(false),
                                        },
                                    )?;
                                if installed
                                    && encoded.direction == "received"
                                    && let Some(identity) = encoded.receive_identity
                                {
                                    installed_peer_identities.insert(identity);
                                }
                            }
                        }
                        continue;
                    }
                    if source_content_type == AGENT_PRESENTATION_THINKING_CONTENT_TYPE {
                        self.append_agent_thinking_text_to_terminal_buffer(pane_id, source_text)?;
                        continue;
                    }
                    if source_content_type == AGENT_PRESENTATION_MACRO_LIFECYCLE_CONTENT_TYPE
                        && let Some((macro_name, step_index, total_steps, status, is_error)) =
                            macro_lifecycle_presentation_source(source_text)
                    {
                        if is_error {
                            self.append_agent_macro_error_to_terminal_buffer(
                                pane_id,
                                &macro_name,
                                step_index.unwrap_or_default(),
                                total_steps,
                                &status,
                            )?;
                        } else {
                            self.append_agent_macro_status_to_terminal_buffer(
                                pane_id,
                                &macro_name,
                                step_index,
                                total_steps,
                                &status,
                            )?;
                        }
                        continue;
                    }
                    if source_content_type == AGENT_PRESENTATION_COMMAND_PREVIEW_CONTENT_TYPE {
                        self.append_agent_command_preview_to_terminal_buffer(pane_id, source_text)?;
                        continue;
                    }
                    if source_content_type
                        == AGENT_PRESENTATION_TRUNCATED_COMMAND_PREVIEW_CONTENT_TYPE
                    {
                        self.append_agent_command_preview_source_to_terminal_buffer(
                            pane_id,
                            source_text,
                            true,
                        )?;
                        continue;
                    }
                    if source_content_type == AGENT_PRESENTATION_ACTION_HEADER_CONTENT_TYPE {
                        let rendered_line = agent_action_execution_rendered_line(
                            source_text,
                            &self.presentation.settings.ui_theme,
                        );
                        self.append_agent_terminal_log_rendered_lines_to_buffer(
                            pane_id,
                            AgentTerminalPresentationStyle::Status,
                            &[rendered_line],
                            Some((source_text, source_content_type)),
                        )?;
                        continue;
                    }
                    if source_content_type == AGENT_PRESENTATION_STYLED_LINES_CONTENT_TYPE
                        && let Some(styled_lines) =
                            styled_agent_presentation_source_lines(source_text)
                        && !styled_lines.is_empty()
                    {
                        self.append_agent_terminal_styled_lines_to_buffer(pane_id, &styled_lines)?;
                        continue;
                    }
                    self.append_agent_assistant_content_to_terminal_buffer(
                        pane_id,
                        source_text,
                        source_content_type,
                    )?;
                    continue;
                }
                if let Some(ansi_text) = entry.ansi_text.as_deref() {
                    self.ensure_current_agent_presentation_screen(pane_id)?;
                    self.retire_agent_streaming_say_before_pane_write(pane_id)?;
                    let (conversation_id, mut screen, preview_presentation) =
                        self.agent_shell_preview_write_base(pane_id)?;
                    Self::feed_agent_terminal_screen(
                        &mut screen,
                        ansi_text.as_bytes(),
                        "replaying persisted agent presentation",
                    )?;
                    if !entry.copy_lines.is_empty() {
                        screen
                            .set_recent_normal_copy_texts(&entry.copy_lines, AGENT_COPY_SKIP_LINE);
                    }
                    self.install_agent_shell_preview_write(
                        pane_id,
                        &conversation_id,
                        screen,
                        preview_presentation,
                    )?;
                    continue;
                }
                let styled_lines = entry
                    .display_lines
                    .iter()
                    .enumerate()
                    .map(|(index, line)| {
                        let style = entry
                            .style_names
                            .get(index)
                            .and_then(|name| {
                                AgentTerminalPresentationStyle::from_persistence_name(name)
                            })
                            .unwrap_or(AgentTerminalPresentationStyle::Status);
                        (style, line.clone())
                    })
                    .collect::<Vec<_>>();
                self.append_agent_terminal_styled_lines_to_buffer(pane_id, &styled_lines)?;
                if !entry.copy_lines.is_empty()
                    && let Some(screen) = self.agent_pane_screen_mut(pane_id)
                {
                    screen.set_recent_normal_copy_texts(&entry.copy_lines, AGENT_COPY_SKIP_LINE);
                }
            }
            let state = self
                .presentation
                .agent_prompt_inputs
                .entry(pane_id.to_string())
                .or_insert_with(|| default_runtime_agent_prompt_input().into());
            state.display_lines.clear();
            Ok(true)
        })();
        self.presentation.occurrence_override = previous_occurrence;
        self.presentation
            .agent_presentation_replay_panes
            .remove(pane_id);
        result.map(|replayed| (replayed, installed_peer_identities))
    }

    /// Projects proven transcript rows with original record provenance. Manual
    /// resume retains its durable fallback publication; restart/worker replay
    /// does not write. Chrome is explicitly untagged rather than sampled now.
    pub(crate) fn replay_agent_transcript_fallback_to_terminal_buffer(
        &mut self,
        pane_id: &str,
        display_lines: Vec<(String, Option<mez_core::presentation::PresentationEntry>)>,
        persist: bool,
    ) -> Result<()> {
        if let Some(publish) =
            self.prepare_agent_transcript_fallback_presentation(pane_id, display_lines, persist)?
        {
            let _ = publish(self);
        }
        Ok(())
    }

    /// Reserves the optional write before rendering the fallback. Dropping the
    /// handoff abandons the unpublished reservation without issuing a write.
    /// Transactional callers invoke the handoff only after the pane binding commits.
    /// It returns true only on synchronous durable acknowledgement, not enqueue.
    pub(crate) fn prepare_agent_transcript_fallback_presentation(
        &mut self,
        pane_id: &str,
        display_lines: Vec<(String, Option<mez_core::presentation::PresentationEntry>)>,
        persist: bool,
    ) -> Result<Option<impl FnOnce(&mut Self) -> bool + use<>>> {
        let plain_lines = display_lines
            .iter()
            .map(|(line, _)| line.clone())
            .collect::<Vec<_>>();
        let style = if crate::runtime::render::presentation::text::agent_display_lines_are_error(
            &plain_lines,
        ) {
            AgentTerminalPresentationStyle::Error
        } else {
            AgentTerminalPresentationStyle::Assistant
        };
        let visible = style == AgentTerminalPresentationStyle::Error
            || self.agent_verbose_enabled(pane_id)
            || !crate::runtime::render::presentation::text::agent_display_lines_are_low_level_status(&plain_lines);
        let reservation = if persist && visible && !display_lines.is_empty() {
            let source =
                crate::storage::transcript::fallback::Source::from_rows(display_lines.clone())
                    .encode()?;
            // Outer metadata is intentionally absent: the encoded rows carry
            // every proven boundary, including explicitly untagged chrome.
            let untagged = mez_core::presentation::PresentationEntry {
                id: String::new(),
                occurrence: Default::default(),
                first_row: false,
            };
            let prepared = self.prepare_streamed_presentation(
                pane_id,
                Some(untagged),
                (
                    vec![style.persistence_name().to_string(); plain_lines.len()],
                    plain_lines,
                    Vec::new(),
                ),
                Some((&source, crate::storage::transcript::fallback::CONTENT_TYPE)),
            );
            if let Some((store, row)) = prepared {
                // A manual resume may not have a prior screen or process surface.
                // Initialize the same blank screen the first fallback line would use.
                self.ensure_current_agent_presentation_screen(pane_id)?;
                let owner = self
                    .ordinary_presentation_screen_owner(pane_id, &row.conversation_id)
                    .ok_or_else(|| {
                        MezError::invalid_state("fallback presentation screen owner changed")
                    })?;
                let reservation_owner = std::sync::Arc::new(());
                let attempt = self.persistence
                    .reserve_preview_presentation(store, owner, row, &reservation_owner)?
                    .ok_or_else(|| MezError::invalid_state("ordinary presentation persistence capacity exhausted before fallback installation"))?;
                Some((reservation_owner, attempt))
            } else {
                None
            }
        } else {
            None
        };
        let previous = self.presentation.occurrence_override.take();
        // Inner fallback replay must not clear a caller's suppression guard.
        // Per-row projections never publish; explicit typed source publishes once.
        let inserted = self
            .presentation
            .agent_presentation_replay_panes
            .insert(pane_id.to_string());
        let result: Result<()> = (|| {
            for (line, entry) in display_lines.into_iter().filter(|_| visible) {
                let entry = entry.unwrap_or(mez_core::presentation::PresentationEntry {
                    id: String::new(),
                    occurrence: Default::default(),
                    first_row: false,
                });
                self.presentation.occurrence_override =
                    Some(Box::new((pane_id.to_string(), entry)));
                self.append_agent_terminal_lines_to_buffer(pane_id, &[line], style)?;
            }
            self.presentation
                .agent_prompt_inputs
                .entry(pane_id.to_string())
                .or_insert_with(|| default_runtime_agent_prompt_input().into())
                .display_lines
                .clear();
            Ok(())
        })();
        self.presentation.occurrence_override = previous;
        if inserted {
            self.presentation
                .agent_presentation_replay_panes
                .remove(pane_id);
        }
        result?;
        Ok(reservation.map(move |(owner, attempt)| {
            move |service: &mut Self| {
                let synchronous = !service.persistence.transcript_uses_adapter();
                if service
                    .persistence
                    .publish_preview_presentation(&owner, attempt)
                    .is_err()
                {
                    service.report_failed_retained_presentation_write(attempt);
                    return false;
                }
                synchronous
            }
        }))
    }

    /// Rebuilds a resized agent pane from complete durable presentation source.
    ///
    /// The rebuild is intentionally limited to histories that contain semantic
    /// source. Snapshot-only histories retain ordinary terminal resize behavior
    /// because their saved rows cannot reproduce renderer-level layout.
    #[cfg(test)]
    pub(crate) fn rebuild_agent_presentation_after_resize(
        &mut self,
        pane_id: &str,
        size: Size,
    ) -> Result<bool> {
        if self
            .agent_pane_screen(pane_id)
            .is_some_and(TerminalScreen::normal_viewport_detached_from_history)
        {
            return Ok(false);
        }
        let Some(session) = self.agent_shell_store().get(pane_id) else {
            return Ok(false);
        };
        if session.visibility != AgentShellVisibility::Visible {
            return Ok(false);
        }
        if session.ephemeral {
            return Ok(false);
        }
        let session_id = session.session_id.clone();
        if self
            .presentation
            .agent_presentation_projection_cache
            .get(pane_id)
            .is_some_and(|(cached_session_id, projection_size)| {
                cached_session_id == &session_id && *projection_size == size
            })
        {
            return Ok(false);
        }
        let Some(store) = self.persistence.transcript_store() else {
            return Ok(false);
        };
        let entries = store.inspect_presentation(&session_id)?;
        self.rebuild_agent_presentation_after_resize_from_entries(pane_id, size, &entries)
    }

    /// Rebuilds a resized agent pane from already-decoded durable presentation source.
    pub(super) fn rebuild_agent_presentation_after_resize_from_entries(
        &mut self,
        pane_id: &str,
        size: Size,
        entries: &[AgentPresentationEntry],
    ) -> Result<bool> {
        let Some(session_id) = self
            .agent_shell_store()
            .get(pane_id)
            .map(|session| session.session_id.clone())
        else {
            return Ok(false);
        };
        if !entries.iter().any(|entry| entry.source_text.is_some()) {
            return Ok(false);
        }
        let previous_screen = self.agent_pane_screen(pane_id).cloned();
        let previous_lineage = self.agent_pane_screen_lineage(pane_id, &session_id);
        let previous_steering = self.snapshot_steering_presentation_surface(pane_id);
        // Move into this synchronous transaction, not into a provisional
        // screen setter. Failure restores the exact original source/intent.
        let previous_progress = self
            .presentation
            .action_presentation_progress
            .remove(pane_id);
        let mut rebuilt_progress = None;
        let previous_preview = self
            .presentation
            .agent_shell_output_previews
            .remove(pane_id);
        let previous_streaming = self
            .presentation
            .agent_streaming_say_presentations
            .remove(pane_id);
        let preview_to_restore = previous_preview.clone().filter(|preview| {
            preview.conversation_id == session_id
                && previous_lineage == Some(preview.installed_lineage)
        });
        let streaming_to_restore = previous_streaming.clone().filter(|streaming| {
            streaming.conversation_id == session_id
                && (streaming.layout_retired
                    || previous_lineage == Some(streaming.installed_lineage))
        });
        let rebuild_result = (|| -> Result<()> {
            let rebuilt = TerminalScreen::new_with_history_config(
                size,
                self.terminal_history_limit(),
                self.terminal_history_rotate_lines(),
            )?;
            self.set_agent_pane_screen(pane_id.to_string(), session_id.clone(), rebuilt);
            self.replay_agent_presentation_entries_to_terminal_buffer(pane_id, entries)?;
            let durable_screen = self
                .agent_screen_without_pending_steering(pane_id, &session_id)
                .ok_or_else(|| {
                    MezError::invalid_state("resized agent presentation screen disappeared")
                })?;
            let durable_lineage = self
                .agent_pane_screen_lineage(pane_id, &session_id)
                .ok_or_else(|| {
                    MezError::invalid_state("resized agent presentation lineage disappeared")
                })?;
            if let Some(mut preview) = preview_to_restore {
                for owner in std::mem::take(&mut preview.retirement_requested) {
                    preview.previews.remove(&owner);
                    preview.settled_owners.remove(&owner);
                }
                preview.retirement_refused = false;
                preview.snapshot_current =
                    std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true));
                preview.installed_lineage = durable_lineage;
                preview.baseline_screen = std::sync::Arc::new(durable_screen.clone());
                preview.transient_rows = 0;
                self.presentation
                    .agent_shell_output_previews
                    .insert(pane_id.to_string(), preview);
            }
            if let Some(mut streaming) = streaming_to_restore {
                streaming.installed_lineage = durable_lineage;
                streaming.baseline_screen = std::sync::Arc::new(durable_screen.clone());
                streaming.provider_screen = std::sync::Arc::new(durable_screen.clone());
                // The durable baseline now includes the admitted sender rows.
                streaming.admitted_outbound = None;
                streaming.projected_revision = None;
                streaming.projected_context = None;
                streaming.projected_actions = None;
                streaming.projected_rationale = None;
                streaming.projected_lineage = None;
                self.presentation
                    .agent_streaming_say_presentations
                    .insert(pane_id.to_string(), streaming);
            }
            if self
                .presentation
                .agent_shell_output_previews
                .contains_key(pane_id)
                || self
                    .presentation
                    .agent_streaming_say_presentations
                    .get(pane_id)
                    .is_some_and(|streaming| !streaming.layout_retired)
            {
                self.update_agent_streaming_screen(pane_id, &session_id, durable_screen.clone())?;
            }
            if let Some(work) = self.take_agent_streaming_say_projection_work(
                pane_id,
                self.presentation
                    .agent_streaming_say_presentations
                    .get(pane_id)
                    .map(|streaming| streaming.turn_id.as_str())
                    .unwrap_or(""),
            )? {
                let projection = Self::build_agent_streaming_say_projection(work)?;
                // Retain a current source owner even when it adds no visible
                // rows. Redraw intent is not projection acceptance.
                self.apply_agent_streaming_say_projection_outcome(projection)?
                    .require_accepted("resized streaming presentation projection was rejected")?;
            }
            if let Some(mut progress) = previous_progress
                .as_ref()
                .filter(|progress| progress.conversation_id == session_id)
                .cloned()
            {
                // The complete durable/provider/preview rebuild is a genuine
                // progress-free baseline; old transient row counts are NOT
                // rebound to it. Requested sources are pruned only on commit.
                let baseline = self
                    .agent_screen_without_pending_steering(pane_id, &session_id)
                    .ok_or_else(|| {
                        MezError::invalid_state("progress replay baseline disappeared")
                    })?;
                progress.baseline_screen = std::sync::Arc::new(baseline.clone());
                progress.projected_context = self.action_progress_projection_context(pane_id)?;
                let sections = self.render_action_progress_components(pane_id, &progress)?;
                let mut candidate = baseline;
                let (_, rows) = Self::append_action_progress_sections_to_screen(
                    &mut candidate,
                    &sections,
                    self.ui_theme(),
                )?;
                #[cfg(test)]
                if self.presentation.agent_install_failure_held {
                    return Err(MezError::invalid_state(
                        "injected held pre-install presentation failure",
                    ));
                }
                let before = self
                    .agent_pane_screen_lineage(pane_id, &session_id)
                    .ok_or_else(|| {
                        MezError::invalid_state("progress replay lineage disappeared")
                    })?;
                let installed = self
                    .update_agent_pane_screen_preserving_interaction(
                        pane_id,
                        &session_id,
                        candidate,
                    )
                    .ok_or_else(|| {
                        MezError::invalid_state("progress replay conversation changed")
                    })?;
                self.synchronize_action_progress_companion_lineage(
                    pane_id,
                    &session_id,
                    before,
                    installed,
                );
                progress.installed_lineage = installed;
                progress.transient_rows = rows;
                progress
                    .components
                    .retain(|key, _| !progress.retirement_requested.contains(key));
                progress
                    .promoted_components
                    .retain(|key, _| !progress.retirement_requested.contains(key));
                progress.retirement_requested.clear();
                progress.retirement_error = None;
                rebuilt_progress = Some(progress);
            }
            Ok(())
        })();
        if let Err(error) = rebuild_result {
            self.presentation
                .agent_shell_output_previews
                .remove(pane_id);
            self.presentation
                .agent_streaming_say_presentations
                .remove(pane_id);
            if let Some(previous) = previous_screen {
                self.set_agent_pane_screen(pane_id.to_string(), session_id.clone(), previous);
            } else {
                self.remove_agent_pane_screen(pane_id);
            }
            if let Some(mut progress) = previous_progress {
                // Only a previously owned suffix follows the exact restored
                // image. A previously stale owner remains stale after rollback.
                if progress.conversation_id == session_id
                    && previous_lineage == Some(progress.installed_lineage)
                    && let Some(lineage) = self.agent_pane_screen_lineage(pane_id, &session_id)
                {
                    progress.installed_lineage = lineage;
                }
                self.presentation
                    .action_presentation_progress
                    .insert(pane_id.to_string(), progress);
            }
            if let Some(mut preview) = previous_preview {
                if preview.conversation_id == session_id
                    && previous_lineage == Some(preview.installed_lineage)
                    && let Some(lineage) = self.agent_pane_screen_lineage(pane_id, &session_id)
                {
                    preview.installed_lineage = lineage;
                }
                preview
                    .snapshot_current
                    .store(false, std::sync::atomic::Ordering::Release);
                preview.snapshot_current =
                    std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true));
                self.presentation
                    .agent_shell_output_previews
                    .insert(pane_id.to_string(), preview);
            }
            if let Some(streaming) = previous_streaming {
                self.presentation
                    .agent_streaming_say_presentations
                    .insert(pane_id.to_string(), streaming);
            }
            self.restore_steering_presentation_surface(pane_id, previous_steering);
            return Err(error);
        }
        if let Some(previous) = previous_preview {
            previous
                .snapshot_current
                .store(false, std::sync::atomic::Ordering::Release);
        }
        if let Some(previous) = previous_progress {
            if previous.conversation_id == session_id {
                previous
                    .snapshot_current
                    .store(false, std::sync::atomic::Ordering::Release);
                let retained = rebuilt_progress.filter(|progress| {
                    !progress.components.is_empty() || !progress.promoted_components.is_empty()
                });
                self.presentation.commit_action_progress(pane_id, retained);
            } else {
                // A clean image for another conversation cannot retire this
                // source or adopt its suffix. Actual rebind owns that decision.
                self.presentation
                    .action_presentation_progress
                    .insert(pane_id.to_string(), previous);
            }
        }
        self.presentation
            .agent_presentation_projection_cache
            .insert(pane_id.to_string(), (session_id, size));
        Ok(true)
    }
}
