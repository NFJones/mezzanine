//! Retirement, promotion bookkeeping, and deferred-final streaming settlement.
//!
//! Only the exact conversation and installed screen lineage may be restored or
//! promoted. Turn cleanup revokes provisional authority without replaying rows
//! or disturbing intervening screen writes.

use super::*;

impl RuntimeSessionService {
    /// Revokes only provisional layout before an ordinary pane write. Original
    /// typed source stays inert on its bounded response owner until acceptance,
    /// rejection, a new response, failed claim, or turn/pane teardown. It cannot
    /// project or restore a screen after this transition.
    pub(super) fn retire_agent_streaming_layout(&mut self, pane_id: &str) -> Result<()> {
        let Some(mut presentation) = self
            .presentation
            .agent_streaming_say_presentations
            .remove(pane_id)
        else {
            return Ok(());
        };
        if !presentation.layout_retired {
            if self
                .agent_shell_store()
                .get(pane_id)
                .is_some_and(|session| session.session_id == presentation.conversation_id)
                && self.agent_pane_screen_lineage(pane_id, &presentation.conversation_id)
                    == Some(presentation.installed_lineage)
            {
                let result = self.update_agent_streaming_screen(
                    pane_id,
                    &presentation.conversation_id,
                    presentation.baseline_screen.as_ref().clone(),
                );
                if let Err(error) = result {
                    self.presentation
                        .agent_streaming_say_presentations
                        .insert(pane_id.to_string(), presentation);
                    return Err(error);
                }
            }
            if presentation.admitted_outbound.is_some() {
                self.presentation
                    .redispatch_pending_agent_presentation_resize(pane_id);
            }
            presentation.layout_retired = true;
            presentation.projected_revision = None;
            presentation.projected_context = None;
            presentation.projected_actions = None;
            presentation.projected_rationale = None;
            presentation.projected_lineage = None;
            self.presentation
                .agent_promoted_streaming_say_actions
                .remove(&(pane_id.to_string(), presentation.turn_id.clone()));
        }
        self.presentation
            .agent_streaming_say_presentations
            .insert(pane_id.to_string(), presentation);
        Ok(())
    }

    /// Retires one unvalidated live response and conditionally restores its baseline.
    ///
    /// The baseline is restored only while the pane still exactly matches the
    /// screen installed by this presentation. Any intervening pane mutation
    /// revokes streaming ownership and must survive retirement.
    pub(crate) fn discard_agent_streaming_say_presentation(
        &mut self,
        pane_id: &str,
        expected_turn_id: Option<&str>,
    ) -> Result<bool> {
        let Some(presentation) = self
            .presentation
            .agent_streaming_say_presentations
            .remove(pane_id)
        else {
            return Ok(false);
        };
        if expected_turn_id.is_some_and(|expected| expected != presentation.turn_id) {
            self.presentation
                .agent_streaming_say_presentations
                .insert(pane_id.to_string(), presentation);
            return Ok(false);
        }
        self.presentation
            .agent_promoted_streaming_say_actions
            .remove(&(pane_id.to_string(), presentation.turn_id.clone()));
        if presentation.layout_retired {
            // Removing inert evidence is not a live-layout rollback.
            return Ok(false);
        }
        if presentation.admitted_outbound.is_some() && !presentation.outbound_messages.is_empty() {
            self.presentation
                .redispatch_pending_agent_presentation_resize(pane_id);
        }
        if self
            .agent_shell_store()
            .get(pane_id)
            .is_some_and(|session| session.session_id == presentation.conversation_id)
            && self.agent_pane_screen_lineage(pane_id, &presentation.conversation_id)
                == Some(presentation.installed_lineage)
        {
            self.update_agent_streaming_screen(
                pane_id,
                &presentation.conversation_id,
                presentation.baseline_screen.as_ref().clone(),
            )?;
        }
        Ok(true)
    }

    /// Finalizes one live response while retaining its installed pane output.
    ///
    /// Interrupted turns have no authoritative provider completion to
    /// reconcile, but output already streamed to the user is still a useful
    /// record. Removing only the live ownership prevents later projection
    /// work from replacing the pane while preserving the installed generation
    /// in the terminal buffer.
    pub(crate) fn finalize_agent_streaming_say_presentation(
        &mut self,
        pane_id: &str,
        expected_turn_id: Option<&str>,
    ) -> Result<bool> {
        let Some(presentation) = self
            .presentation
            .agent_streaming_say_presentations
            .remove(pane_id)
        else {
            return Ok(false);
        };
        if expected_turn_id.is_some_and(|expected| expected != presentation.turn_id) {
            self.presentation
                .agent_streaming_say_presentations
                .insert(pane_id.to_string(), presentation);
            return Ok(false);
        }
        self.presentation
            .agent_promoted_streaming_say_actions
            .remove(&(pane_id.to_string(), presentation.turn_id));
        if !presentation.layout_retired
            && presentation.admitted_outbound.is_some()
            && !presentation.outbound_messages.is_empty()
        {
            self.presentation
                .redispatch_pending_agent_presentation_resize(pane_id);
        }
        Ok(true)
    }

    /// Discards every live presentation owned by one provider turn.
    pub(crate) fn discard_agent_streaming_say_presentations_for_turn(
        &mut self,
        turn_id: &str,
    ) -> Result<usize> {
        let pane_ids = self
            .presentation
            .agent_streaming_say_presentations
            .iter()
            .filter(|(_pane_id, presentation)| presentation.turn_id == turn_id)
            .map(|(pane_id, _presentation)| pane_id.clone())
            .collect::<Vec<_>>();
        let mut discarded = 0usize;
        for pane_id in pane_ids {
            if self.discard_agent_streaming_say_presentation(&pane_id, Some(turn_id))? {
                discarded = discarded.saturating_add(1);
            }
        }
        Ok(discarded)
    }

    /// Discards every provisional provider-output presentation.
    pub(crate) fn discard_all_agent_streaming_say_presentations(&mut self) -> Result<usize> {
        let pane_ids = self
            .presentation
            .agent_streaming_say_presentations
            .keys()
            .cloned()
            .collect::<Vec<_>>();
        let mut discarded = 0usize;
        for pane_id in pane_ids {
            if self.discard_agent_streaming_say_presentation(&pane_id, None)? {
                discarded = discarded.saturating_add(1);
            }
        }
        Ok(discarded)
    }

    /// Reports whether completion already promoted one streamed action in place.
    pub(crate) fn agent_streaming_say_action_is_promoted(
        &self,
        pane_id: &str,
        turn_id: &str,
        action_index: usize,
    ) -> bool {
        if action_index == STREAMED_RATIONALE_PRESENTED_MARKER {
            return false;
        }
        self.presentation
            .agent_promoted_streaming_say_actions
            .get(&(pane_id.to_string(), turn_id.to_string()))
            .is_some_and(|indices| indices.contains(&action_index))
    }

    /// Reports whether the validated batch rationale already owns visible rows.
    pub(crate) fn agent_streaming_rationale_is_promoted(
        &self,
        pane_id: &str,
        turn_id: &str,
    ) -> bool {
        self.presentation
            .agent_promoted_streaming_say_actions
            .get(&(pane_id.to_string(), turn_id.to_string()))
            .is_some_and(|indices| indices.contains(&STREAMED_RATIONALE_PRESENTED_MARKER))
    }

    /// Retires unclaimed accepted header handoffs when their turn terminates.
    pub(crate) fn clear_accepted_streaming_headers_for_turn(&mut self, turn_id: &str) {
        self.presentation
            .agent_accepted_streaming_headers
            .retain(|(_, candidate_turn_id, _), _| candidate_turn_id != turn_id);
    }

    /// Retires any provisional final component when its turn ends.
    pub(crate) fn clear_pending_final_say_previews_for_turn(&mut self, turn_id: &str) {
        self.presentation
            .agent_pending_final_say_previews
            .retain(|_, preview| preview.turn_id != turn_id);
    }

    /// Reserves all ordinary writes before the matching preview is adopted.
    /// A failed preparation drops the owner token without dispatching any row.
    pub(super) fn prepare_pending_final_say_preview<'a>(
        &mut self,
        pane_id: &str,
        turn_id: &str,
        presentation: &RuntimeStreamingSayPresentation,
        without_final_screen: TerminalScreen,
        finals: impl IntoIterator<
            Item = (
                usize,
                &'a RuntimeStreamingSayAction,
                &'a crate::runtime::render::RuntimeStreamingSayProjectedAction,
            ),
        >,
    ) -> Result<Option<crate::runtime::render::RuntimePendingFinalSayPreview>> {
        use crate::runtime::render::{RuntimePendingFinalSayPreview, RuntimePendingFinalSayWrite};
        let reservation_owner = std::sync::Arc::new(());
        let owner = self.ordinary_presentation_screen_owner(pane_id, &presentation.conversation_id);
        let mut writes = Vec::new();
        for (index, source, row) in finals {
            let previous = self.presentation.occurrence_override.take();
            self.presentation.occurrence_override = source
                .entry
                .clone()
                .map(|entry| Box::new((pane_id.to_string(), entry)));
            let prepared = self.prepare_agent_presentation_entry(
                pane_id,
                vec![row.style.clone(); row.rendered_lines.len()],
                row.rendered_lines.clone(),
                row.copy_lines.clone(),
                String::new(),
                Some((source.text.as_str(), source.content_type.as_str())),
            );
            self.presentation.occurrence_override = previous;
            let write = match prepared {
                Some((store, entry)) if Self::is_special_presentation(&entry) => {
                    RuntimePendingFinalSayWrite::Special(Box::new((store, entry)))
                }
                Some((store, entry)) => {
                    let owner = owner.ok_or_else(|| {
                        MezError::invalid_state("ordinary presentation screen owner changed")
                    })?;
                    let Some(attempt) = self.persistence.reserve_preview_presentation(
                        store,
                        owner,
                        entry,
                        &reservation_owner,
                    )?
                    else {
                        return Ok(None);
                    };
                    RuntimePendingFinalSayWrite::Ordinary(attempt)
                }
                None => RuntimePendingFinalSayWrite::NoWrite,
            };
            writes.push((index, write));
        }
        Ok(Some(RuntimePendingFinalSayPreview {
            turn_id: turn_id.to_string(),
            conversation_id: presentation.conversation_id.clone(),
            reservation_owner,
            published: Default::default(),
            finals: writes,
            installed_lineage: presentation.installed_lineage,
            without_final_screen: std::sync::Arc::new(without_final_screen),
        }))
    }

    /// No final was accepted through the preview. Restore the pre-stream screen
    /// so the validated execution can proceed through its ordinary presenter.
    pub(super) fn decline_pending_final_say_preview(
        &mut self,
        pane_id: &str,
        presentation: &RuntimeStreamingSayPresentation,
    ) -> Result<crate::runtime::render::RuntimeStreamingSayCompletionReconciliation> {
        self.update_agent_streaming_screen(
            pane_id,
            &presentation.conversation_id,
            presentation.baseline_screen.as_ref().clone(),
        )?;
        self.integration
            .runtime_metrics_mut()
            .record_agent_streaming_settlement_screen_change(false);
        Ok(Default::default())
    }

    /// Settles a still-owned final say only after runtime-visible work completes.
    /// An intervening pane write retires the preview and lets the ordinary
    /// deferred presenter append the final output at its normal boundary.
    pub(crate) fn settle_pending_final_say_preview(
        &mut self,
        pane_id: &str,
        turn_id: &str,
        completed: bool,
    ) -> Result<bool> {
        let Some(preview) = self
            .presentation
            .agent_pending_final_say_previews
            .remove(pane_id)
        else {
            return Ok(false);
        };
        if preview.is_published()
            || preview.turn_id != turn_id
            || self.agent_shell_store().get(pane_id).is_none_or(|session| {
                session.session_id != preview.conversation_id
                    || session.running_turn_id.as_deref() != Some(turn_id)
            })
            || self.agent_pane_screen_lineage(pane_id, &preview.conversation_id)
                != Some(preview.installed_lineage)
        {
            return Ok(false);
        }
        if completed {
            use crate::runtime::render::RuntimePendingFinalSayWrite;
            if preview
                .published
                .swap(true, std::sync::atomic::Ordering::AcqRel)
            {
                return Ok(false);
            }
            self.presentation
                .agent_presentation_projection_cache
                .remove(pane_id);
            self.presentation
                .invalidate_agent_presentation_replay_cache(&preview.conversation_id);
            for (action_index, write) in preview.finals {
                match write {
                    RuntimePendingFinalSayWrite::Ordinary(attempt) => {
                        if self
                            .persistence
                            .publish_preview_presentation(&preview.reservation_owner, attempt)
                            .is_err()
                        {
                            self.report_failed_retained_presentation_write(attempt);
                        }
                    }
                    RuntimePendingFinalSayWrite::Special(prepared) => {
                        let (store, entry) = *prepared;
                        self.persist_prepared_presentation(store, entry);
                    }
                    RuntimePendingFinalSayWrite::NoWrite => {}
                }
                self.presentation
                    .agent_promoted_streaming_say_actions
                    .entry((pane_id.to_string(), turn_id.to_string()))
                    .or_default()
                    .insert(action_index);
                self.integration
                    .runtime_metrics_mut()
                    .record_agent_streaming_settled_component("say");
            }
        } else {
            self.update_agent_streaming_screen(
                pane_id,
                &preview.conversation_id,
                preview.without_final_screen.as_ref().clone(),
            )?;
            self.integration
                .runtime_metrics_mut()
                .record_agent_streaming_settlement_screen_change(true);
        }
        Ok(completed)
    }
}
