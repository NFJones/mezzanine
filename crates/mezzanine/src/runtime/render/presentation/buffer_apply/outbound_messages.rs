//! Sender-side presentation acceptance and provisional message retirement.
//!
//! Message-service acceptance remains the authority for sender rows. This owner
//! shares the existing conversation screen and source renderer with replay;
//! rejected siblings are removed without erasing accepted predecessors.

use super::*;

impl RuntimeSessionService {
    /// Forces one captured revision stale at the real settlement apply boundary.
    /// Only tests can arm this seam; it never alters transport or accepted source.
    #[cfg(test)]
    pub(crate) fn reject_next_settled_outbound_projection_for_tests(&mut self) {
        self.presentation.reject_next_settled_outbound_projection = true;
    }

    /// Appends one accepted sender-side message row and retains its strict
    /// sent-only source for replay at a later geometry or theme.
    pub(super) fn append_accepted_outbound_message_presentation(
        &mut self,
        pane_id: &str,
        action_identity: &str,
        source: &RuntimeStreamingMessageSource,
        order: Option<StreamedSenderOrder>,
    ) -> Result<()> {
        let projection = streaming_outbound_message_projection_with_theme(
            source,
            self.agent_terminal_markdown_frame_width(pane_id)?,
            self.agent_terminal_markdown_terminal_width(pane_id)?,
            &self.presentation.settings.ui_theme,
        );
        let persisted_source = sent_peer_message_presentation_source(
            action_identity,
            source.recipient_label.as_str(),
            source.text.as_str(),
            source.content_type.as_str(),
            source.direct_parent,
            order,
        );
        let entry = source.entry.clone().unwrap_or_else(|| {
            self.presentation_entry(
                pane_id,
                mez_core::presentation::PresentationOccurrenceBasis::LocalAcceptance,
            )
        });
        self.with_presentation_entry(pane_id, entry, |service| {
            service.append_agent_terminal_rendered_lines_with_sources_to_buffer(
                pane_id,
                projection.style,
                &projection.rendered_lines,
                &projection.copy_lines,
                Some((
                    persisted_source.as_str(),
                    AGENT_PRESENTATION_PEER_MESSAGE_CONTENT_TYPE,
                )),
                if runtime_peer_message_presentation_is_markdown(Some(&source.content_type)) {
                    crate::host::terminal::source_copy::CopySourcePlan::WholeEntry(
                        source.text.trim_end_matches(['\r', '\n']),
                    )
                } else {
                    crate::host::terminal::source_copy::CopySourcePlan::Declared
                },
            )
        })
    }

    /// Persists an accepted sender-side source without writing another live row.
    fn persist_accepted_outbound_message_presentation(
        &mut self,
        pane_id: &str,
        action_identity: &str,
        source: &RuntimeStreamingMessageSource,
        order: StreamedSenderOrder,
    ) -> Result<()> {
        let projection = streaming_outbound_message_projection_with_theme(
            source,
            self.agent_terminal_markdown_frame_width(pane_id)?,
            self.agent_terminal_markdown_terminal_width(pane_id)?,
            &self.presentation.settings.ui_theme,
        );
        let persisted_source = sent_peer_message_presentation_source(
            action_identity,
            source.recipient_label.as_str(),
            source.text.as_str(),
            source.content_type.as_str(),
            source.direct_parent,
            Some(order),
        );
        let prepared = self.prepare_streamed_presentation(
            pane_id,
            source.entry.clone(),
            (
                vec![
                    projection.style.persistence_name().to_string();
                    projection.rendered_lines.len()
                ],
                projection
                    .rendered_lines
                    .iter()
                    .map(|line| line.display.clone())
                    .collect(),
                projection.copy_lines,
            ),
            Some((
                persisted_source.as_str(),
                AGENT_PRESENTATION_PEER_MESSAGE_CONTENT_TYPE,
            )),
        );
        // The streamed projection is already installed. Admit its exact row
        // before the caller records settlement; never send the message here.
        self.install_static_presentation(prepared, |_| Ok(()))
    }

    /// Settles one accepted model-authored outbound message presentation.
    ///
    /// Message-service acceptance is the sole authority for this sender row.
    /// An exact streamed source keeps its installed screen in place; an
    /// accepted non-streaming action appends the same rendition. Sender
    /// persistence uses ordinary custody and never changes receiver receipts.
    pub(crate) fn settle_accepted_outbound_message_preview(
        &mut self,
        pane_id: &str,
        turn_id: &str,
        action_index: usize,
        action: &AgentAction,
    ) -> Result<()> {
        let AgentActionPayload::SendMessage {
            recipient,
            content_type,
            payload,
            ..
        } = &action.payload
        else {
            return Err(MezError::invalid_args(
                "outbound message settlement requires a send_message action",
            ));
        };
        let content_type = mez_agent::normalize_maap_message_content_type(content_type);
        let direct_parent = crate::runtime::runtime_message_recipient(recipient)
            .ok()
            .is_some_and(|recipient| {
                self.runtime_outbound_recipient_is_direct_parent(
                    &format!("agent-{pane_id}"),
                    &recipient,
                )
            });
        let fallback_recipient_label = crate::runtime::runtime_message_recipient(recipient)
            .ok()
            .map(|parsed_recipient| {
                self.runtime_outbound_recipient_display_label(&parsed_recipient, recipient)
            })
            .unwrap_or_else(|| recipient.clone());
        if !runtime_peer_message_presentation_is_visible(
            self.agent_peer_message_log_mode(),
            Some(&content_type),
        ) {
            return Ok(());
        }
        let identity = (pane_id.to_string(), turn_id.to_string(), action.id.clone());
        if self
            .presentation
            .agent_settled_outbound_message_actions
            .contains(&identity)
        {
            return Ok(());
        }
        let streamed_source = self
            .presentation
            .agent_streaming_say_presentations
            .get(pane_id)
            .and_then(|presentation| {
                (presentation.turn_id == turn_id)
                    .then(|| presentation.outbound_messages.get(&action_index))
                    .flatten()
            })
            .filter(|source| {
                source.complete
                    && source.recipient == *recipient
                    && source.content_type == content_type
                    && source.text == *payload
            })
            .cloned();
        if let Some(source) = streamed_source {
            let order = StreamedSenderOrder {
                response_index: self.presentation.agent_streaming_say_presentations[pane_id]
                    .response_index,
                action_index,
            };
            if self
                .presentation
                .agent_streaming_say_presentations
                .get(pane_id)
                .is_some_and(|presentation| presentation.layout_retired)
            {
                self.append_accepted_outbound_message_presentation(
                    pane_id,
                    action.id.as_str(),
                    &source,
                    Some(order),
                )?;
            } else {
                let result = self
                    .prepare_admitted_outbound_baseline(pane_id, action_index, &source)
                    .and_then(|baseline| {
                        self.persist_accepted_outbound_message_presentation(
                            pane_id,
                            action.id.as_str(),
                            &source,
                            order,
                        )?;
                        Ok(baseline)
                    });
                match result {
                    Ok((layout, baseline)) => {
                        let presentation = self
                            .presentation
                            .agent_streaming_say_presentations
                            .get_mut(pane_id)
                            .expect("sender admission does not replace the streaming owner");
                        presentation.baseline_screen = std::sync::Arc::new(baseline);
                        presentation.admitted_outbound = Some(layout);
                        presentation.outbound_messages.remove(&action_index);
                        presentation.outbound_layout_pending = true;
                        presentation.revision = presentation.revision.wrapping_add(1);
                        presentation.projected_revision = None;
                        if presentation.outbound_messages.is_empty() {
                            self.presentation
                                .redispatch_pending_agent_presentation_resize(pane_id);
                        }
                    }
                    Err(error) => {
                        if self
                            .withdraw_unadmitted_outbound_preview(pane_id, turn_id, action_index)
                            .is_err()
                        {
                            let _ = self.append_lifecycle_event(
                                crate::runtime::EventKind::Diagnostic,
                                r#"{"diagnostic":"unadmitted sender preview withdrawal could not install; layout remains pending"}"#.to_string(),
                            );
                        }
                        return Err(error);
                    }
                }
            }
            self.presentation
                .agent_settled_outbound_message_actions
                .insert(identity);
            return Ok(());
        }
        let retained_entry = self
            .agent_turn_executions()
            .get(turn_id)
            .filter(|execution| {
                execution
                    .response
                    .action_batch
                    .as_ref()
                    .and_then(|batch| batch.actions.get(action_index))
                    == Some(action)
            })
            .map(|execution| {
                self.retained_provider_component_entry(
                    pane_id,
                    execution,
                    Some(action_index),
                    "message",
                )
            })
            .transpose()?
            .flatten();
        let source = RuntimeStreamingMessageSource {
            recipient: recipient.clone(),
            entry: Some(retained_entry.unwrap_or_else(|| {
                self.presentation_entry(
                    pane_id,
                    mez_core::presentation::PresentationOccurrenceBasis::LocalAcceptance,
                )
            })),
            recipient_label: fallback_recipient_label,
            direct_parent,
            content_type,
            text: payload.clone(),
            complete: true,
        };
        self.append_accepted_outbound_message_presentation(
            pane_id,
            action.id.as_str(),
            &source,
            None,
        )?;
        self.presentation
            .agent_settled_outbound_message_actions
            .insert(identity);
        Ok(())
    }

    /// Prepares the rollback image before admitting the row: retirement can then
    /// keep the admitted echo without projecting it again over durable replay.
    fn prepare_admitted_outbound_baseline(
        &self,
        pane_id: &str,
        action_index: usize,
        source: &RuntimeStreamingMessageSource,
    ) -> Result<(
        crate::runtime::render::RuntimeAdmittedOutboundLayout,
        TerminalScreen,
    )> {
        let owner = &self.presentation.agent_streaming_say_presentations[pane_id];
        if self.agent_pane_screen_lineage(pane_id, &owner.conversation_id)
            != Some(owner.installed_lineage)
            || self
                .agent_shell_store()
                .get(pane_id)
                .is_none_or(|session| session.session_id != owner.conversation_id)
        {
            return Err(MezError::invalid_state(
                "sender presentation screen owner changed",
            ));
        }
        let context = self.agent_streaming_say_projection_context(pane_id)?;
        let mut layout = owner.admitted_outbound.clone().unwrap_or_else(|| {
            crate::runtime::render::RuntimeAdmittedOutboundLayout {
                prefix: owner.baseline_screen.clone(),
                sources: Default::default(),
            }
        });
        layout.sources.insert(action_index, source.clone());
        let screen = Self::build_agent_streaming_say_projection(
            crate::runtime::RuntimeStreamingSayProjectionWork {
                pane_id: pane_id.to_string(),
                turn_id: owner.turn_id.clone(),
                response_index: owner.response_index,
                conversation_id: owner.conversation_id.clone(),
                revision: owner.revision,
                installed_lineage: owner.installed_lineage,
                baseline_screen: layout.prefix.clone(),
                rationale: None,
                actions: Default::default(),
                outbound_messages: layout.sources.clone(),
                shell_commands: Default::default(),
                shell_summaries: Default::default(),
                action_headers: Default::default(),
                thinking_enabled: context.thinking_enabled,
                shell_classification: context.shell_classification,
                presentation_columns: context.presentation_columns,
                frame_width: context.frame_width,
                table_width: context.table_width,
                ui_theme: context.ui_theme,
                screen_size: context.screen_size,
            },
        )?
        .screen;
        Ok((layout, screen))
    }

    pub(super) fn sender_layout_holds_resize(&self, pane_id: &str, conversation_id: &str) -> bool {
        self.presentation
            .agent_streaming_say_presentations
            .get(pane_id)
            .is_some_and(|owner| {
                !owner.layout_retired
                    && owner.conversation_id == conversation_id
                    && owner.admitted_outbound.is_some()
                    && !owner.outbound_messages.is_empty()
                    && self.agent_pane_screen_lineage(pane_id, conversation_id)
                        == Some(owner.installed_lineage)
            })
    }

    /// Withdraws only a sender row that was not admitted for presentation.
    /// Transport remains accepted; already-settled siblings stay in the baseline
    /// or the remaining projection, and stale screen generations are not replaced.
    fn withdraw_unadmitted_outbound_preview(
        &mut self,
        pane_id: &str,
        turn_id: &str,
        action_index: usize,
    ) -> Result<()> {
        let Some(presentation) = self
            .presentation
            .agent_streaming_say_presentations
            .get_mut(pane_id)
            .filter(|presentation| presentation.turn_id == turn_id && !presentation.layout_retired)
        else {
            return Ok(());
        };
        if presentation
            .outbound_messages
            .remove(&action_index)
            .is_none()
        {
            return Ok(());
        }
        presentation.revision = presentation.revision.wrapping_add(1);
        presentation.projected_revision = None;
        presentation.outbound_layout_pending = true;
        let conversation_id = presentation.conversation_id.clone();
        let lineage = presentation.installed_lineage;
        if presentation.outbound_messages.is_empty() && presentation.admitted_outbound.is_some() {
            self.presentation
                .redispatch_pending_agent_presentation_resize(pane_id);
        }
        if let Some(indices) = self
            .presentation
            .agent_promoted_streaming_say_actions
            .get_mut(&(pane_id.to_string(), turn_id.to_string()))
        {
            indices.remove(&action_index);
        }
        if self.agent_pane_screen_lineage(pane_id, &conversation_id) != Some(lineage)
            || self
                .agent_shell_store()
                .get(pane_id)
                .is_none_or(|session| session.session_id != conversation_id)
        {
            return Ok(());
        }
        if let Some(work) = self.take_agent_streaming_say_projection_work(pane_id, turn_id)? {
            let result = Self::build_agent_streaming_say_projection(work)?;
            self.apply_agent_streaming_say_projection_outcome(result)?
                .require_accepted("unadmitted outbound preview withdrawal was rejected")?;
        }
        Ok(())
    }

    /// Finalizes each completed outbound preview after all message actions settle.
    ///
    /// Rejected sources are removed before rebuilding the cumulative screen, so
    /// an accepted sibling remains visible. This remains presentation-only and
    /// does not create sender persistence. An accepted unchanged projection is
    /// successful settlement, not a delivery failure; only genuinely rejected
    /// work fails this boundary, and no outcome repeats the settled send.
    pub(crate) fn finalize_settled_outbound_message_previews(
        &mut self,
        pane_id: &str,
        turn_id: &str,
        execution: &mez_agent::AgentTurnExecution,
    ) -> Result<()> {
        let Some(presentation) = self
            .presentation
            .agent_streaming_say_presentations
            .get(pane_id)
            .filter(|presentation| presentation.turn_id == turn_id)
        else {
            return Ok(());
        };
        if presentation.outbound_messages.is_empty() && !presentation.outbound_layout_pending {
            return Ok(());
        }
        let settled = execution
            .response
            .action_batch
            .as_ref()
            .is_some_and(|batch| {
                presentation.outbound_messages.keys().all(|action_index| {
                    batch.actions.get(*action_index).is_some_and(|action| {
                        matches!(action.payload, AgentActionPayload::SendMessage { .. })
                            && execution
                                .action_results
                                .iter()
                                .any(|result| result.action_id == action.id && result.is_terminal())
                    })
                })
            });
        if !settled {
            return Ok(());
        }
        let rejected = execution
            .response
            .action_batch
            .as_ref()
            .map_or_else(Vec::new, |batch| {
                presentation
                    .outbound_messages
                    .keys()
                    .filter(|action_index| {
                        batch.actions.get(**action_index).is_some_and(|action| {
                            execution.action_results.iter().any(|result| {
                                result.action_id == action.id
                                    && result.status != mez_agent::ActionStatus::Succeeded
                            })
                        })
                    })
                    .copied()
                    .collect::<Vec<_>>()
            });
        if !rejected.is_empty() {
            let presentation = self
                .presentation
                .agent_streaming_say_presentations
                .get_mut(pane_id)
                .ok_or_else(|| {
                    MezError::invalid_state("streaming outbound presentation disappeared")
                })?;
            for action_index in rejected {
                presentation.outbound_messages.remove(&action_index);
            }
            presentation.revision = presentation.revision.wrapping_add(1);
            presentation.projected_revision = None;
        }
        let has_source = self
            .presentation
            .agent_streaming_say_presentations
            .get(pane_id)
            .is_some_and(|presentation| {
                presentation.outbound_layout_pending
                    || presentation.rationale.is_some()
                    || !presentation.actions.is_empty()
                    || !presentation.outbound_messages.is_empty()
                    || !presentation.shell_commands.is_empty()
                    || !presentation.shell_summaries.is_empty()
                    || !presentation.action_headers.is_empty()
            });
        if !has_source {
            self.discard_agent_streaming_say_presentation(pane_id, Some(turn_id))?;
            return Ok(());
        }
        #[cfg(test)]
        if self.presentation.reject_next_settled_outbound_projection
            && let Some(presentation) = self
                .presentation
                .agent_streaming_say_presentations
                .get_mut(pane_id)
        {
            presentation.projected_revision = None;
        }
        if let Some(work) = self.take_agent_streaming_say_projection_work(pane_id, turn_id)? {
            let result = Self::build_agent_streaming_say_projection(work)?;
            #[cfg(test)]
            let result = {
                let mut result = result;
                if std::mem::take(&mut self.presentation.reject_next_settled_outbound_projection) {
                    result.revision = result.revision.wrapping_add(1);
                }
                result
            };
            self.apply_agent_streaming_say_projection_outcome(result)?
                .require_accepted("settled outbound preview projection was rejected")?;
        }
        self.finalize_agent_streaming_say_presentation(pane_id, Some(turn_id))?;
        self.presentation
            .redispatch_pending_agent_presentation_resize(pane_id);
        Ok(())
    }
}
