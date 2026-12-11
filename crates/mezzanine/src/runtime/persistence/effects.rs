//! Deferred external-effect queue operations.

use super::{RuntimePersistenceComponent, RuntimeSideEffect, TerminalSize};

impl RuntimePersistenceComponent {
    /// Reports accepted transient source without extracting or cloning payloads.
    pub(crate) fn deferred_transient_effects_pending(&self) -> bool {
        !self.queued_pane_input_effects.is_empty()
            || !self.queued_pane_resize_effects.is_empty()
            || !self.queued_pane_termination_effects.is_empty()
            || !self.queued_program_hook_effects.is_empty()
    }

    /// Cancels one queued or active shell delivery for an exact process.
    pub(crate) fn queue_shell_input_cancellation(
        &mut self,
        instance: crate::runtime::PaneProcessInstance,
        delivery_id: String,
        exact_process: bool,
    ) {
        self.queued_pane_input_effects.retain(|effect| {
            !matches!(
                effect,
                RuntimeSideEffect::PaneProcessIo {
                    instance: queued_instance,
                    effect: crate::runtime::PaneProcessIoEffect::WriteShellInput { delivery },
                } if queued_instance == &instance
                    && delivery.delivery_id.as_deref() == Some(delivery_id.as_str())
                    && (!exact_process || delivery.write_failure_marker().is_some())
            )
        });
        self.queued_pane_input_effects.insert(
            0,
            RuntimeSideEffect::PaneProcessIo {
                instance,
                effect: crate::runtime::PaneProcessIoEffect::CancelShellInput {
                    delivery_id,
                    exact_process,
                },
            },
        );
    }

    /// Takes a matching cancellation that has not yet fit the actor queue.
    pub(crate) fn take_exact_shell_input_cancellation(
        &mut self,
        instance: &crate::runtime::PaneProcessInstance,
        marker: &str,
    ) -> bool {
        let before = self.queued_pane_input_effects.len();
        self.queued_pane_input_effects.retain(|queued| {
            !matches!(queued, RuntimeSideEffect::PaneProcessIo {
                instance: target,
                effect: crate::runtime::PaneProcessIoEffect::CancelShellInput {
                    delivery_id, exact_process: true,
                },
            } if target == instance && delivery_id == marker)
        });
        self.queued_pane_input_effects.len() != before
    }

    /// Queues one pane-input effect in dispatch order.
    pub(crate) fn queue_pane_input(&mut self, effect: RuntimeSideEffect) {
        let priority_pane_id = match &effect {
            RuntimeSideEffect::PaneProcessIo {
                instance,
                effect: crate::runtime::PaneProcessIoEffect::WriteShellInput { delivery },
            } if delivery.priority => Some(instance.pane_id.as_str()),
            RuntimeSideEffect::WritePaneShellInput { pane_id, delivery } if delivery.priority => {
                Some(pane_id.as_str())
            }
            _ => None,
        };
        if let Some(pane_id) = priority_pane_id {
            let insert_at = self
                .queued_pane_input_effects
                .iter()
                .position(|queued| match queued {
                    RuntimeSideEffect::PaneProcessIo { instance, .. } => {
                        instance.pane_id == pane_id
                    }
                    RuntimeSideEffect::WritePaneInput {
                        pane_id: queued_pane_id,
                        ..
                    }
                    | RuntimeSideEffect::WritePaneInputPriority {
                        pane_id: queued_pane_id,
                        ..
                    }
                    | RuntimeSideEffect::WritePaneShellInput {
                        pane_id: queued_pane_id,
                        ..
                    } => queued_pane_id == pane_id,
                    _ => false,
                })
                .unwrap_or(self.queued_pane_input_effects.len());
            self.queued_pane_input_effects.insert(insert_at, effect);
        } else {
            self.queued_pane_input_effects.push(effect);
        }
    }

    /// Queues one ordered pane observation after prior PTY output is applied.
    pub(crate) fn queue_pane_observation(&mut self, effect: RuntimeSideEffect) {
        self.queued_pane_input_effects.push(effect);
    }

    /// Replaces the queued resize for one pane.
    pub(crate) fn queue_pane_resize(
        &mut self,
        pane_id: impl Into<String>,
        effect: RuntimeSideEffect,
    ) {
        let pane_id = pane_id.into();
        if let RuntimeSideEffect::PaneProcessIo {
            effect: crate::runtime::PaneProcessIoEffect::Resize { size },
            ..
        } = &effect
        {
            self.expected_pane_resize_sizes
                .insert(pane_id.clone(), *size);
        }
        self.queued_pane_resize_effects.insert(pane_id, effect);
    }

    /// Consumes the expected async resize size when one completion arrives.
    ///
    /// Returns `false` only when a later queued resize has made this completion
    /// stale; completions without a tracked adapter request remain valid.
    pub(crate) fn accept_pane_resize_completion(
        &mut self,
        pane_id: &str,
        size: TerminalSize,
    ) -> bool {
        let Some(expected) = self.expected_pane_resize_sizes.get(pane_id) else {
            return true;
        };
        if *expected != size {
            return false;
        }
        self.expected_pane_resize_sizes.remove(pane_id);
        true
    }

    /// Replaces the queued termination for one pane.
    pub(crate) fn queue_pane_termination(
        &mut self,
        pane_id: impl Into<String>,
        effect: RuntimeSideEffect,
    ) {
        self.queued_pane_termination_effects
            .insert(pane_id.into(), effect);
    }

    /// Retains an already-requested termination or queues the supplied fallback.
    ///
    /// Pane removal normally requests termination before cleanup. Defensive
    /// cleanup can instead discover an adapter-owned process after its layout
    /// pane has already disappeared; in that case the fallback guarantees the
    /// retired worker still receives one exact-generation termination without
    /// replacing an earlier graceful-versus-force decision.
    pub(crate) fn ensure_pane_termination(
        &mut self,
        pane_id: impl Into<String>,
        effect: RuntimeSideEffect,
    ) {
        self.queued_pane_termination_effects
            .entry(pane_id.into())
            .or_insert(effect);
    }

    /// Drains input, resize, and termination effects in canonical order.
    #[cfg(test)]
    pub(crate) fn take_pane_io_effects(&mut self) -> Vec<RuntimeSideEffect> {
        self.take_pane_io_effects_up_to(usize::MAX)
    }

    /// Transfers only a fitting canonical prefix; the remainder keeps its owner.
    pub(crate) fn take_pane_io_effects_up_to(&mut self, limit: usize) -> Vec<RuntimeSideEffect> {
        let count = self.queued_pane_input_effects.len().min(limit);
        let mut effects = self
            .queued_pane_input_effects
            .drain(..count)
            .collect::<Vec<_>>();
        while effects.len() < limit {
            let Some((_, effect)) = self.queued_pane_resize_effects.pop_first() else {
                break;
            };
            effects.push(effect);
        }
        while effects.len() < limit {
            let Some((_, effect)) = self.queued_pane_termination_effects.pop_first() else {
                break;
            };
            effects.push(effect);
        }
        effects
    }

    /// Hands one lease-eligible exact-process effect to a bounded worker drain.
    ///
    /// Foreign input stays at this source. An eligible write that cannot fit
    /// stops selection before a later release, preserving generated-input order.
    pub(crate) fn take_leased_pane_io_effect(
        &mut self,
        instance: &crate::runtime::PaneProcessInstance,
        owner: &str,
        allow_dispatch: bool,
    ) -> Option<RuntimeSideEffect> {
        for (index, effect) in self.queued_pane_input_effects.iter().enumerate() {
            let RuntimeSideEffect::PaneProcessIo {
                instance: target,
                effect,
            } = effect
            else {
                continue;
            };
            if target != instance || !effect.allowed_by_shell_input_lease(Some(owner)) {
                continue;
            }
            // Never move a release past an eligible generated write that the
            // current worker drain cannot accept. Foreign writes remain source
            // owned while protected writes and lease controls make progress.
            if !allow_dispatch
                && !matches!(
                    effect,
                    crate::runtime::PaneProcessIoEffect::AcquireShellInputLease { .. }
                        | crate::runtime::PaneProcessIoEffect::ReleaseShellInputLease { .. }
                )
            {
                return None;
            }
            return Some(self.queued_pane_input_effects.remove(index));
        }
        None
    }

    /// Removes obsolete queued pane I/O and pipe effects for a closed pane.
    ///
    /// A queued termination is deliberately retained: pane cleanup runs after
    /// the runtime has requested termination from an async process owner, and
    /// that owner still needs the effect even though the pane has left the
    /// session layout.
    pub(crate) fn cleanup_pane_io(&mut self, pane_id: &str) {
        self.queued_pane_input_effects
            .retain(|effect| match effect {
                RuntimeSideEffect::WritePaneInput {
                    pane_id: target, ..
                }
                | RuntimeSideEffect::WritePaneInputPriority {
                    pane_id: target, ..
                }
                | RuntimeSideEffect::WritePaneShellInput {
                    pane_id: target, ..
                } => target != pane_id,
                RuntimeSideEffect::PaneProcessIo { instance, .. } => instance.pane_id != pane_id,
                _ => true,
            });
        self.queued_pane_resize_effects.remove(pane_id);
        self.expected_pane_resize_sizes.remove(pane_id);
        self.queued_pane_pipe_effects
            .retain(|(queued_pane_id, _)| queued_pane_id != pane_id);
    }

    /// Queues one pane-pipe effect together with its cleanup owner.
    pub(crate) fn queue_pane_pipe(
        &mut self,
        pane_id: impl Into<String>,
        effect: RuntimeSideEffect,
    ) {
        self.queued_pane_pipe_effects.push((pane_id.into(), effect));
    }

    /// Drains pane-pipe effects while discarding cleanup keys.
    pub(crate) fn take_pane_pipe_effects(&mut self) -> Vec<RuntimeSideEffect> {
        std::mem::take(&mut self.queued_pane_pipe_effects)
            .into_iter()
            .map(|(_, effect)| effect)
            .collect()
    }

    /// Queues one audit persistence effect.
    pub(crate) fn queue_audit(&mut self, effect: RuntimeSideEffect) {
        self.queued_audit_effects.push(effect);
    }

    /// Drains queued audit persistence effects.
    pub(crate) fn take_audit_effects(&mut self) -> Vec<RuntimeSideEffect> {
        std::mem::take(&mut self.queued_audit_effects)
    }

    /// Queues one transcript or prompt-history persistence effect.
    pub(crate) fn queue_transcript(&mut self, effect: RuntimeSideEffect) {
        if let RuntimeSideEffect::PersistTranscriptEntries { batch, path, .. } = &effect
            && let Some(last) = batch.entries().last()
        {
            self.reserve_transcript_sequence_at_path(path, &last.conversation_id, last.sequence);
        }
        if let RuntimeSideEffect::PersistInitialTranscript { path, batch, .. } = &effect {
            self.reserve_initial_transcript_at_path(path, batch);
        }
        self.queued_transcript_effects.push(effect);
    }

    /// Replaces a pending metadata checkpoint for one Mezzanine session at the
    /// newest causal position among other persistence work.
    pub(crate) fn queue_agent_session_metadata(
        &mut self,
        store: crate::storage::transcript::AgentTranscriptStore,
        mezzanine_session_id: String,
        records: Vec<mez_agent::transcript::AgentSessionMetadata>,
    ) -> usize {
        let generation = self
            .metadata_checkpoint_generations
            .entry(mezzanine_session_id.clone())
            .and_modify(|generation| *generation = generation.saturating_add(1))
            .or_insert(1);
        let effect = RuntimeSideEffect::PersistAgentSessionMetadata {
            store,
            mezzanine_session_id: mezzanine_session_id.clone(),
            generation: *generation,
            retry_attempt: 0,
            records,
        };
        if let Some(position) = self.queued_transcript_effects.iter().position(|queued| {
            matches!(
                queued,
                RuntimeSideEffect::PersistAgentSessionMetadata {
                    mezzanine_session_id: queued_session_id,
                    ..
                } if queued_session_id == &mezzanine_session_id
            )
        }) {
            self.queued_transcript_effects.remove(position);
        }
        self.queued_transcript_effects.push(effect);
        self.pending_agent_session_metadata_record_count()
    }

    /// Returns a single retry only when this failed checkpoint is still the
    /// newest snapshot for its session.
    pub(crate) fn retry_agent_session_metadata(
        &self,
        effect: &RuntimeSideEffect,
    ) -> Option<RuntimeSideEffect> {
        let RuntimeSideEffect::PersistAgentSessionMetadata {
            mezzanine_session_id,
            generation,
            retry_attempt,
            ..
        } = effect
        else {
            return None;
        };
        (self
            .metadata_checkpoint_generations
            .get(mezzanine_session_id)
            .copied()
            == Some(*generation)
            && *retry_attempt == 0)
            .then(|| {
                let mut retry = effect.clone();
                if let RuntimeSideEffect::PersistAgentSessionMetadata { retry_attempt, .. } =
                    &mut retry
                {
                    *retry_attempt = 1;
                }
                retry
            })
    }

    /// Cancels queued transcript entries and their sequence reservation for one
    /// abandoned conversation.
    ///
    /// Spawn rollback uses this keyed fence after deleting a child conversation.
    /// It must remove only that child's queued entries, leaving unrelated
    /// transcript persistence in dispatch order for the external worker.
    pub(crate) fn cancel_queued_transcript_entries_for_conversation(
        &mut self,
        conversation_id: &str,
    ) {
        self.queued_transcript_effects
            .retain_mut(|effect| match effect {
                RuntimeSideEffect::PersistTranscriptEntries { batch, .. } => {
                    batch.conversation_id() != conversation_id
                }
                RuntimeSideEffect::PersistInitialTranscript { batch, .. } => {
                    batch.conversation_id() != conversation_id
                }
                _ => true,
            });
        self.cancel_transcript_admissions_for_conversation(conversation_id);
        self.cancel_unissued_terminal_bookkeeping(conversation_id);
    }

    /// Queues one archive lifecycle operation unless that conversation already has work pending.
    #[allow(
        dead_code,
        reason = "archive operation planning is consumed by the dependent resume browser work"
    )]
    pub(crate) fn queue_session_archive(
        &mut self,
        effect: RuntimeSideEffect,
    ) -> crate::error::Result<bool> {
        let RuntimeSideEffect::PersistSessionArchive {
            conversation_id, ..
        } = &effect
        else {
            return Err(crate::error::MezError::invalid_args(
                "session archive queue requires a session archive side effect",
            ));
        };
        if !self
            .pending_session_archive_conversation_ids
            .insert(conversation_id.clone())
        {
            return Ok(false);
        }
        self.queued_transcript_effects.push(effect);
        Ok(true)
    }

    /// Clears actor-owned duplicate suppression after archive work settles.
    pub(crate) fn finish_session_archive(&mut self, conversation_id: &str) {
        self.pending_session_archive_conversation_ids
            .remove(conversation_id);
    }

    /// Includes mutation owners even after the ordered writer dequeues them.
    pub(crate) fn has_transcript_mutation(&self, conversation: &str) -> bool {
        self.pending_session_archive_conversation_ids
            .contains(conversation)
            || self
                .in_flight_initial_transcripts
                .contains_key(conversation)
            || self
                .in_flight_transcript_entries
                .range((conversation.to_owned(), 0)..=(conversation.to_owned(), u64::MAX))
                .next()
                .is_some()
            || self.queued_transcript_effects.iter().any(|effect| {
                matches!(effect, RuntimeSideEffect::PersistTranscriptEntries { batch, .. }
                    | RuntimeSideEffect::PersistInitialTranscript { batch, .. }
                    if batch.conversation_id() == conversation)
            })
    }

    /// Retains the primary client and pane that should resume after one restore.
    pub(crate) fn set_session_archive_resume(
        &mut self,
        conversation_id: String,
        client_id: mez_core::ids::ClientId,
        pane_id: String,
    ) {
        self.pending_session_archive_resumes
            .insert(conversation_id, (client_id, pane_id));
    }

    /// Takes the deferred resume continuation for one settled archive operation.
    pub(crate) fn take_session_archive_resume(
        &mut self,
        conversation_id: &str,
    ) -> Option<(mez_core::ids::ClientId, String)> {
        self.pending_session_archive_resumes.remove(conversation_id)
    }

    /// Queues one active saved-session retention pass unless work is already pending.
    pub(crate) fn queue_saved_session_retention(
        &mut self,
        effect: RuntimeSideEffect,
    ) -> crate::error::Result<bool> {
        let RuntimeSideEffect::PersistSavedSessionRetention { schedule_next, .. } = &effect else {
            return Err(crate::error::MezError::invalid_args(
                "saved-session retention queue requires a retention side effect",
            ));
        };
        if self.saved_session_retention_pending {
            self.saved_session_retention_rerun_requested = true;
            self.saved_session_retention_rerun_schedule_next |= *schedule_next;
            return Ok(false);
        }
        self.saved_session_retention_pending = true;
        self.queued_transcript_effects.push(effect);
        Ok(true)
    }

    /// Clears duplicate suppression and returns deferred rerun scheduling intent.
    pub(crate) fn finish_saved_session_retention(&mut self) -> Option<bool> {
        self.saved_session_retention_pending = false;
        if !std::mem::take(&mut self.saved_session_retention_rerun_requested) {
            self.saved_session_retention_rerun_schedule_next = false;
            return None;
        }
        Some(std::mem::take(
            &mut self.saved_session_retention_rerun_schedule_next,
        ))
    }

    /// Checks already assigned raw append ownership without cloning row bodies.
    /// A native first plan must wait until both queued and in-flight ordinary
    /// rows settle; canonical positions already belong to those producers.
    pub(crate) fn has_pending_transcript_entries(&self, conversation_id: &str) -> bool {
        self.initial_transcript_pending(conversation_id)
            || self
                .in_flight_transcript_entries
                .iter()
                .any(|((owner, _), batches)| {
                    owner == conversation_id
                        && batches
                            .iter()
                            .any(|owned| !owned.batch.entries().is_empty())
                })
            || self
                .queued_transcript_effects
                .iter()
                .any(|effect| match effect {
                    RuntimeSideEffect::PersistTranscriptEntries { batch, .. } => batch
                        .entries()
                        .iter()
                        .any(|row| row.conversation_id == conversation_id),
                    _ => false,
                })
    }

    /// Returns queued transcript entries for one conversation without draining
    /// the external persistence worker's ordered effect queue.
    pub(crate) fn pending_transcript_entries(
        &self,
        conversation_id: &str,
    ) -> Vec<mez_agent::transcript::TranscriptEntry> {
        let mut entries = self
            .pending_ordinary_transcript_rows(conversation_id)
            .cloned()
            .collect::<Vec<_>>();
        entries.extend(self.pending_initial_transcript_entries(conversation_id));
        entries
    }

    /// Borrows ordinary queued and worker-owned rows in projection order.
    pub(super) fn pending_ordinary_transcript_rows<'a>(
        &'a self,
        conversation_id: &'a str,
    ) -> impl Iterator<Item = &'a mez_agent::transcript::TranscriptEntry> {
        self.in_flight_transcript_entries
            .iter()
            .filter(move |((owner, _), _)| owner == conversation_id)
            .flat_map(|(_, batches)| batches.iter().flat_map(|owned| owned.batch.entries()))
            .chain(
                self.queued_transcript_effects
                    .iter()
                    .filter_map(|effect| match effect {
                        RuntimeSideEffect::PersistTranscriptEntries { batch, .. } => {
                            Some(batch.entries())
                        }
                        _ => None,
                    })
                    .flatten()
                    .filter(move |entry| entry.conversation_id == conversation_id),
            )
    }

    /// Queues one presentation append in transcript/archive ordering.
    pub(crate) fn queue_presentation(
        &mut self,
        store: crate::storage::transcript::AgentTranscriptStore,
        path: std::path::PathBuf,
        screen_owner: Option<u64>,
        entry: crate::storage::transcript::AgentPresentationEntry,
    ) -> crate::error::Result<()> {
        let attempt = self.allocate_presentation_write_attempt()?;
        self.enqueue_presentation_write(store, path, attempt, screen_owner, entry);
        Ok(())
    }

    pub(super) fn allocate_presentation_write_attempt(&mut self) -> crate::error::Result<u64> {
        let attempt = self
            .next_presentation_write_attempt
            .checked_add(1)
            .ok_or_else(|| {
                crate::error::MezError::invalid_state(
                    "presentation write attempt identity exhausted",
                )
            })?;
        self.next_presentation_write_attempt = attempt;
        Ok(attempt)
    }

    pub(super) fn enqueue_presentation_write(
        &mut self,
        store: crate::storage::transcript::AgentTranscriptStore,
        path: std::path::PathBuf,
        attempt: u64,
        screen_owner: Option<u64>,
        entry: crate::storage::transcript::AgentPresentationEntry,
    ) {
        *self
            .pending_presentation_writes
            .entry(entry.conversation_id.clone())
            .or_default() += 1;
        self.queued_transcript_effects
            .push(RuntimeSideEffect::PersistPresentationEntries {
                store,
                path,
                attempt,
                screen_owner,
                entries: vec![entry],
            });
    }

    /// Reports whether one conversation has presentation entries awaiting settlement.
    pub(crate) fn presentation_write_pending(&self, conversation_id: &str) -> bool {
        self.pending_presentation_writes
            .contains_key(conversation_id)
    }

    /// Blocks reconstruction while visible source lacks durable acknowledgement,
    /// including exhausted steering writes. This is not peer retry liveness.
    pub(crate) fn presentation_reconstruction_pending(&self, conversation_id: &str) -> bool {
        self.presentation_write_pending(conversation_id)
            || self
                .steering_presentation_writes
                .keys()
                .any(|(owner, _)| owner == conversation_id)
    }

    /// Retires only an exact, wholly in-flight set of actor admissions. The
    /// caller uses the original screen owners to fence failed writes.
    pub(crate) fn finish_presentation_write(
        &mut self,
        conversation_id: &str,
        path: &std::path::Path,
        attempts: &[u64],
        entries: usize,
        failure: Option<crate::runtime::PresentationAppendFailureStage>,
        evidence: Option<crate::runtime::transitions::PresentationFailureEvidence>,
    ) -> Option<(bool, Vec<u64>)> {
        let pending = self.pending_presentation_writes.get_mut(conversation_id)?;
        if attempts.is_empty() || attempts.len() > *pending {
            return None;
        }
        let evidence = match evidence {
            Some(evidence) => Some(evidence.qualify(attempts)?),
            None => None,
        };
        let mut unique = std::collections::BTreeSet::new();
        let mut screen_owners = std::collections::BTreeSet::new();
        let mut expected_entries = 0usize;
        for attempt in attempts {
            let owner = self.in_flight_presentation_writes.get(attempt)?;
            if !unique.insert(*attempt)
                || owner.conversation_id != conversation_id
                || owner.path != path
            {
                return None;
            }
            expected_entries = expected_entries.checked_add(owner.entries)?;
            if failure.is_some() && !self.static_presentation_writes.retains_attempt(*attempt) {
                screen_owners.extend(owner.screen_owner);
            }
        }
        if expected_entries != entries {
            return None;
        }
        for attempt in attempts {
            self.in_flight_presentation_writes.remove(attempt);
        }
        self.static_presentation_writes.settle(
            attempts,
            failure.map(
                |stage| super::static_presentation::StaticPresentationFailure { stage, evidence },
            ),
        );
        *pending -= attempts.len();
        let clear = *pending == 0;
        if clear {
            self.pending_presentation_writes.remove(conversation_id);
        }
        Some((clear, screen_owners.into_iter().collect()))
    }

    /// Drains queued transcript and prompt-history effects.
    pub(crate) fn take_transcript_effects(&mut self) -> Vec<RuntimeSideEffect> {
        let effects = std::mem::take(&mut self.queued_transcript_effects);
        for effect in &effects {
            self.retain_initial_transcript_effect(effect);
            if let RuntimeSideEffect::PersistPresentationEntries {
                path,
                attempt,
                screen_owner,
                entries,
                ..
            } = effect
                && let Some(first) = entries.first()
            {
                self.in_flight_presentation_writes.insert(
                    *attempt,
                    super::InFlightPresentationWrite {
                        conversation_id: first.conversation_id.clone(),
                        path: path.clone(),
                        screen_owner: *screen_owner,
                        entries: entries.len(),
                    },
                );
            }
            if let RuntimeSideEffect::PersistTranscriptEntries { store, batch, path } = effect
                && let Some(first) = batch.entries().first()
            {
                let batches = self
                    .in_flight_transcript_entries
                    .entry((first.conversation_id.clone(), first.sequence))
                    .or_default();
                batches.push(super::InFlightTranscriptBatch {
                    store: store.clone(),
                    path: path.clone(),
                    batch: batch.clone(),
                });
            }
        }
        effects
    }

    /// Compatibility observation for fixtures without a physical writer claim.
    #[cfg(test)]
    pub(crate) fn owns_transcript_write_at_path(
        &self,
        conversation_id: &str,
        first_sequence: u64,
        path: &std::path::Path,
        entries: &crate::storage::transcript::TranscriptAppendBatch,
    ) -> bool {
        self.owns_transcript_write_from_store(conversation_id, first_sequence, path, entries, None)
    }

    /// Checks the exact live store and immutable proposal for physical outcomes.
    pub(crate) fn owns_transcript_write_from_store(
        &self,
        conversation_id: &str,
        first_sequence: u64,
        path: &std::path::Path,
        entries: &crate::storage::transcript::TranscriptAppendBatch,
        store: Option<&super::AgentTranscriptStore>,
    ) -> bool {
        self.in_flight_transcript_entries
            .get(&(conversation_id.to_string(), first_sequence))
            .is_some_and(|batches| {
                batches
                    .iter()
                    .any(|owned| owned.matches(path, entries, store))
            })
    }

    /// Compatibility settlement for fixtures without a physical writer claim.
    #[cfg(test)]
    pub(crate) fn settle_transcript_write_at_path(
        &mut self,
        conversation_id: &str,
        first_sequence: u64,
        path: &std::path::Path,
        entries: &crate::storage::transcript::TranscriptAppendBatch,
    ) -> bool {
        self.settle_transcript_write_from_store(
            conversation_id,
            first_sequence,
            path,
            entries,
            None,
        )
    }

    /// Retires only the in-flight owner selected by the same match as adoption.
    pub(crate) fn settle_transcript_write_from_store(
        &mut self,
        conversation_id: &str,
        first_sequence: u64,
        path: &std::path::Path,
        entries: &crate::storage::transcript::TranscriptAppendBatch,
        store: Option<&super::AgentTranscriptStore>,
    ) -> bool {
        let key = (conversation_id.to_string(), first_sequence);
        let Some(batches) = self.in_flight_transcript_entries.get_mut(&key) else {
            return false;
        };
        let Some(position) = batches
            .iter()
            .position(|owned| owned.matches(path, entries, store))
        else {
            return false;
        };
        let owner = batches.remove(position);
        if batches.is_empty() {
            self.in_flight_transcript_entries.remove(&key);
        }
        if let Some(last) = entries.entries().last() {
            self.observe_committed_transcript_at_path(path, conversation_id, last.sequence);
        }
        self.settle_terminal_bookkeeping_append(path, entries, &owner.store);
        true
    }

    /// Returns the newest queued metadata checkpoint record count for tests and
    /// lightweight checkpoint accounting.
    pub(crate) fn pending_agent_session_metadata_record_count(&self) -> usize {
        self.queued_transcript_effects
            .iter()
            .rev()
            .find_map(|effect| match effect {
                RuntimeSideEffect::PersistAgentSessionMetadata { records, .. } => {
                    Some(records.len())
                }
                _ => None,
            })
            .unwrap_or(0)
    }

    /// Queues one durable token-accounting append.
    pub(crate) fn queue_token_usage(&mut self, effect: RuntimeSideEffect) {
        self.queued_token_usage_effects.push(effect);
    }

    /// Drains queued durable token-accounting appends in settlement order.
    pub(crate) fn take_token_usage_effects(&mut self) -> Vec<RuntimeSideEffect> {
        std::mem::take(&mut self.queued_token_usage_effects)
    }

    /// Queues one actor-validated provider persistence settlement.
    pub(crate) fn queue_provider_settlement(&mut self, effect: RuntimeSideEffect) {
        self.queued_provider_settlement_effects.push(effect);
    }

    /// Drains provider persistence settlements in actor-validation order.
    pub(crate) fn take_provider_settlement_effects(&mut self) -> Vec<RuntimeSideEffect> {
        std::mem::take(&mut self.queued_provider_settlement_effects)
    }

    /// Removes only provider settlement work that has not crossed the worker boundary.
    pub(crate) fn retire_queued_provider_settlement(&mut self, turn_id: &str, generation: u64) {
        self.queued_provider_settlement_effects.retain(|effect| {
            !matches!(effect, RuntimeSideEffect::SettleAgentProviderPersistence { work }
                if work.turn.turn_id == turn_id && work.generation == generation)
        });
    }

    /// Queues one configuration persistence effect.
    pub(crate) fn queue_config(&mut self, effect: RuntimeSideEffect) {
        if matches!(
            &effect,
            RuntimeSideEffect::Persist {
                target: crate::runtime::PersistenceTarget::Config,
                ..
            }
        ) {
            // An independently admitted primary write is not this receipt's
            // revision, even when its path and full text return to the old A.
            self.latest_primary_config_write = None;
        }
        self.queued_config_effects.push(effect);
    }

    /// Drains queued configuration persistence effects.
    pub(crate) fn take_config_effects(&mut self) -> Vec<RuntimeSideEffect> {
        std::mem::take(&mut self.queued_config_effects)
    }

    /// Queues one non-blocking program-hook effect.
    pub(crate) fn queue_program_hook(&mut self, effect: RuntimeSideEffect) {
        self.queued_program_hook_effects.push(effect);
    }

    /// Drains queued non-blocking program-hook effects.
    #[cfg(test)]
    pub(crate) fn take_program_hook_effects(&mut self) -> Vec<RuntimeSideEffect> {
        self.take_program_hook_effects_up_to(usize::MAX)
    }

    /// Transfers a fitting hook prefix without retiring unadmitted dispatches.
    pub(crate) fn take_program_hook_effects_up_to(
        &mut self,
        limit: usize,
    ) -> Vec<RuntimeSideEffect> {
        let count = self.queued_program_hook_effects.len().min(limit);
        self.queued_program_hook_effects.drain(..count).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::super::test_support::drain_batches;
    use super::*;

    /// Settlement preserves physical order, not attempt-ID order. A batch
    /// containing a row owned elsewhere must not look complete.
    #[test]
    fn failed_presentation_batch_retains_order_only_with_complete_custody() {
        use crate::runtime::PresentationAppendFailureStage;
        use crate::storage::transcript::{AgentPresentationEntry, AgentTranscriptStore};

        for mixed in [false, true] {
            let store = AgentTranscriptStore::new(
                std::env::temp_dir().join("mez-presentation-order-unused"),
            );
            let path = store.presentation_path("conversation").unwrap();
            let mut component = RuntimePersistenceComponent::default();
            component.enable_transcript_adapter();
            let row = AgentPresentationEntry {
                conversation_id: "conversation".into(),
                sequence: 0,
                created_at_unix_seconds: 1,
                presentation: None,
                pane_id: "%1".into(),
                turn_id: None,
                terminal_width: 40,
                style_names: vec!["assistant".into()],
                display_lines: vec!["original".into()],
                copy_lines: Vec::new(),
                ansi_text: None,
                source_text: None,
                source_content_type: None,
            };
            let first = component
                .reserve_static_presentation(store.clone(), 1, row.clone())
                .unwrap();
            let second = if mixed {
                let attempt = component.allocate_presentation_write_attempt().unwrap();
                component.enqueue_presentation_write(store, path.clone(), attempt, Some(2), row);
                attempt
            } else {
                let attempt = component
                    .reserve_static_presentation(store, 1, row)
                    .unwrap();
                component.publish_static_presentation(attempt).unwrap();
                attempt
            };
            component.publish_static_presentation(first).unwrap();
            assert_eq!(component.take_transcript_effects().len(), 2);
            let physical_order = [second, first];
            assert_eq!(
                component.finish_presentation_write(
                    "conversation",
                    &path,
                    &physical_order,
                    2,
                    Some(PresentationAppendFailureStage::Uncertain),
                    None,
                ),
                Some((true, if mixed { vec![2] } else { vec![] }))
            );
            assert!(
                component
                    .finish_presentation_write(
                        "conversation",
                        &path,
                        &physical_order,
                        2,
                        None,
                        None
                    )
                    .is_none()
            );
            let retained: Vec<_> = component
                .failed_static_presentation_batches_for_tests()
                .collect();
            if mixed {
                assert_eq!(retained, [(first, None)]);
            } else {
                assert_eq!(
                    retained,
                    [
                        (first, Some(physical_order.as_slice())),
                        (second, Some(physical_order.as_slice()))
                    ]
                );
            }
        }
    }

    /// A terminal handoff fences only its own conversation while queued or
    /// in flight. Identical marker text in a user row is not a handoff.
    #[test]
    fn bookkeeping_fence_tracks_original_pending_handoff() {
        let store = crate::storage::transcript::AgentTranscriptStore::new(
            std::env::temp_dir().join(format!("mez-fence-{:032x}", rand::random::<u128>())),
        );
        let mut component = RuntimePersistenceComponent::default();
        let mut queue = |cid: &str, role| {
            let path = store.transcript_path(cid).unwrap();
            let batch = crate::storage::transcript::TranscriptAppendBatch::owned_rows(vec![
                mez_agent::TranscriptEntry {
                    conversation_id: cid.into(),
                    sequence: 1,
                    created_at_unix_seconds: 1,
                    role,
                    turn_id: "turn-1".into(),
                    agent_id: "agent-%1".into(),
                    pane_id: "%1".into(),
                    content: crate::storage::transcript::compaction_handoff::MARKER.into(),
                },
            ])
            .unwrap();
            component.queue_transcript(RuntimeSideEffect::PersistTranscriptEntries {
                path: path.clone(),
                store: store.clone(),
                batch: batch.clone(),
            });
            (path, batch)
        };
        queue("ordinary", mez_agent::transcript::TranscriptRole::User);
        let (path, handoff) = queue("handoff", mez_agent::transcript::TranscriptRole::System);
        assert!(component.bookkeeping_pending("handoff"));
        assert!(!component.bookkeeping_pending("ordinary"));
        assert_eq!(drain_batches(&mut component).len(), 2);
        assert!(component.bookkeeping_pending("handoff"));
        assert!(!component.bookkeeping_pending("ordinary"));
        assert!(component.settle_transcript_write_at_path("handoff", 1, &path, &handoff));
        assert!(!component.bookkeeping_pending("handoff"));
    }

    /// Drained rows remain logically visible until their exact write settles;
    /// a different conversation's settlement cannot retire them.
    #[test]
    fn transcript_write_visibility_across_drain_and_settlement() {
        let root = std::env::temp_dir().join(format!(
            "mez-in-flight-transcript-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let store = crate::storage::transcript::AgentTranscriptStore::new(root.clone());
        let row = mez_agent::transcript::TranscriptEntry {
            conversation_id: "drained-write".to_string(),
            sequence: 1,
            created_at_unix_seconds: 1,
            role: mez_agent::transcript::TranscriptRole::User,
            turn_id: "turn-1".to_string(),
            agent_id: "agent-%1".to_string(),
            pane_id: "%1".to_string(),
            content: "exact queued text".to_string(),
        };
        let mut component = RuntimePersistenceComponent::default();
        assert!(!component.has_pending_transcript_entries("drained-write"));
        assert_eq!(
            component.deferred_transcript_next_sequence("drained-write"),
            None
        );
        let path = store.transcript_path("drained-write").unwrap();
        component.queue_transcript(RuntimeSideEffect::PersistTranscriptEntries {
            path: path.clone(),
            store,
            batch: crate::storage::transcript::TranscriptAppendBatch::owned_rows(vec![row.clone()])
                .unwrap(),
        });
        assert_eq!(
            component.deferred_transcript_next_sequence("drained-write"),
            Some(2)
        );
        assert_eq!(
            component.pending_transcript_entries("drained-write"),
            vec![row.clone()]
        );
        assert!(component.has_pending_transcript_entries("drained-write"));
        assert!(!component.has_pending_transcript_entries("other-conversation"));
        let batches = drain_batches(&mut component);
        assert_eq!(batches.len(), 1);
        assert!(component.has_pending_transcript_entries("drained-write"));
        assert_eq!(
            component.deferred_transcript_next_sequence("drained-write"),
            Some(2)
        );
        assert_eq!(
            component.pending_transcript_entries("drained-write"),
            vec![row.clone()]
        );
        component.settle_transcript_write_at_path("other-conversation", 1, &path, &batches[0]);
        assert_eq!(
            component.pending_transcript_entries("drained-write").len(),
            1
        );
        let mut stale = row.clone();
        stale.content = "stale replacement".to_string();
        let stale = crate::storage::transcript::TranscriptAppendBatch::rows(vec![stale])
            .unwrap()
            .with_row_accounting(batches[0].row_accounting().unwrap().clone())
            .unwrap();
        assert!(!component.settle_transcript_write_at_path("drained-write", 1, &path, &stale));
        assert_eq!(
            component.pending_transcript_entries("drained-write"),
            vec![row.clone()]
        );
        component.settle_transcript_write_at_path("drained-write", 1, &path, &batches[0]);
        assert_eq!(
            component.deferred_transcript_next_sequence("drained-write"),
            Some(2)
        );
        assert!(
            component
                .pending_transcript_entries("drained-write")
                .is_empty()
        );
        assert!(!component.has_pending_transcript_entries("drained-write"));
        let _ = std::fs::remove_dir_all(root);
    }

    /// A newer settled batch keeps the sequence reservation above an older
    /// uncertain batch; cancellation leaves worker-owned rows untouched.
    #[test]
    fn transcript_sequence_reservation_survives_out_of_order_settlement() {
        let root = std::env::temp_dir().join(format!(
            "mez-transcript-high-water-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let store = crate::storage::transcript::AgentTranscriptStore::new(root.clone());
        let first = mez_agent::transcript::TranscriptEntry {
            conversation_id: "high-water".to_string(),
            sequence: 1,
            created_at_unix_seconds: 1,
            role: mez_agent::transcript::TranscriptRole::User,
            turn_id: "turn-1".to_string(),
            agent_id: "agent-%1".to_string(),
            pane_id: "%1".to_string(),
            content: "first".to_string(),
        };
        let second = mez_agent::transcript::TranscriptEntry {
            sequence: 2,
            content: "second".to_string(),
            ..first.clone()
        };
        let path = store.transcript_path("high-water").unwrap();
        let mut component = RuntimePersistenceComponent::default();
        for row in [&first, &second] {
            component.queue_transcript(RuntimeSideEffect::PersistTranscriptEntries {
                store: store.clone(),
                path: path.clone(),
                batch: crate::storage::transcript::TranscriptAppendBatch::owned_rows(vec![
                    row.clone(),
                ])
                .unwrap(),
            });
        }
        assert_eq!(
            component.deferred_transcript_next_sequence("high-water"),
            Some(3)
        );
        let batches = drain_batches(&mut component);
        assert_eq!(batches.len(), 2);
        assert!(component.settle_transcript_write_at_path("high-water", 2, &path, &batches[1]));
        assert_eq!(
            component.pending_transcript_entries("high-water"),
            vec![first.clone()]
        );
        assert_eq!(
            component.deferred_transcript_next_sequence("high-water"),
            Some(3)
        );
        component.cancel_queued_transcript_entries_for_conversation("other-conversation");
        assert_eq!(
            component.deferred_transcript_next_sequence("high-water"),
            Some(3)
        );
        component.cancel_queued_transcript_entries_for_conversation("high-water");
        assert_eq!(
            component.deferred_transcript_next_sequence("high-water"),
            Some(3),
            "worker-owned and settled sequences survive cancellation of queued work"
        );
        assert!(component.settle_transcript_write_at_path("high-water", 1, &path, &batches[0]));
        assert_eq!(
            component.deferred_transcript_next_sequence("high-water"),
            Some(3)
        );
        let _ = std::fs::remove_dir_all(root);
    }

    /// A second append with the same starting sequence must not replace the
    /// first worker-owned receipt or hide its accepted logical rows.
    #[test]
    fn transcript_drain_preserves_first_claim_on_sequence_collision() {
        let root = std::env::temp_dir().join(format!(
            "mez-transcript-claim-collision-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let store = crate::storage::transcript::AgentTranscriptStore::new(root.clone());
        let first = mez_agent::transcript::TranscriptEntry {
            conversation_id: "claim-collision".to_string(),
            sequence: 1,
            created_at_unix_seconds: 1,
            role: mez_agent::transcript::TranscriptRole::User,
            turn_id: "turn-1".to_string(),
            agent_id: "agent-%1".to_string(),
            pane_id: "%1".to_string(),
            content: "original accepted row".to_string(),
        };
        let mut replacement = first.clone();
        replacement.content = "conflicting replacement".to_string();
        let path = store.transcript_path("claim-collision").unwrap();
        let mut component = RuntimePersistenceComponent::default();
        for row in [&first, &replacement] {
            component.queue_transcript(RuntimeSideEffect::PersistTranscriptEntries {
                path: path.clone(),
                store: store.clone(),
                batch: crate::storage::transcript::TranscriptAppendBatch::owned_rows(vec![
                    row.clone(),
                ])
                .unwrap(),
            });
        }
        let batches = drain_batches(&mut component);
        assert_eq!(batches.len(), 2);
        assert!(component.owns_transcript_write_at_path("claim-collision", 1, &path, &batches[0]));
        assert!(component.owns_transcript_write_at_path("claim-collision", 1, &path, &batches[1]));
        assert_eq!(
            component.pending_transcript_entries("claim-collision"),
            vec![first.clone(), replacement.clone()]
        );
        assert!(component.settle_transcript_write_at_path(
            "claim-collision",
            1,
            &path,
            &batches[0]
        ));
        assert_eq!(
            component.pending_transcript_entries("claim-collision"),
            vec![replacement.clone()]
        );
        assert!(component.owns_transcript_write_at_path("claim-collision", 1, &path, &batches[1]));
        let _ = std::fs::remove_dir_all(root);
    }

    /// A retry of the same original proposal retains identity; only the outer
    /// claim generation can distinguish its separate physical worker claims.
    #[test]
    fn transcript_late_completion_can_settle_identical_replacement() {
        let root = std::env::temp_dir().join(format!(
            "mez-transcript-identical-claim-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let store = crate::storage::transcript::AgentTranscriptStore::new(root.clone());
        let row = mez_agent::transcript::TranscriptEntry {
            conversation_id: "identical-claim".to_string(),
            sequence: 1,
            created_at_unix_seconds: 1,
            role: mez_agent::transcript::TranscriptRole::User,
            turn_id: "turn-1".to_string(),
            agent_id: "agent-%1".to_string(),
            pane_id: "%1".to_string(),
            content: "accepted".to_string(),
        };
        let path = store.transcript_path("identical-claim").unwrap();
        let effect = RuntimeSideEffect::PersistTranscriptEntries {
            path: path.clone(),
            store,
            batch: crate::storage::transcript::TranscriptAppendBatch::owned_rows(vec![row.clone()])
                .unwrap(),
        };
        let mut component = RuntimePersistenceComponent::default();
        component.queue_transcript(effect.clone());
        let original = drain_batches(&mut component).remove(0);
        assert!(component.settle_transcript_write_at_path("identical-claim", 1, &path, &original));
        component.queue_transcript(effect);
        component.take_transcript_effects();
        assert!(component.settle_transcript_write_at_path("identical-claim", 1, &path, &original));
        assert!(
            component
                .pending_transcript_entries("identical-claim")
                .is_empty()
        );
        let _ = std::fs::remove_dir_all(root);
    }

    /// Two simultaneously drained identical appends remain two outstanding
    /// claims; settling one must not erase the other's logical visibility.
    #[test]
    fn transcript_identical_in_flight_claims_settle_one_at_a_time() {
        let root = std::env::temp_dir().join(format!(
            "mez-transcript-duplicate-claims-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let store = crate::storage::transcript::AgentTranscriptStore::new(root.clone());
        let row = mez_agent::transcript::TranscriptEntry {
            conversation_id: "duplicate-claims".to_string(),
            sequence: 1,
            created_at_unix_seconds: 1,
            role: mez_agent::transcript::TranscriptRole::User,
            turn_id: "turn-1".to_string(),
            agent_id: "agent-%1".to_string(),
            pane_id: "%1".to_string(),
            content: "accepted".to_string(),
        };
        let path = store.transcript_path("duplicate-claims").unwrap();
        let effect = RuntimeSideEffect::PersistTranscriptEntries {
            path: path.clone(),
            store,
            batch: crate::storage::transcript::TranscriptAppendBatch::owned_rows(vec![row.clone()])
                .unwrap(),
        };
        let mut component = RuntimePersistenceComponent::default();
        component.queue_transcript(effect.clone());
        component.queue_transcript(effect);
        let batches = drain_batches(&mut component);
        assert_eq!(batches.len(), 2);
        assert_eq!(
            component.pending_transcript_entries("duplicate-claims"),
            vec![row.clone(), row.clone()]
        );
        assert!(component.settle_transcript_write_at_path(
            "duplicate-claims",
            1,
            &path,
            &batches[0]
        ));
        assert_eq!(
            component.pending_transcript_entries("duplicate-claims"),
            vec![row.clone()]
        );
        assert!(component.settle_transcript_write_at_path(
            "duplicate-claims",
            1,
            &path,
            &batches[1]
        ));
        assert!(
            component
                .pending_transcript_entries("duplicate-claims")
                .is_empty()
        );
        let _ = std::fs::remove_dir_all(root);
    }
}
