//! Serialized request dispatch for the runtime actor.
//!
//! Raw MMP registrations enter exact socket ownership before reply publication,
//! including post-dispatch audit failures. Independent registrations are never
//! inferred from shape. Shutdown retires all owned leases and reports integrity
//! errors without abandoning the remaining healthy owners or replaying effects.

use super::TranscriptReceiptReply;
use super::claim_admission::WorkerClaimLease;
use super::construction::execute_snapshot_control_async_work;
use super::events::DeferredServiceAdmission;
use super::{
    AsyncControlInputResult, AsyncIrohRenderSnapshot, AsyncMessageInputResult,
    AsyncRenderedClientFrame, AsyncRuntimeRequest, AsyncRuntimeRequestEnvelope,
    AsyncRuntimeSessionActor, AsyncTerminalClientConfigInput, AsyncTerminalClientConfigSnapshot,
    DEFAULT_PROVIDER_CLAIM_TIMEOUT_MS, MezError, RuntimeSessionService, RuntimeSideEffect,
    RuntimeTimerKey, RuntimeTimerKind, decode_control_frame, encode_control_body,
};
use crate::host::async_runtime::AsyncRuntimeLatencyPhase;
use crate::host::async_runtime::actor_types::AsyncClientRenderToken;
use crate::host::terminal::AttachedTerminalClientStepPlan;

/// Recognizes the server-generated acceptance reply, including a cached replay.
/// Other command results (including steering and admission errors) still use
/// the ordinary control effect settlement path.
fn is_queued_control_prompt(input: &[u8], output: &[u8], max_content_length: usize) -> bool {
    let Ok((body, _)) = decode_control_frame(input, max_content_length) else {
        return false;
    };
    if !crate::control::parse_json_rpc_request(&body)
        .is_ok_and(|request| request.method == "agent/shell/command")
    {
        return false;
    }
    // The server may echo more bytes in its reply than the input frame limit.
    let Ok((body, _)) = decode_control_frame(output, output.len()) else {
        return false;
    };
    serde_json::from_str::<serde_json::Value>(&body).is_ok_and(|reply| {
        let result = &reply["result"];
        result["kind"] == "mutated"
            && result["command"] == "prompt"
            && result.get("body").is_some_and(serde_json::Value::is_null)
            && result.get("turn").is_some_and(serde_json::Value::is_null)
    })
}

impl AsyncRuntimeSessionActor {
    /// Settles an ordinary control frame or transfers a queued prompt's own
    /// effects. The latter has not changed provider readiness or shell/client
    /// timer ownership. Do not make its reply wait for those unrelated owners.
    fn settle_control_frame_effects(
        &mut self,
        queued_prompt: bool,
        transition: crate::runtime::RuntimeTransition,
        connection: &crate::control::ControlConnectionState,
    ) -> crate::Result<()> {
        if queued_prompt {
            // Control ingress emits at most capacity-exempt registry persistence.
            self.queue_runtime_side_effects(transition.side_effects)?;
            // Both transfers leave the unfitting suffix with the service; its
            // next real drain refills the corresponding lanes.
            self.queue_fitting_deferred_service_side_effects()?;
            self.queue_fitting_divider_resize_debounce()?;
        } else {
            self.queue_deferred_pane_io_side_effects_from_service()?;
            self.queue_runtime_side_effects(transition.side_effects)?;
            self.queue_pending_provider_dispatch_side_effects()?;
            self.queue_pending_deferred_agent_command_side_effects()?;
            self.queue_shell_lifecycle_timer_side_effects()?;
            if let Some(client_id) = connection.caller_client_id().cloned() {
                self.ensure_client_render_timers_or_defer_to_pending_render(&client_id)?;
            }
        }
        Ok(())
    }

    /// Releases only exact socket-owned membership, never independent pane-less
    /// identities. Fresh ids cannot rebind in this actor; restore happens before
    /// construction. Integrity failures preserve membership for critical final
    /// reporting, and no shared mail, receipt or foreign cursor is removed.
    fn retire_raw_message_identity(
        &mut self,
        agent_id: &mez_core::ids::AgentId,
    ) -> crate::Result<()> {
        if self.message_state.raw_identities.contains(agent_id) {
            self.detach_delivery_lease(agent_id)?;
            self.service
                .message_service_mut()
                .retire_fresh_observational_identity(agent_id)?;
            self.message_state.raw_identities.remove(agent_id);
        }
        Ok(())
    }

    /// Seeds a raw lease whose registration now has an incompatible pane owner.
    #[cfg(test)]
    pub(in crate::host) fn seed_mismatched_raw_shutdown_owner_for_tests(&mut self) {
        let identity = self.service.message_service_mut().register_agent(
            Some(mez_core::ids::PaneId::new('%', 1)),
            None,
            "shutdown fixture",
            Vec::new(),
        );
        self.message_state.raw_identities.insert(identity.agent_id);
    }

    /// Attempts every remaining raw lease before actor exit. The first integrity
    /// error is returned without preventing healthy later leases from retiring.
    /// Failed entries remain owned; shutdown's reply reports them as critical.
    pub(super) fn retire_all_raw_message_identities(&mut self) -> crate::Result<()> {
        let identities = self
            .message_state
            .raw_identities
            .iter()
            .cloned()
            .collect::<Vec<_>>();
        let mut first_error = None;
        for identity in identities {
            if let Err(error) = self.retire_raw_message_identity(&identity) {
                first_error.get_or_insert(error);
            }
        }
        if let Err(error) = self.end_delivery_leases() {
            first_error.get_or_insert(error);
        }
        first_error.map_or(Ok(()), Err)
    }

    /// Dispatches one MMP input and settles exact raw socket ownership before
    /// replying. This synchronous boundary keeps MMP parsing, cleanup and reply
    /// temporaries out of the unrelated async request poll frame. Dispatch is
    /// never replayed; earlier errors retain precedence over cleanup failure.
    fn handle_raw_message_input(
        &mut self,
        input: Vec<u8>,
        max_content_length: usize,
        connection: mez_agent::messaging::MessageConnection,
        now_ms: u64,
        owner: Option<tokio::sync::watch::Sender<Option<mez_core::ids::AgentId>>>,
        reply: tokio::sync::oneshot::Sender<crate::Result<AsyncMessageInputResult>>,
    ) {
        let mut continuation = super::message_custody::RawMessageContinuation::new(
            connection,
            now_ms,
            owner,
            reply,
            self.service.lifecycle_state(),
        );
        let input = match self.route_delivery_lease(&input, max_content_length, &mut continuation) {
            Ok(super::delivery_lease::Route::Ordinary) => input,
            Ok(super::delivery_lease::Route::Ledger(frame)) => frame,
            Ok(super::delivery_lease::Route::Reply(output)) => {
                self.finish_raw_message_input(continuation, Ok((output, input.len(), None)));
                return;
            }
            Err(error) => {
                self.finish_raw_message_input(continuation, Err(error));
                return;
            }
        };
        if self.message_custody.is_some() {
            match self.prepare_stored_raw_message(
                &input,
                max_content_length,
                &continuation.connection,
            ) {
                Ok(Some((prepared, consumed))) => {
                    continuation.consumed = consumed;
                    self.start_stored_raw_message(continuation, prepared);
                    return;
                }
                Ok(None) => {}
                Err(error) => {
                    self.finish_raw_message_input(continuation, Err(error));
                    return;
                }
            }
        }
        let result = self.service.handle_message_input(
            &input,
            max_content_length,
            &mut continuation.connection,
            now_ms,
        );
        self.finish_raw_message_input(continuation, result);
    }

    /// Finishes either ordinary dispatch or one actual storage-qualified result.
    /// Identity lease publication and cancelled-observer cleanup are shared; no
    /// original frame is replayed after storage commits or a caller disappears.
    pub(super) fn finish_raw_message_input(
        &mut self,
        continuation: super::message_custody::RawMessageContinuation,
        result: crate::Result<(
            Vec<u8>,
            usize,
            Option<mez_agent::messaging::MessageSequence>,
        )>,
    ) {
        let mut continuation = continuation;
        if let Some(socket) = continuation.delivery_socket.take() {
            // An issued ACK belongs to the original ledger, not a later
            // socket. Return or clean up only the initiating attachment.
            continuation.connection.agent_id = Some(socket);
        }
        let now_ms = continuation.observation_now_ms();
        let super::message_custody::RawMessageContinuation {
            connection,
            owner,
            reply,
            previous_agent_id,
            previous_lifecycle_state,
            ..
        } = continuation;
        let mut result = result.and_then(|(output, consumed, last_delivery_sequence)| {
            self.queue_deferred_pane_io_side_effects_from_service()?;
            self.queue_peer_message_delivery_timer_if_needed(now_ms)?;
            Ok(AsyncMessageInputResult {
                output,
                consumed,
                last_delivery_sequence,
                connection: connection.clone(),
            })
        });
        // Dispatch may have committed hello before audit/effect admission
        // failed. Own that identity before publishing or sending a reply.
        if owner.is_some()
            && previous_agent_id != connection.agent_id
            && let Some(agent_id) = connection.agent_id.as_ref()
        {
            self.message_state.raw_identities.insert(agent_id.clone());
        }
        if previous_agent_id != connection.agent_id
            && let Some(previous) = previous_agent_id
            && let Err(error) = self.retire_raw_message_identity(&previous)
            && result.is_ok()
        {
            result = Err(error);
        }
        // Lease publication precedes the reply. If cancellation has
        // already dropped the lease receiver, retire here instead.
        let owner_closed =
            owner.is_some_and(|owner| owner.send(connection.agent_id.clone()).is_err());
        // A failed post-dispatch audit/effect admission or a cancelled
        // ingress caller must not leak a newly allocated subscription.
        if (reply.is_closed() || result.is_err() || owner_closed)
            && let Some(agent_id) = connection.agent_id.as_ref()
            && let Err(error) = self.retire_raw_message_identity(agent_id)
            && result.is_ok()
        {
            result = Err(error);
        }
        let should_notify = result.as_ref().is_ok_and(|result| result.consumed > 0);
        if reply.send(result).is_err()
            && let Some(agent_id) = connection.agent_id.as_ref()
        {
            // A late receiver drop cannot receive an error. Failed cleanup
            // stays in the exact tracker and is reported by final shutdown.
            let _ = self.retire_raw_message_identity(agent_id);
        }
        if should_notify {
            self.notify_message_delivery();
        }
        self.notify_lifecycle_state_if_changed(previous_lifecycle_state);
    }

    /// Drains immediate sequence effects through the ordinary terminal host lane.
    pub(super) fn admit_terminal_status_sequence_effects(&mut self) -> crate::Result<()> {
        self.queue_deferred_pane_io_side_effects_from_service()?;
        self.queue_command_pane_pipe_health_timer_side_effects()?;
        self.queue_shell_lifecycle_timer_side_effects()?;
        self.queue_pending_provider_dispatch_side_effects()?;
        self.queue_pending_deferred_agent_command_side_effects()?;
        Ok(())
    }

    /// Starts textual status only after the immediate sequence receipts settle.
    fn dispatch_terminal_status_query(
        &self,
        work: Box<crate::runtime::RuntimeTerminalStatusWork>,
        reply: tokio::sync::oneshot::Sender<crate::Result<String>>,
    ) {
        let sender = self.sender.clone();
        tokio::spawn(async move {
            #[cfg(test)]
            if let (Some(started), Some(release)) = &work.worker_gate {
                started.notify_one();
                release.notified().await;
            }
            let render_work = work.clone();
            let result = tokio::time::timeout(
                std::time::Duration::from_secs(30),
                tokio::task::spawn_blocking(move || render_work.render()),
            )
            .await
            .map_err(|_| MezError::invalid_state("terminal status deadline exceeded"))
            .and_then(|joined| {
                joined.map_err(|_| MezError::invalid_state("terminal status worker failed"))
            })
            .and_then(|result| result);
            let _ = sender
                .send(AsyncRuntimeRequestEnvelope::new(
                    AsyncRuntimeRequest::CompleteTerminalStatusCommand {
                        work,
                        result,
                        reply,
                    },
                ))
                .await;
        });
    }

    /// Admits mixed control effects and receipts before starting a report worker.
    fn admit_status_control_query(
        &mut self,
        previous_id: u64,
        work: Option<Box<crate::runtime::StatusControlWork>>,
        mut completion: AsyncRuntimeRequest,
    ) {
        if let Err(error) = self.admit_terminal_status_sequence_effects() {
            if let AsyncRuntimeRequest::CompleteStatusControlInput { result, .. } = &mut completion
            {
                *result = Err(error);
            }
            self.dispatch_control_continuation(Box::new(completion));
            return;
        }
        if let Some(TranscriptReceiptReply::StatusControl(work, completion)) = self
            .start_transcript_receipt_admission(
                previous_id,
                TranscriptReceiptReply::StatusControl(work, Box::new(completion)),
            )
        {
            match work {
                Some(work) => self.dispatch_status_control_query(*work, *completion),
                None => self.dispatch_control_continuation(completion),
            }
        }
    }

    /// Runs a finite status history query off actor and retains ordered RPC reply ownership.
    fn dispatch_status_control_query(
        &self,
        work: crate::runtime::StatusControlWork,
        mut completion: AsyncRuntimeRequest,
    ) {
        let sender = self.sender.clone();
        tokio::spawn(async move {
            #[cfg(test)]
            if let (Some(started), Some(release)) = &work.worker_gate {
                started.notify_one();
                release.notified().await;
            }
            let result = tokio::time::timeout(
                std::time::Duration::from_secs(30),
                tokio::task::spawn_blocking(move || work.render()),
            )
            .await
            .map_err(|_| MezError::invalid_state("status history deadline exceeded"))
            .and_then(|joined| {
                joined.map_err(|_| MezError::invalid_state("status history worker failed"))
            })
            .and_then(|result| result);
            if let AsyncRuntimeRequest::CompleteStatusControlInput { result: target, .. } =
                &mut completion
            {
                *target = result;
            }
            let _ = sender
                .send(AsyncRuntimeRequestEnvelope::new(completion))
                .await;
        });
    }

    /// Recognizes one bounded request-begin frame without general initialization.
    fn prepare_external_usage_begin_input(
        &mut self,
        input: &[u8],
        max_content_length: usize,
        connection: &crate::control::ControlConnectionState,
    ) -> Option<(
        String,
        usize,
        crate::Result<Box<crate::runtime::ExternalUsageBeginWork>>,
    )> {
        let (body, consumed) = decode_control_frame(input, max_content_length).ok()?;
        let request = crate::control::parse_json_rpc_request(&body).ok()?;
        if request.method != "agent/external/usage-begin" {
            return None;
        }
        let prepared = if consumed != input.len() || body.len() > 8192 {
            Err(MezError::invalid_args(
                "external request begin requires one bounded control frame",
            ))
        } else {
            self.service
                .prepare_external_usage_begin(&request, connection)
        };
        Some((request.id, consumed, prepared.map(Box::new)))
    }

    /// Runs origin object qualification and metadata persistence off actor and
    /// retains one settlement after reply loss. No expense/provider work occurs.
    fn dispatch_external_usage_begin(
        &self,
        request_id: String,
        prepared: crate::Result<Box<crate::runtime::ExternalUsageBeginWork>>,
        connection: crate::control::ControlConnectionState,
        mut output_prefix: Vec<u8>,
        consumed: usize,
        reply: tokio::sync::oneshot::Sender<crate::Result<AsyncControlInputResult>>,
    ) {
        let work = match prepared {
            Ok(work) => work,
            Err(error) => {
                let body = crate::runtime::runtime_json_rpc_error(
                    &request_id,
                    error.kind(),
                    error.message(),
                );
                output_prefix.extend_from_slice(&encode_control_body(&body));
                let _ = reply.send(Ok(AsyncControlInputResult {
                    output: output_prefix,
                    consumed,
                    connection,
                    connection_cleanup: None,
                    terminal_lifecycle_flush: None,
                }));
                return;
            }
        };
        let sender = self.sender.clone();
        tokio::spawn(async move {
            let worker = work.clone();
            let result = tokio::task::spawn_blocking(move || worker.execute())
                .await
                .map_err(|_| MezError::invalid_state("external request origin worker failed"))
                .and_then(|result| result);
            let _ = sender
                .send(AsyncRuntimeRequestEnvelope::new(
                    AsyncRuntimeRequest::CompleteExternalUsageBeginInput {
                        work,
                        result,
                        connection,
                        output_prefix,
                        consumed,
                        reply,
                    },
                ))
                .await;
        });
    }

    /// Recognizes only one finite enrollment frame and reserves actor-owned work.
    fn prepare_external_enrollment_input(
        &mut self,
        input: &[u8],
        max_content_length: usize,
        connection: &crate::control::ControlConnectionState,
    ) -> Option<(
        String,
        usize,
        crate::Result<Box<crate::runtime::ExternalEnrollmentWork>>,
    )> {
        let (body, consumed) = decode_control_frame(input, max_content_length).ok()?;
        let request = crate::control::parse_json_rpc_request(&body).ok()?;
        if !matches!(
            request.method.as_str(),
            "agent/external/enroll"
                | "agent/external/curated-enroll"
                | "agent/external/curated-heartbeat"
                | "agent/external/curated-usage-begin"
                | "agent/external/helper-presentation"
                | "agent/external/curated-usage-end"
                | "agent/external/curated-usage-gap"
                | "agent/external/helper-observe"
                | "agent/external/codex-observe"
                | "agent/external/copilot-observe"
                | "agent/external/copilot-attach"
                | "agent/external/copilot-pulse"
                | "agent/external/copilot-terminal"
                | "agent/external/copilot-usage-gap"
                | "agent/external/cursor-observe"
        ) {
            return None;
        }
        let prepared = if consumed != input.len() || body.len() > 8192 {
            Err(MezError::invalid_args(
                "external enrollment requires one bounded control frame",
            ))
        } else if matches!(
            request.method.as_str(),
            "agent/external/helper-presentation"
                | "agent/external/helper-observe"
                | "agent/external/codex-observe"
                | "agent/external/copilot-observe"
                | "agent/external/copilot-attach"
                | "agent/external/copilot-pulse"
                | "agent/external/copilot-terminal"
                | "agent/external/copilot-usage-gap"
                | "agent/external/cursor-observe"
                | "agent/external/curated-heartbeat"
                | "agent/external/curated-usage-begin"
                | "agent/external/curated-usage-end"
                | "agent/external/curated-usage-gap"
        ) {
            self.service
                .prepare_external_helper_presentation(&request, connection)
        } else {
            self.service
                .prepare_external_enrollment(&request, connection)
        };
        Some((request.id, consumed, prepared.map(Box::new)))
    }

    /// Owns bounded off-actor native observation and always returns settlement
    /// to release its reservation; disconnected callers acquire no client role.
    #[allow(
        clippy::too_many_arguments,
        reason = "ordered control framing and native admission own independent state"
    )]
    pub(super) fn dispatch_external_enrollment_observation(
        &self,
        request_id: String,
        prepared: crate::Result<Box<crate::runtime::ExternalEnrollmentWork>>,
        connection: crate::control::ControlConnectionState,
        mut output_prefix: Vec<u8>,
        consumed: usize,
        reply: tokio::sync::oneshot::Sender<crate::Result<AsyncControlInputResult>>,
    ) {
        let work = match prepared {
            Ok(work) => work,
            Err(error) => {
                output_prefix.extend_from_slice(&encode_control_body(
                    &crate::runtime::runtime_json_rpc_error(
                        &request_id,
                        error.kind(),
                        error.message(),
                    ),
                ));
                let _ = reply.send(Ok(AsyncControlInputResult {
                    output: output_prefix,
                    consumed,
                    connection,
                    connection_cleanup: None,
                    terminal_lifecycle_flush: None,
                }));
                return;
            }
        };
        let sender = self.sender.clone();
        tokio::spawn(async move {
            let worker = work.clone();
            #[cfg(test)]
            if let Some((started, release)) = &worker.worker_gate {
                started.notify_one();
                release.notified().await;
            }
            // Native reads cannot be hard-cancelled. Keep the reservation until
            // this worker actually finishes, even after its cooperative budget;
            // late evidence is rejected by observe/actor commit, never admitted.
            let result = tokio::task::spawn_blocking(move || worker.execute_enrollment())
                .await
                .map_err(|_| MezError::invalid_state("external enrollment worker failed"))
                .and_then(|result| result);
            let _ = sender
                .send(AsyncRuntimeRequestEnvelope::new(
                    AsyncRuntimeRequest::CompleteExternalEnrollmentInput {
                        work,
                        result,
                        connection,
                        output_prefix,
                        consumed,
                        reply,
                    },
                ))
                .await;
        });
    }

    /// Runs bounded durable usage I/O outside serialized actor ownership. The
    /// task retains settlement after reply loss; a retry reads the same checkpoint.
    fn dispatch_external_usage_commit(
        &self,
        work: crate::runtime::ExternalUsageWork,
        connection: crate::control::ControlConnectionState,
        output_prefix: Vec<u8>,
        consumed: usize,
        reply: tokio::sync::oneshot::Sender<crate::Result<AsyncControlInputResult>>,
    ) {
        let sender = self.sender.clone();
        let dispatch_started = tokio::time::Instant::now();
        tokio::spawn(async move {
            #[cfg(test)]
            if let Some((started, release)) = &work.worker_gate {
                started.notify_one();
                release.notified().await;
            }
            let result = super::external_usage_retry::execute_retained_external_usage(
                &work,
                dispatch_started,
            )
            .await;
            let _ = sender
                .send(AsyncRuntimeRequestEnvelope::new(
                    AsyncRuntimeRequest::CompleteExternalUsageInput {
                        work,
                        result,
                        connection,
                        output_prefix,
                        consumed,
                        reply,
                    },
                ))
                .await;
        });
    }

    /// Admits a control continuation without waiting on the actor's own bounded ingress.
    pub(super) fn dispatch_control_continuation(&self, continuation: Box<AsyncRuntimeRequest>) {
        let sender = self.sender.clone();
        self.spawn_history_worker(async move {
            let _ = sender
                .send(AsyncRuntimeRequestEnvelope::new(*continuation))
                .await;
        });
    }

    /// Holds newly queued transcript claims and syncs receipts after their
    /// physical dependencies, before returning the original producer reply.
    pub(super) fn start_transcript_receipt_admission(
        &mut self,
        previous_id: u64,
        reply: TranscriptReceiptReply,
    ) -> Option<TranscriptReceiptReply> {
        self.start_transcript_receipt_admission_with_reply(previous_id, reply, false)
    }

    fn start_transcript_receipt_admission_with_reply(
        &mut self,
        previous_id: u64,
        mut reply: TranscriptReceiptReply,
        release_reader_on_history_fence: bool,
    ) -> Option<TranscriptReceiptReply> {
        if let Some(sequence) = self.service.take_terminal_layout_sequence() {
            self.advance_terminal_layout_sequence(previous_id, sequence, reply, None);
            return None;
        }
        let receipts = self
            .side_effect_routes
            .hold_transcript_receipts_after(previous_id);
        if receipts.is_empty() {
            return Some(reply);
        }
        // The supervised reader transfers actor-owned follow-up work; it is
        // not the producer of a durability-bearing reply. Only release it
        // early when admission must wait on an earlier history writer.
        let adoption_reply = (release_reader_on_history_fence
            && receipts.iter().any(|(id, effect)| {
                self.side_effect_routes
                    .receipt_waits_for_history_write(*id, effect)
            }))
        .then(|| std::mem::replace(&mut reply, TranscriptReceiptReply::Startup));
        // A mixed submission can span an archive boundary. Its prefix must
        // become writable before the archive that holds its suffix can settle.
        let blocked = receipts
            .iter()
            .any(|(id, effect)| self.receipt_admission_blocked(*id, effect));
        // A direct batch with a deferred member must not wait for that member
        // to report another member's capacity refusal. Reserve the entire
        // cohort before any member can enter storage, or refuse it together.
        if blocked && receipts.len() > 1 && self.side_effect_routes.are_direct_receipts(&receipts) {
            let earlier = self.first_unreserved_deferred_receipt();
            let reserved = receipts.iter().all(|(id, effect)| {
                !matches!(effect, RuntimeSideEffect::PersistTranscriptEntries { .. })
                    || self
                        .side_effect_routes
                        .reserve_receipt_slot(
                            *id,
                            &self.transcript_receipt_slots,
                            earlier.is_some_and(|prior| prior < *id),
                        )
                        .is_some()
            });
            if !reserved {
                self.refuse_transcript_receipt_capacity(receipts, reply);
                return adoption_reply;
            }
        }
        if blocked
            || receipts
                .iter()
                .any(|(_, effect)| self.receipt_target_quarantined(effect))
            || self.side_effect_routes.can_split_receipt_group(&receipts)
        {
            let group = (!matches!(reply, TranscriptReceiptReply::Startup)).then(|| {
                std::sync::Arc::new(std::sync::Mutex::new(
                    super::super::actor_types::TranscriptReceiptGroup {
                        remaining: receipts.iter().map(|(id, _)| *id).collect(),
                        reply: Some(reply),
                        failure: None,
                        #[cfg(test)]
                        admitted: 0,
                    },
                ))
            });
            for receipt in receipts {
                self.dispatch_transcript_receipt_worker(
                    vec![receipt],
                    group
                        .as_ref()
                        .map_or(TranscriptReceiptReply::Startup, |group| {
                            TranscriptReceiptReply::Group(group.clone())
                        }),
                );
            }
        } else {
            self.dispatch_transcript_receipt_worker(receipts, reply);
        }
        adoption_reply
    }

    fn receipt_admission_blocked(&self, id: u64, effect: &RuntimeSideEffect) -> bool {
        use super::receipt_frontier::OrdinaryOwner;

        self.side_effect_routes
            .receipt_waits_for_history_write(id, effect)
            || self
                .deferred_transcript_receipts
                .range(..id)
                .any(|(_, (prior, _))| {
                    OrdinaryOwner::from_effect(prior)
                        .zip(OrdinaryOwner::from_effect(effect))
                        .is_none_or(|(prior, next)| {
                            !prior.same_store(&next) || prior.same_lane(&next)
                        })
                })
    }

    fn first_unreserved_deferred_receipt(&self) -> Option<u64> {
        self.deferred_transcript_receipts
            .iter()
            .find_map(|(&id, (effect, _))| {
                (matches!(effect, RuntimeSideEffect::PersistTranscriptEntries { .. })
                    && !self.side_effect_routes.has_reserved_receipt_slot(id))
                .then_some(id)
            })
    }

    /// Retry only after an actor-observed history write. Deferred proposals
    /// are not worker predecessors and do not participate in the exit join.
    pub(super) fn resume_history_deferred_receipts(&mut self) {
        let mut cursor = 0;
        while let Some((id, (effect, _))) = self
            .deferred_transcript_receipts
            .range((
                std::ops::Bound::Excluded(cursor),
                std::ops::Bound::Unbounded,
            ))
            .next()
        {
            let id = *id;
            cursor = id;
            if self.receipt_target_quarantined(effect)
                || !self.receipt_admission_blocked(id, effect)
            {
                let (effect, reply) = self
                    .deferred_transcript_receipts
                    .remove(&id)
                    .expect("located deferred receipt");
                self.dispatch_transcript_receipt_worker(vec![(id, effect)], reply);
            }
        }
    }

    fn refuse_transcript_receipt_capacity(
        &mut self,
        receipts: Vec<(u64, RuntimeSideEffect)>,
        reply: TranscriptReceiptReply,
    ) {
        self.refuse_transcript_receipts_before_storage(
            receipts,
            reply,
            MezError::transcript_receipt_capacity_unavailable(),
        );
    }

    /// Names the same folded history fence at submission and deferred dispatch.
    fn receipt_target_quarantined(&self, effect: &RuntimeSideEffect) -> bool {
        match effect {
            RuntimeSideEffect::PersistTranscriptEntries { batch, .. }
            | RuntimeSideEffect::PersistInitialTranscript { batch, .. } => self
                .service
                .reuse_quarantined_conversations()
                .any(|name| name.eq_ignore_ascii_case(batch.conversation_id())),
            _ => false,
        }
    }

    /// Returns an authenticated refusal without entering the receipt frontier.
    fn refuse_transcript_receipts_before_storage(
        &mut self,
        receipts: Vec<(u64, RuntimeSideEffect)>,
        reply: TranscriptReceiptReply,
        error: MezError,
    ) {
        let dispatch = std::sync::Arc::new(());
        self.side_effect_routes
            .register_transcript_receipt_dispatch(&receipts, &dispatch);
        let results = receipts
            .into_iter()
            .map(|(id, _)| (id, Err(error.clone())))
            .collect::<Vec<_>>();
        reply.observe_hook_failure(&results);
        let sender = self.sender.clone();
        self.spawn_transcript_receipt_worker(async move {
            let _ = sender
                .send(AsyncRuntimeRequestEnvelope::new(
                    AsyncRuntimeRequest::CompleteTranscriptReceipts {
                        results,
                        dispatch: Some(dispatch),
                        elapsed_ms: None,
                        reply,
                    },
                ))
                .await;
        });
    }

    fn dispatch_transcript_receipt_worker(
        &mut self,
        receipts: Vec<(u64, RuntimeSideEffect)>,
        reply: TranscriptReceiptReply,
    ) {
        if receipts
            .iter()
            .any(|(_, effect)| self.receipt_target_quarantined(effect))
        {
            self.refuse_transcript_receipts_before_storage(
                receipts,
                reply,
                MezError::transcript_receipt_quarantine_refusal(),
            );
            return;
        }
        if let [(id, effect)] = receipts.as_slice()
            && self.receipt_admission_blocked(*id, effect)
        {
            let (id, effect) = receipts.into_iter().next().expect("single receipt");
            if matches!(effect, RuntimeSideEffect::PersistTranscriptEntries { .. }) {
                let earlier = self
                    .first_unreserved_deferred_receipt()
                    .is_some_and(|prior| prior < id);
                let reserved = self.side_effect_routes.reserve_receipt_slot(
                    id,
                    &self.transcript_receipt_slots,
                    earlier,
                );
                if reserved.is_none() {
                    // No storage work was issued. Settle the refusal without
                    // depending on either a history writer or a receipt worker.
                    // A service-owned proposal remains in the capacity queue.
                    self.refuse_transcript_receipt_capacity(vec![(id, effect)], reply);
                    return;
                }
            }
            self.deferred_transcript_receipts
                .insert(id, (effect, reply));
            return;
        }
        let dispatch = std::sync::Arc::new(());
        self.side_effect_routes
            .register_transcript_receipt_dispatch(&receipts, &dispatch);
        let sender = self.sender.clone();
        let (predecessors, finished) = self.transcript_receipt_frontier.admit(&receipts);
        let worker_slots = self.transcript_receipt_frontier.worker_slots();
        let dispatched = std::time::Instant::now();
        // Reserve in dispatch order, before a later worker can consume slots
        // needed by earlier queue entries. Exhaustion is a pre-I/O refusal.
        let first_unreserved_deferred = self.first_unreserved_deferred_receipt();
        let receipts: Vec<_> = receipts
            .into_iter()
            .map(|(id, effect)| {
                let permit = if matches!(effect, RuntimeSideEffect::PersistTranscriptEntries { .. })
                {
                    let earlier = first_unreserved_deferred.is_some_and(|prior| prior < id);
                    self.side_effect_routes.reserve_receipt_slot(
                        id,
                        &self.transcript_receipt_slots,
                        earlier,
                    )
                } else {
                    None
                };
                (id, effect, permit)
            })
            .collect();
        let reuse_fences = self.service.reuse_receipt_fences();
        #[cfg(test)]
        let predecessor = self.transcript_receipt_predecessor.take();
        self.spawn_transcript_receipt_worker(async move {
            #[cfg(test)]
            if let Some(predecessor) = predecessor {
                let _ = predecessor.await;
            }
            let mut predecessor_lost = false;
            for mut predecessor in predecessors {
                predecessor_lost |= predecessor.wait_for(|finished| *finished).await.is_err();
            }
            if predecessor_lost {
                // A closed channel without a completion is not a worker join.
                // Leave this signal unset too, so successors inherit the fence.
                let results = receipts
                    .into_iter()
                    .map(|(id, _, _)| {
                        (
                            id,
                            Err(MezError::invalid_state(
                                "transcript receipt predecessor completion was not confirmed",
                            )),
                        )
                    })
                    .collect::<Vec<_>>();
                reply.observe_hook_failure(&results);
                let _ = sender
                    .send(AsyncRuntimeRequestEnvelope::new(
                        AsyncRuntimeRequest::CompleteTranscriptReceipts {
                            results,
                            dispatch: Some(dispatch),
                            elapsed_ms: None,
                            reply,
                        },
                    ))
                    .await;
                return;
            }
            let ids = receipts.iter().map(|(id, ..)| *id).collect::<Vec<_>>();
            let needs_storage = receipts.iter().any(|(_, effect, permit)| {
                permit.is_some() || matches!(effect, RuntimeSideEffect::PersistInitialTranscript { .. })
            });
            // Same-owner followers and shared work waiting on a dependent
            // predecessor must not occupy physical slots. A pre-I/O refusal
            // likewise needs no physical capacity.
            let slot = if needs_storage {
                Some(worker_slots.acquire_owned().await.expect("receipt pool stays open"))
            } else {
                None
            };
            let submitted = std::time::Instant::now();
            let admit_receipts = move || {
                receipts
                    .into_iter()
                    .map(|(id, effect, permit)| {
                        // Decide entry after dependency and pool waits. A check
                        // ordered before quarantine leaves the original issued
                        // result owed, even if quarantine arrives during I/O.
                        if let RuntimeSideEffect::PersistTranscriptEntries { batch, .. }
                            | RuntimeSideEffect::PersistInitialTranscript { batch, .. } = &effect
                            && reuse_fences.read().map_or(true, |names| {
                                names.contains(&batch.conversation_id().to_ascii_lowercase())
                            })
                        {
                            return (id, Err(MezError::transcript_receipt_quarantine_refusal()));
                        }
                        let result = match effect {
                            RuntimeSideEffect::PersistTranscriptEntries { store, path, batch } => {
                                if batch.row_accounting().is_none() || batch.has_initial_authority()
                                {
                                    Err(MezError::invalid_args(
                                        "ordinary transcript effect lacks its occurrence proposal",
                                    ))
                                } else {
                                    store
                                        .transcript_path(batch.conversation_id())
                                        .map_err(MezError::from)
                                        .and_then(|expected| {
                                            if expected != path {
                                                return Err(MezError::invalid_args(
                                                    "ordinary transcript receipt target changed",
                                                ));
                                            }
                                            let permit = permit.ok_or_else(MezError::transcript_receipt_capacity_unavailable)?;
                                            store
                                                .accept_ordinary_receipt_selection(&batch, id)
                                                .map(|selection| Some(std::sync::Arc::new(
                                                    super::super::actor_types::LiveTranscriptReceipt {
                                                        selection,
                                                        _permit: permit,
                                                    },
                                                )))
                                                .map_err(MezError::from)
                                        })
                                }
                            }
                            RuntimeSideEffect::PersistInitialTranscript { store, path, batch } => {
                                if !batch.has_initial_authority() {
                                    Err(MezError::invalid_args(
                                        "initial transcript effect has no projection",
                                    ))
                                } else {
                                    store
                                        .transcript_path(batch.conversation_id())
                                        .map_err(MezError::from)
                                        .and_then(|expected| {
                                            if expected != path {
                                                return Err(MezError::invalid_state(
                                                    "initial transcript receipt target changed",
                                                ));
                                            }
                                            store
                                                .accept_transcript_append_receipt(&batch, id)
                                                .map(|()| None)
                                                .map_err(MezError::from)
                                        })
                                }
                            }
                            _ => Err(MezError::invalid_state(
                                "receipt admission received another persistence family",
                            )),
                        };
                        (id, result)
                    })
                    .collect::<Vec<_>>()
            };
            let results = if let Some(slot) = slot {
                tokio::task::spawn_blocking(move || {
                    // The physical job owns capacity even if its async observer drops.
                    let _slot = slot;
                    admit_receipts()
                })
                .await
                .unwrap_or_else(|error| {
                    ids.into_iter()
                        .map(|id| {
                            (
                                id,
                                Err(MezError::invalid_state(format!(
                                    "transcript receipt worker failed: {error}"
                                ))),
                            )
                        })
                        .collect()
                })
            } else {
                admit_receipts()
            };
            let elapsed_ms = Some((
                u64::try_from(submitted.duration_since(dispatched).as_millis()).unwrap_or(u64::MAX),
                u64::try_from(submitted.elapsed().as_millis()).unwrap_or(u64::MAX),
            ));
            finished.send_replace(true);
            reply.observe_hook_failure(&results);
            let _ = sender
                .send(AsyncRuntimeRequestEnvelope::new(
                    AsyncRuntimeRequest::CompleteTranscriptReceipts {
                        results,
                        dispatch: Some(dispatch),
                        elapsed_ms,
                        reply,
                    },
                ))
                .await;
        });
    }

    /// Starts worker preparation for every prompt-history dispatch currently owned by the service.
    pub(super) fn dispatch_pending_agent_prompt_history(&mut self) {
        if let Err(error) = self.service.resume_waiting_agent_loop_continuations() {
            let _ = self.service.append_runtime_diagnostic_event(format!(
                r#"{{"kind":"loop_continuation_reconciliation_failed","error_kind":"{:?}"}}"#,
                error.kind(),
            ));
        }
        self.dispatch_queued_agent_history_preparations();
    }

    /// Transfers already accepted history work without reconciling waiting loops.
    pub(super) fn dispatch_queued_agent_history_preparations(&mut self) {
        let preparations = self.service.take_pending_agent_history_preparations();
        self.dispatch_agent_history_preparations(preparations);
    }

    pub(super) fn dispatch_agent_history_preparations(
        &mut self,
        preparations: Vec<crate::runtime::RuntimeAgentHistoryPreparationDispatch>,
    ) {
        for preparation in preparations {
            let mut dispatch = match preparation {
                crate::runtime::RuntimeAgentHistoryPreparationDispatch::PromptOverlay(
                    mut dispatch,
                ) => {
                    if !self
                        .service
                        .claim_agent_prompt_overlay_preparation(&dispatch)
                    {
                        continue;
                    }
                    let Some(claim) = self.service.issue_prompt_worker_claim(
                        &dispatch.pane_id,
                        &dispatch.conversation_id,
                        dispatch.claim_generation,
                        &dispatch.primary_client_id,
                        dispatch.history_epoch.take(),
                    ) else {
                        continue;
                    };
                    let work = dispatch.work.take();
                    let permit = dispatch.permit.clone();
                    let sender = self.sender.clone();
                    #[cfg(test)]
                    let gate = self
                        .history_workers_for_tests
                        .as_ref()
                        .and_then(|owner| owner.take_overlay_gate());
                    self.spawn_history_worker(async move {
                        #[cfg(test)]
                        if let Some(gate) = gate {
                            gate.started.notify_one();
                            gate.release.notified().await;
                        }
                        let (outcome, receipt, worker_elapsed_ms) = match tokio::time::timeout_at(
                            claim.deadline().into(),
                            tokio::task::spawn_blocking(move || {
                                let _permit = permit;
                                let started = std::time::Instant::now();
                                let outcome = work
                                    .ok_or_else(|| {
                                        crate::MezError::invalid_state(
                                            "prompt overlay work is unavailable",
                                        )
                                    })
                                    .and_then(|work| work.execute())
                                    .map(|prepared| prepared.observe_for_adoption());
                                let receipt = claim.commit(
                                    outcome
                                        .as_ref()
                                        .is_ok_and(|prepared| prepared.admits_prompt()),
                                );
                                let elapsed = u64::try_from(started.elapsed().as_millis())
                                    .unwrap_or(u64::MAX);
                                (outcome, receipt, Some(elapsed))
                            }),
                        )
                        .await
                        {
                            Ok(Ok(completed)) => completed,
                            Err(_) => (
                                Err(crate::MezError::invalid_state(
                                    "prompt overlay preparation expired",
                                )),
                                None,
                                None,
                            ),
                            Ok(Err(error)) => (
                                Err(crate::MezError::invalid_state(format!(
                                    "prompt overlay worker failed: {error}"
                                ))),
                                None,
                                None,
                            ),
                        };
                        dispatch.worker_receipt = receipt;
                        let _ = sender
                            .send(AsyncRuntimeRequestEnvelope::new(
                                AsyncRuntimeRequest::CompleteAgentPromptOverlayPreparation {
                                    dispatch,
                                    outcome: Box::new(outcome),
                                    worker_elapsed_ms,
                                },
                            ))
                            .await;
                    });
                    continue;
                }
                crate::runtime::RuntimeAgentHistoryPreparationDispatch::Prompt(dispatch) => {
                    *dispatch
                }
                crate::runtime::RuntimeAgentHistoryPreparationDispatch::LoopContinuation(work) => {
                    match self.service.claim_loop_continuation_source(&work) {
                        Ok(true) => {}
                        Ok(false) => continue,
                        Err(error) => {
                            let _ = self.service.append_agent_error_text_to_terminal_buffer(
                                work.pane(),
                                error.message(),
                            );
                            continue;
                        }
                    }
                    let sender = self.sender.clone();
                    self.spawn_history_worker(async move {
                        #[cfg(test)]
                        let probe = work.preparation_probe_for_tests();
                        #[cfg(test)]
                        if let Some((started, release)) = &probe {
                            started.notify_one();
                            release.notified().await;
                        }
                        let source = work.clone();
                        let result = tokio::task::spawn_blocking(move || {
                            #[cfg(test)]
                            if let Some((started, _)) = &probe {
                                started.notify_one();
                            }
                            source.execute()
                        })
                        .await
                        .map_err(|error| {
                            crate::MezError::invalid_state(format!(
                                "loop continuation source worker failed: {error}"
                            ))
                        })
                        .and_then(|read| read);
                        let _ = sender
                            .send(AsyncRuntimeRequestEnvelope::new(
                                AsyncRuntimeRequest::CompleteLoopContinuationSource {
                                    work,
                                    result: Box::new(result),
                                },
                            ))
                            .await;
                    });
                    continue;
                }
            };
            if !self
                .service
                .claim_agent_prompt_history_preparation(&dispatch)
            {
                continue;
            }
            let Some(claim) = self.service.issue_prompt_worker_claim(
                &dispatch.pane_id,
                &dispatch.conversation_id,
                dispatch.claim_generation,
                &dispatch.primary_client_id,
                dispatch.history_epoch.take(),
            ) else {
                continue;
            };
            let policy_work = self.service.capture_prompt_history_policy_work(&dispatch);
            let context_work = self.service.capture_prompt_context_read(&dispatch);
            let sender = self.sender.clone();
            #[cfg(test)]
            let native_gate = self
                .history_workers_for_tests
                .as_ref()
                .and_then(|owner| owner.take_native_prompt_gate());
            #[cfg(test)]
            let decode_probe = self
                .history_workers_for_tests
                .as_ref()
                .and_then(|owner| owner.take_prompt_decode_probe());
            self.spawn_history_worker(async move {
                #[cfg(test)]
                if let (Some(started), Some(release)) = (
                    dispatch.prompt_history_preparation_started.as_ref(),
                    dispatch.prompt_history_preparation_release.as_ref(),
                ) {
                    started.notify_one();
                    release.notified().await;
                }
                // Hold the slot inside the native task, even if the async
                // waiter or the logical prompt owner is cancelled.
                let history_work = std::mem::take(&mut dispatch.history_work);
                let permit = dispatch.permit.take();
                let prepared = tokio::time::timeout_at(
                    claim.deadline().into(),
                    tokio::task::spawn_blocking(move || {
                        let _permit = permit;
                        #[cfg(test)]
                        if let Some(gate) = native_gate {
                            gate.started.notify_one();
                            let _ = gate.release.blocking_recv();
                        }
                        #[cfg(test)]
                        let decode_before = decode_probe
                            .as_ref()
                            .map(|_| mez_transcript_store::transcript_decode_work());
                        let started = std::time::Instant::now();
                        let history =
                            crate::runtime::execute_runtime_agent_prompt_history_work(history_work);
                        let (history, context_inputs) = match history {
                            Ok(history) => match context_work.execute() {
                                Ok(inputs) => (Ok(history), Some(inputs)),
                                Err(error) => (Err(error), None),
                            },
                            Err(error) => (Err(error), None),
                        };
                        // Trust contraction is independent of a successful history
                        // or context read. A refusal can carry policy evidence.
                        let policy = policy_work.observe();
                        let receipt = claim.commit(history.is_ok() && policy.admits_prompt());
                        let elapsed_ms =
                            u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
                        #[cfg(test)]
                        if let Some((probe, (rows, bytes))) = decode_probe.zip(decode_before) {
                            let after = mez_transcript_store::transcript_decode_work();
                            let _ = probe.send((after.0 - rows, after.1 - bytes));
                        }
                        (history, policy, context_inputs, receipt, elapsed_ms)
                    }),
                )
                .await;
                let (history, worker_elapsed_ms) = match prepared {
                    Ok(Ok((history, policy, context_inputs, receipt, elapsed_ms))) => {
                        dispatch.policy_observation = Some(Box::new(policy));
                        dispatch.context_inputs = context_inputs;
                        dispatch.worker_receipt = receipt;
                        (history, Some(elapsed_ms))
                    }
                    Err(_) => (
                        Err(crate::MezError::invalid_state(
                            "prompt history preparation expired",
                        )),
                        None,
                    ),
                    Ok(Err(error)) => (
                        Err(crate::error::MezError::invalid_state(format!(
                            "prompt history worker failed: {error}"
                        ))),
                        None,
                    ),
                };
                let _ = sender
                    .send(AsyncRuntimeRequestEnvelope::new(
                        AsyncRuntimeRequest::CompleteAgentPromptHistoryPreparation {
                            dispatch,
                            history,
                            worker_elapsed_ms,
                        },
                    ))
                    .await;
            });
        }
    }

    /// Executes admitted manual source preparation under its retained capacity
    /// permit. Logical cancellation does not release an in-flight blocking read;
    /// only exact actor completion may adopt it into provider work.
    pub(super) fn dispatch_manual_compaction_preparations(&mut self) {
        for work in self.service.take_manual_compaction_preparations() {
            let sender = self.sender.clone();
            self.spawn_history_worker(async move {
                #[cfg(test)]
                if let Some((started, release, _)) = work.probe.as_ref() {
                    started.notify_one();
                    release.notified().await;
                }
                let read_work = work.clone();
                let result = tokio::task::spawn_blocking(move || read_work.execute_source())
                    .await
                    .map_err(|error| {
                        crate::error::MezError::invalid_state(format!(
                            "manual compaction source worker failed: {error}"
                        ))
                    })
                    .and_then(|result| result);
                let _ = sender
                    .send(AsyncRuntimeRequestEnvelope::new(
                        AsyncRuntimeRequest::CompleteManualCompactionPreparation {
                            work,
                            result: Box::new(result),
                        },
                    ))
                    .await;
            });
        }
        for work in self.service.take_manual_compaction_requests() {
            let sender = self.sender.clone();
            self.spawn_history_worker(async move {
                #[cfg(test)]
                if let Some((started, release, _)) = work.probe.as_ref() {
                    started.notify_one();
                    release.notified().await;
                }
                let construction = work.clone();
                let result = tokio::task::spawn_blocking(move || construction.execute_request())
                    .await
                    .map_err(|error| {
                        crate::error::MezError::invalid_state(format!(
                            "manual compaction request worker failed: {error}"
                        ))
                    })
                    .and_then(|result| result);
                let _ = sender
                    .send(AsyncRuntimeRequestEnvelope::new(
                        AsyncRuntimeRequest::CompleteManualCompactionRequest {
                            work: Box::new(work),
                            result: Box::new(result),
                        },
                    ))
                    .await;
            });
        }
    }

    /// Checks retained chronology outside the actor, one candidate per conversation.
    pub(super) fn dispatch_bookkeeping_candidates(&mut self) {
        for work in self.service.claim_bookkeeping_candidates() {
            let sender = self.sender.clone();
            self.spawn_history_worker(async move {
                let read_work = work.clone();
                let history = tokio::task::spawn_blocking(move || read_work.execute())
                    .await
                    .map_err(|error| {
                        crate::error::MezError::invalid_state(format!(
                            "bookkeeping worker failed: {error}"
                        ))
                    })
                    .and_then(|history| history);
                let _ = sender
                    .send(AsyncRuntimeRequestEnvelope::new(
                        AsyncRuntimeRequest::CompleteBookkeepingCandidate { work, history },
                    ))
                    .await;
            });
        }
    }

    /// Removes one clipboard route only when the requesting event-stream
    /// generation still owns it.
    pub(super) fn cleanup_client_clipboard_route(
        &mut self,
        client_id: mez_core::ids::ClientId,
        generation: u64,
    ) -> bool {
        if self.client_clipboard_route_generations.get(&client_id) != Some(&generation) {
            return false;
        }
        self.client_clipboard_route_generations.remove(&client_id);
        self.client_clipboard_sequences.remove(&client_id);
        self.client_clipboard_routes.remove(&client_id).is_some()
    }

    /// Settles cancellation ownership on the serialized actor, using ordinary
    /// exact-client event reduction. Cleanup errors remain visible without
    /// leaking client identifiers, transport payloads, or arbitrary diagnostics.
    pub(super) async fn apply_transport_cancellation_cleanup(
        &mut self,
        cleanup: super::ClientClipboardRouteCleanup,
    ) {
        match cleanup {
            super::ClientClipboardRouteCleanup::Clipboard {
                client_id,
                generation,
            } => {
                self.cleanup_client_clipboard_route(client_id, generation);
            }
            super::ClientClipboardRouteCleanup::Connection {
                mut connection,
                route_result,
                reply,
            } => {
                let previous_lifecycle_state = self.service.lifecycle_state();
                let route_result = route_result.and(connection.deactivate_x11_route().map(|_| ()));
                let result = if let Some(client_id) = connection.take_disconnect_client_id() {
                    let mut batch = super::RuntimeEventBatch::new();
                    batch.push(super::RuntimeEvent::Client(
                        super::ClientEvent::Disconnected {
                            client_id,
                            reason: "routed control connection ended".to_string(),
                        },
                    ));
                    let result = Box::pin(self.apply_runtime_event_batch(batch))
                        .await
                        .map(|_| ());
                    self.notify_event_delivery();
                    result.and(route_result)
                } else {
                    route_result
                };
                if result.is_err() {
                    eprintln!("mez: routed attachment cleanup failed");
                }
                self.notify_lifecycle_state_if_changed(previous_lifecycle_state);
                if let Some(reply) = reply {
                    let _ = reply.send(result);
                }
            }
        }
    }

    /// Captures the exact client view identity used to fence worker rendering.
    pub(super) fn client_render_token(
        &mut self,
        client_id: &mez_core::ids::ClientId,
        role: mez_mux::presentation::ClientViewRole,
    ) -> crate::Result<Option<AsyncClientRenderToken>> {
        let crate::runtime::RuntimeClientRenderIdentity {
            view_source_client_id,
            window_id,
            navigation_revision,
            layout_revision,
            presentation_revision,
            external_editor_session,
            pane_render_generations,
        } = self.service.client_render_identity(client_id, role)?;
        Ok(Some(AsyncClientRenderToken {
            client_id: client_id.clone(),
            view_source_client_id,
            window_id,
            navigation_revision,
            layout_revision,
            presentation_revision,
            external_editor_session,
            pane_render_generations,
        }))
    }

    /// Reports whether a planned step contains coordinates resolved from a frame.
    pub(super) fn step_uses_render_coordinates(step: &AttachedTerminalClientStepPlan) -> bool {
        step.actions.iter().any(|action| {
            matches!(
                action,
                crate::host::terminal::TerminalClientLoopAction::HandleMouse(
                    crate::host::terminal::MouseAction::FocusWindow { .. }
                        | crate::host::terminal::MouseAction::FocusGroup { .. }
                        | crate::host::terminal::MouseAction::PressWindowAction { .. }
                        | crate::host::terminal::MouseAction::ReleaseWindowAction { .. }
                        | crate::host::terminal::MouseAction::OpenPaneAgentStatusSelector { .. }
                        | crate::host::terminal::MouseAction::OpenPaneAgentStatusSelectorIdentity { .. }
                        | crate::host::terminal::MouseAction::HoverPaneAgentStatusSelector { .. }
                        | crate::host::terminal::MouseAction::SelectPaneAgentStatusSelector { .. }
                        | crate::host::terminal::MouseAction::BeginDisplayOverlaySelection { .. }
                        | crate::host::terminal::MouseAction::UpdateDisplayOverlaySelection { .. }
                        | crate::host::terminal::MouseAction::FinishDisplayOverlaySelection { .. }
                        | crate::host::terminal::MouseAction::SelectDisplayOverlay { .. }
                        | crate::host::terminal::MouseAction::FocusPane(_)
                        | crate::host::terminal::MouseAction::FocusPaneOnly(_)
                        | crate::host::terminal::MouseAction::PasteClipboard(_)
                        | crate::host::terminal::MouseAction::ShowWindowChooser { .. }
                        | crate::host::terminal::MouseAction::ResizePane { .. }
                        | crate::host::terminal::MouseAction::CopySelectionStart(_)
                        | crate::host::terminal::MouseAction::CopyWord(_)
                        | crate::host::terminal::MouseAction::CopySelectionUpdate(_)
                        | crate::host::terminal::MouseAction::CopySelectionFinish(_)
                        | crate::host::terminal::MouseAction::ScrollHistory { .. }
                )
            )
        })
    }

    /// Resolves terminal configuration for one exact client's prepared view.
    fn resolve_terminal_client_config_snapshot_for_client(
        &self,
        client_id: &mez_core::ids::ClientId,
        input: AsyncTerminalClientConfigInput,
    ) -> crate::Result<AsyncTerminalClientConfigSnapshot> {
        match input {
            AsyncTerminalClientConfigInput::Snapshot(snapshot)
                if snapshot.generation() == self.terminal_config_generation
                    && snapshot.client_id() == Some(client_id) =>
            {
                Ok(snapshot)
            }
            AsyncTerminalClientConfigInput::Raw(config) => self
                .service
                .terminal_client_loop_config(*config)
                .map(|config| {
                    AsyncTerminalClientConfigSnapshot::new_for_client(
                        self.terminal_config_generation,
                        client_id.clone(),
                        config,
                    )
                }),
            AsyncTerminalClientConfigInput::Snapshot(snapshot) => self
                .service
                .terminal_client_loop_config(snapshot.config().clone())
                .map(|config| {
                    AsyncTerminalClientConfigSnapshot::new_for_client(
                        self.terminal_config_generation,
                        client_id.clone(),
                        config,
                    )
                }),
        }
    }

    /// Resolves stale terminal configuration while reusing current snapshots.
    fn resolve_terminal_client_config_snapshot(
        &self,
        input: AsyncTerminalClientConfigInput,
    ) -> crate::Result<AsyncTerminalClientConfigSnapshot> {
        match input {
            AsyncTerminalClientConfigInput::Snapshot(snapshot)
                if snapshot.generation() == self.terminal_config_generation =>
            {
                Ok(snapshot)
            }
            AsyncTerminalClientConfigInput::Raw(config) => self
                .service
                .terminal_client_loop_config(*config)
                .map(|config| {
                    AsyncTerminalClientConfigSnapshot::new(self.terminal_config_generation, config)
                }),
            AsyncTerminalClientConfigInput::Snapshot(snapshot) => self
                .service
                .terminal_client_loop_config(snapshot.config().clone())
                .map(|config| {
                    AsyncTerminalClientConfigSnapshot::new(self.terminal_config_generation, config)
                }),
        }
    }

    /// Dispatches MMP and shutdown without constructing the unrelated async
    /// request future. Every accepted envelope still receives the run loop's
    /// common accounting, reconciliation and receipt-admission suffix. The
    /// run loop partitions ownership by discriminant without copying or
    /// returning a large non-MMP request through this synchronous frame.
    ///
    /// Keeping these synchronous arms outside `handle_request` also prevents
    /// raw lease and fanout temporaries from contributing to its native poll
    /// stack while an unrelated stop command cancels an external worker.
    pub(super) fn dispatch_message_request(&mut self, request: AsyncRuntimeRequest) -> bool {
        match request {
            AsyncRuntimeRequest::HandleMessageInput {
                input,
                admission,
                max_content_length,
                connection,
                now_ms,
                owner,
                reply,
            } => {
                self.handle_raw_message_input(
                    input,
                    max_content_length,
                    connection,
                    now_ms,
                    owner,
                    reply,
                );
                drop(admission);
                false
            }
            AsyncRuntimeRequest::RetireMessageConnection { agent_id, reply } => {
                let result = self.retire_raw_message_identity(&agent_id);
                let _ = reply.send(result);
                false
            }
            AsyncRuntimeRequest::MessageFanoutReadyFor {
                recipient,
                written_through,
                now_ms,
                limit,
                reply,
            } => {
                let recipient = self.message_state.leases.recipient(&recipient);
                if let Some(sequence) = written_through {
                    match self
                        .service
                        .message_service()
                        .recipient_has_unsettled_written_prefix(&recipient, sequence)
                    {
                        Ok(true) => {
                            let _ = reply.send(Ok(None));
                            return false;
                        }
                        Err(error) => {
                            let _ = reply.send(Err(error.into()));
                            return false;
                        }
                        Ok(false) => {}
                    }
                }
                self.message_fanout_request(recipient, now_ms, limit, reply);
                false
            }
            #[cfg(test)]
            AsyncRuntimeRequest::AcknowledgeMessageFanout { batch, reply } => {
                self.acknowledge_message_fanout(batch, reply);
                false
            }
            AsyncRuntimeRequest::Shutdown { reply } => self.begin_message_custody_shutdown(reply),
            _ => unreachable!("only MMP and shutdown enter synchronous message dispatch"),
        }
    }

    /// Handles the asynchronous remainder of serialized actor requests.
    /// Callers must first use `dispatch_message_request`: MMP and shutdown are
    /// synchronous owners and cannot enter this poll frame. Violating that
    /// internal routing invariant panics rather than silently losing a reply.
    /// Ordinary request failures are returned through their owned reply channel.
    pub(super) async fn handle_request(&mut self, request: AsyncRuntimeRequest) -> bool {
        match request {
            #[cfg(test)]
            AsyncRuntimeRequest::PanicForTests { reply: _reply } => {
                panic!("PRIVATE_RUNTIME_PANIC_TEST_PAYLOAD");
            }
            #[cfg(test)]
            AsyncRuntimeRequest::QueueServiceTranscriptForTests { effect, reply } => {
                assert!(matches!(
                    &effect,
                    RuntimeSideEffect::PersistTranscriptEntries { .. }
                ));
                let previous_id = self.side_effect_routes.next_transcript_claim_id();
                self.service.queue_transcript_for_tests(effect);
                match self.queue_fitting_deferred_service_side_effects() {
                    Ok(queued) => {
                        if let Some(TranscriptReceiptReply::SideEffects(reply, queued)) = self
                            .start_transcript_receipt_admission(
                                previous_id,
                                TranscriptReceiptReply::SideEffects(reply, queued),
                            )
                        {
                            let _ = reply.send(Ok(queued));
                        }
                    }
                    Err(error) => {
                        let _ = reply.send(Err(error));
                    }
                }
                false
            }
            #[cfg(test)]
            AsyncRuntimeRequest::OwnsTranscriptClaimForTests { batch, path, reply } => {
                let _ = reply.send(
                    self.side_effect_routes
                        .retains_transcript_claim_for_tests(&batch, &path),
                );
                false
            }
            #[cfg(test)]
            AsyncRuntimeRequest::HasReadyTranscriptAppendForTests {
                limit,
                matches,
                reply,
            } => {
                let _ = reply.send(
                    self.side_effect_routes
                        .has_ready_transcript_append_for_tests(limit, matches.as_ref()),
                );
                false
            }
            AsyncRuntimeRequest::SetHostRoutedIrohDiagnostics { diagnostics, reply } => {
                self.service.set_host_routed_iroh_diagnostics(diagnostics);
                let _ = reply.send(());
                false
            }
            AsyncRuntimeRequest::LifecycleState { reply } => {
                let _ = reply.send(self.service.lifecycle_state());
                false
            }
            AsyncRuntimeRequest::PowerInhibitionStatus { reply } => {
                let _ = reply.send(self.service.power_inhibition_status());
                false
            }
            AsyncRuntimeRequest::CreateHostCheckpoint {
                snapshots,
                snapshot_id,
                name,
                reply,
            } => {
                self.create_host_checkpoint(snapshots, snapshot_id, name, reply);
                false
            }
            AsyncRuntimeRequest::Metrics { reply } => {
                let _ = reply.send(self.current_metrics_snapshot());
                false
            }
            AsyncRuntimeRequest::RecordLatencyPhase { phase, elapsed_ms } => {
                self.metrics.record_phase_latency(phase, elapsed_ms);
                false
            }
            #[cfg(test)]
            AsyncRuntimeRequest::WriteInputToPane {
                primary_client_id,
                pane_id,
                input,
                reply,
            } => {
                let result = self
                    .service
                    .write_input_to_pane(&primary_client_id, Some(&pane_id), &input)
                    .and_then(|dispatch| {
                        self.queue_deferred_pane_io_side_effects_from_service()?;
                        Ok(dispatch)
                    });
                let _ = reply.send(result);
                false
            }
            #[cfg(test)]
            AsyncRuntimeRequest::ManagedShellLifecycleState { pane_id, reply } => {
                let _ = reply.send((
                    self.service.agent_subshell_is_active(&pane_id),
                    self.service.pane_bootstrap_is_pending_for_tests(&pane_id),
                    self.service
                        .managed_shell_parent_restoration_is_pending_for_tests(&pane_id),
                ));
                false
            }
            #[cfg(test)]
            AsyncRuntimeRequest::PaneCertificationSnapshot { pane_id, reply } => {
                let _ = reply.send(crate::host::async_runtime::AsyncPaneCertificationSnapshot {
                    pane_present: self.service.session().windows().iter().any(|window| {
                        window
                            .panes()
                            .iter()
                            .any(|pane| pane.id.as_str() == pane_id)
                    }),
                    child_active: self.service.agent_subshell_is_active(&pane_id),
                    bootstrap_pending: self.service.pane_bootstrap_is_pending_for_tests(&pane_id),
                    foreign_bootstrap_phase: self
                        .service
                        .foreign_shell_bootstrap_phase_for_tests(&pane_id),
                    certification_pending: self
                        .service
                        .pane_agent_subshell_certification_is_pending(&pane_id),
                    environment_signature_present: self
                        .service
                        .pane_environment_signature(&pane_id)
                        .is_some(),
                    running_shell_transactions: self
                        .service
                        .running_shell_transactions_for_tests()
                        .len(),
                    readiness: self.service.pane_readiness_state(&pane_id),
                    certification_rejection: self
                        .service
                        .pane_agent_subshell_certification_rejection(&pane_id),
                    foreground_certified_shell: self
                        .service
                        .pane_foreground_certified_shell_state(&pane_id),
                    shell_interaction_generation: self
                        .service
                        .pane_shell_interaction_generation_for_tests(&pane_id),
                    foreground_diagnostic: self
                        .service
                        .pane_foreground_process_diagnostic(&pane_id)
                        .json(),
                });
                false
            }
            #[cfg(test)]
            AsyncRuntimeRequest::ManagedShellProcessScreenText { pane_id, reply } => {
                let text = self
                    .service
                    .process_pane_screen(&pane_id)
                    .map(|screen| screen.normal_content_lines().join("\n"))
                    .unwrap_or_default();
                let _ = reply.send(text);
                false
            }
            #[cfg(test)]
            AsyncRuntimeRequest::ManagedZshAdmissionReady { pane_id, reply } => {
                let _ = reply.send(
                    self.service
                        .managed_zsh_admission_is_ready_for_tests(&pane_id),
                );
                false
            }
            AsyncRuntimeRequest::RenderClientView {
                role,
                client_size,
                config,
                reply,
            } => {
                self.metrics.render_client_view_requests =
                    self.metrics.render_client_view_requests.saturating_add(1);
                let result = self
                    .service
                    .render_client_view(role, client_size, &config)
                    .and_then(|view| {
                        let effects = self
                            .service
                            .drain_status_pill_refresh_transition()
                            .side_effects;
                        if !effects.is_empty() {
                            self.queue_runtime_side_effects(effects)?;
                        }
                        Ok(view)
                    });
                let _ = reply.send(result);
                false
            }
            AsyncRuntimeRequest::RenderClientFrame {
                client_id,
                role,
                client_size,
                config,
                render,
                reply,
            } => {
                if render {
                    self.metrics.render_client_frame_requests =
                        self.metrics.render_client_frame_requests.saturating_add(1);
                }
                let result = self
                    .service
                    .prepare_client_render(&client_id, role)
                    .and_then(|()| {
                        self.resolve_terminal_client_config_snapshot_for_client(&client_id, config)
                    })
                    .and_then(|config| {
                        let (view, presentation_ids) = if render {
                            self.service
                                .render_client_view_for_client_with_resolved_config_and_receipts(
                                    &client_id,
                                    role,
                                    client_size,
                                    config.config(),
                                )?
                        } else {
                            (None, Vec::new())
                        };
                        let render_token = if render {
                            self.client_render_token(&client_id, role)?
                        } else {
                            None
                        };
                        let effects = self
                            .service
                            .drain_status_pill_refresh_transition()
                            .side_effects;
                        if !effects.is_empty() {
                            self.queue_runtime_side_effects(effects)?;
                        }
                        Ok(AsyncRenderedClientFrame {
                            config,
                            render_token,
                            presentation_ids,
                            view,
                        })
                    });
                let _ = reply.send(result);
                false
            }
            AsyncRuntimeRequest::CaptureClientRenderWork {
                client_id,
                role,
                client_size,
                config,
                reply,
            } => {
                self.metrics.render_client_frame_requests =
                    self.metrics.render_client_frame_requests.saturating_add(1);
                let result = self
                    .service
                    .prepare_client_render(&client_id, role)
                    .and_then(|()| {
                        self.resolve_terminal_client_config_snapshot_for_client(&client_id, config)
                    })
                    .and_then(|config| {
                        let render_token = self.client_render_token(&client_id, role)?;
                        let snapshot = self.service.capture_client_render_snapshot(
                            &client_id,
                            role,
                            client_size,
                            config.config(),
                        )?;
                        let apply_overlays = snapshot.requires_actor_overlays();
                        Ok(
                            crate::host::async_runtime::actor_types::AsyncClientRenderWork {
                                client_id,
                                role,
                                render_token,
                                config,
                                snapshot,
                                apply_overlays,
                                #[cfg(test)]
                                composition_started: self
                                    .service
                                    .client_render_composition_probe_for_tests()
                                    .0,
                                #[cfg(test)]
                                composition_release: self
                                    .service
                                    .client_render_composition_probe_for_tests()
                                    .1,
                            },
                        )
                    });
                let _ = reply.send(result);
                false
            }
            AsyncRuntimeRequest::CompleteClientRenderWork { work, view, reply } => {
                let result = self
                    .service
                    .prepare_client_render(&work.client_id, work.role)
                    .and_then(|()| {
                        if work.config.generation() != self.terminal_config_generation
                            || self.client_render_token(&work.client_id, work.role)?
                                != work.render_token
                        {
                            return Err(crate::MezError::conflict(
                                "client render work became stale",
                            ));
                        }
                        if work.apply_overlays {
                            self.service.complete_client_render_snapshot(
                                work.role,
                                work.config.config(),
                                view,
                            )
                        } else {
                            Ok((view, Vec::new()))
                        }
                    })
                    .and_then(|(view, presentation_ids)| {
                        let effects = self
                            .service
                            .drain_status_pill_refresh_transition()
                            .side_effects;
                        if !effects.is_empty() {
                            self.queue_runtime_side_effects(effects)?;
                        }
                        Ok(AsyncRenderedClientFrame {
                            config: work.config,
                            render_token: work.render_token,
                            presentation_ids,
                            view,
                        })
                    });
                let _ = reply.send(result);
                false
            }
            AsyncRuntimeRequest::CaptureIrohClientRenderWork { client_id, reply } => {
                self.metrics.render_client_frame_requests =
                    self.metrics.render_client_frame_requests.saturating_add(1);
                let result = (|| {
                    let Some(client_size) = self.attached_client_size(&client_id)? else {
                        return Ok(None);
                    };
                    let role = match self
                        .service
                        .session()
                        .clients()
                        .iter()
                        .find(|client| client.id == client_id)
                        .map(|client| client.role)
                    {
                        Some(mez_mux::session::ClientRole::Primary) => {
                            mez_mux::presentation::ClientViewRole::Primary
                        }
                        Some(mez_mux::session::ClientRole::Observer) => {
                            mez_mux::presentation::ClientViewRole::Observer
                        }
                        _ => return Ok(None),
                    };
                    self.service.prepare_client_render(&client_id, role)?;
                    let config = self.resolve_terminal_client_config_snapshot_for_client(
                        &client_id,
                        AsyncTerminalClientConfigInput::Raw(Box::default()),
                    )?;
                    let render_token = self.client_render_token(&client_id, role)?;
                    let snapshot = self.service.capture_client_render_snapshot(
                        &client_id,
                        role,
                        client_size,
                        config.config(),
                    )?;
                    let apply_overlays = snapshot.requires_actor_overlays();
                    Ok(Some(
                        crate::host::async_runtime::actor_types::AsyncClientRenderWork {
                            client_id,
                            role,
                            render_token,
                            config,
                            snapshot,
                            apply_overlays,
                            #[cfg(test)]
                            composition_started: self
                                .service
                                .client_render_composition_probe_for_tests()
                                .0,
                            #[cfg(test)]
                            composition_release: self
                                .service
                                .client_render_composition_probe_for_tests()
                                .1,
                        },
                    ))
                })();
                let _ = reply.send(result);
                false
            }
            AsyncRuntimeRequest::CompleteIrohClientRenderWork {
                work,
                view,
                invalidate_output,
                reply,
            } => {
                let result = self
                    .service
                    .prepare_client_render(&work.client_id, work.role)
                    .and_then(|()| {
                        if work.config.generation() != self.terminal_config_generation
                            || self.client_render_token(&work.client_id, work.role)?
                                != work.render_token
                        {
                            return Err(crate::MezError::conflict(
                                "Iroh client render work became stale",
                            ));
                        }
                        if work.apply_overlays {
                            self.service.complete_client_render_snapshot(
                                work.role,
                                work.config.config(),
                                view,
                            )
                        } else {
                            Ok((view, Vec::new()))
                        }
                    })
                    .and_then(|(view, presentation_ids)| {
                        let Some(view) = view else {
                            return Ok(None);
                        };
                        let iroh_status_slot = self
                            .service
                            .terminal_iroh_status_slot(&view, work.config.config());
                        let event_cutoff = self
                            .service
                            .event_log()
                            .map(|event_log| event_log.latest_event_id())
                            .unwrap_or(0);
                        let effects = self
                            .service
                            .drain_status_pill_refresh_transition()
                            .side_effects;
                        if !effects.is_empty() {
                            self.queue_runtime_side_effects(effects)?;
                        }
                        self.ensure_client_render_timers(&work.client_id)?;
                        Ok(Some(AsyncIrohRenderSnapshot {
                            view,
                            render_rate_limit_fps: work.config.config().render_rate_limit_fps,
                            presentation_ids,
                            iroh_status_slot,
                            event_cutoff,
                            invalidate_output,
                        }))
                    });
                let _ = reply.send(result);
                false
            }
            AsyncRuntimeRequest::AcknowledgeZenFocusLabelPresentations {
                client_id,
                presentation_ids,
                presented_at_ms,
                reply,
            } => {
                let changed = self.service.acknowledge_zen_focus_label_presentations(
                    &client_id,
                    &presentation_ids,
                    presented_at_ms,
                );
                let result = if changed {
                    self.ensure_client_render_timers(&client_id)
                } else {
                    Ok(0)
                };
                let _ = reply.send(result);
                false
            }
            AsyncRuntimeRequest::RenderClientSideEffect {
                client_id,
                reason,
                config,
                status,
                cursor_blink_elapsed_ms,
                reply,
            } => {
                let result = self.render_client_side_effect(
                    client_id,
                    reason,
                    config,
                    status,
                    cursor_blink_elapsed_ms,
                );
                let _ = reply.send(result);
                false
            }
            AsyncRuntimeRequest::EnsureClientRenderTimers { client_id, reply } => {
                let result = self.ensure_client_render_timers(&client_id);
                let _ = reply.send(result);
                false
            }
            AsyncRuntimeRequest::TerminalClientLoopConfigSnapshot { config, reply } => {
                let result = self.resolve_terminal_client_config_snapshot(config);
                let _ = reply.send(result);
                false
            }
            AsyncRuntimeRequest::HandleControlInput {
                input,
                max_content_length,
                mut connection,
                retain_connection_cleanup,
                caller_lifetime,
                reply,
            } => {
                let status_previous_id = self.side_effect_routes.next_transcript_claim_id();
                let status_previous_lifecycle = self.service.lifecycle_state();
                if let Ok((body, consumed)) = decode_control_frame(&input, max_content_length)
                    && let Some(prepared) =
                        self.service.prepare_status_control_work(&body, &connection)
                {
                    match prepared {
                        Ok(work) => {
                            let completion = AsyncRuntimeRequest::CompleteStatusControlInput {
                                work: Some(Box::new(work.clone())),
                                result: Ok(String::new()),
                                connection,
                                output_prefix: Vec::new(),
                                consumed_prefix: consumed,
                                remaining_input: input[consumed..].to_vec(),
                                max_content_length,
                                snapshots: None,
                                caller_lifetime,
                                previous_lifecycle: status_previous_lifecycle,
                                reply,
                            };
                            self.admit_status_control_query(
                                status_previous_id,
                                Some(Box::new(work)),
                                completion,
                            );
                        }
                        Err(body) => {
                            self.admit_status_control_query(
                                status_previous_id,
                                None,
                                AsyncRuntimeRequest::CompleteStatusControlInput {
                                    work: None,
                                    result: Ok(body),
                                    output_prefix: Vec::new(),
                                    consumed_prefix: consumed,
                                    remaining_input: input[consumed..].to_vec(),
                                    max_content_length,
                                    snapshots: None,
                                    caller_lifetime,
                                    connection,
                                    previous_lifecycle: status_previous_lifecycle,
                                    reply,
                                },
                            );
                        }
                    }
                    return false;
                }
                if let Some((id, consumed, prepared)) =
                    self.prepare_external_enrollment_input(&input, max_content_length, &connection)
                {
                    self.dispatch_external_enrollment_observation(
                        id,
                        prepared,
                        connection,
                        Vec::new(),
                        consumed,
                        reply,
                    );
                    return false;
                }
                #[cfg(target_os = "linux")]
                if let Some((id, consumed, prepared)) =
                    self.prepare_copilot_classic_input(&input, max_content_length, &connection)
                {
                    self.dispatch_copilot_classic(
                        id,
                        prepared,
                        connection,
                        Vec::new(),
                        consumed,
                        reply,
                    );
                    return false;
                }
                if let Some((id, consumed, prepared)) =
                    self.prepare_external_source_end_input(&input, max_content_length, &connection)
                {
                    self.dispatch_external_source_end(
                        id,
                        prepared,
                        connection,
                        Vec::new(),
                        consumed,
                        reply,
                    );
                    return false;
                }
                if let Some((id, consumed, prepared)) =
                    self.prepare_external_usage_begin_input(&input, max_content_length, &connection)
                {
                    self.dispatch_external_usage_begin(
                        id,
                        prepared,
                        connection,
                        Vec::new(),
                        consumed,
                        reply,
                    );
                    return false;
                }
                if let Ok((body, consumed)) = decode_control_frame(&input, max_content_length)
                    && let Ok(request) = crate::control::parse_json_rpc_request(&body)
                    && matches!(
                        request.method.as_str(),
                        "agent/external/usage"
                            | "agent/external/usage-end"
                            | "agent/external/opencode-observation"
                    )
                {
                    let prepared = if consumed == input.len()
                        && (!matches!(
                            request.method.as_str(),
                            "agent/external/usage-end" | "agent/external/opencode-observation"
                        ) || body.len() <= 8192)
                    {
                        if request.method == "agent/external/usage-end" {
                            self.service
                                .prepare_external_usage_end(&request, &connection)
                        } else if request.method == "agent/external/opencode-observation" {
                            self.service
                                .prepare_external_opencode_observation(&request, &connection)
                        } else {
                            self.service.prepare_external_usage(&request, &connection)
                        }
                    } else {
                        Err(MezError::invalid_args(
                            "external usage requires one control frame per request",
                        ))
                    };
                    match prepared {
                        Ok(work) => self.dispatch_external_usage_commit(
                            work,
                            connection,
                            Vec::new(),
                            consumed,
                            reply,
                        ),
                        Err(error) => {
                            let body = crate::runtime::runtime_json_rpc_error(
                                &request.id,
                                error.kind(),
                                error.message(),
                            );
                            let _ = reply.send(Ok(AsyncControlInputResult {
                                output: encode_control_body(&body),
                                consumed: input.len(),
                                connection,
                                connection_cleanup: None,
                                terminal_lifecycle_flush: None,
                            }));
                        }
                    }
                    return false;
                }
                let previous_lifecycle_state = self.service.lifecycle_state();
                let previous_id = self.side_effect_routes.next_transcript_claim_id();
                // Every frame re-enters actor admission so later history work
                // cannot hide behind an ordinary synchronous first frame.
                let frame_len = decode_control_frame(&input, max_content_length)
                    .map(|(_, consumed)| consumed)
                    .unwrap_or(input.len());
                self.record_terminal_control_request_metrics(
                    &input[..frame_len],
                    max_content_length,
                );
                let reload_admission = if let Ok((body, consumed)) =
                    decode_control_frame(&input, max_content_length)
                    && crate::control::parse_json_rpc_request(&body)
                        .is_ok_and(|request| request.method == "config/reload")
                {
                    self.service
                        .prepare_runtime_snapshot_control_async_work(&body, &connection)
                        .map(|prepared| (prepared, consumed))
                } else {
                    None
                };
                if let Some((Ok(work), consumed)) = reload_admission {
                    if let Err(error) = self
                        .service
                        .bind_runtime_x11_proxy_for_connection(&mut connection)
                    {
                        self.service.remember_runtime_reload_refusal(
                            &work.request,
                            &work.caller_client_id,
                            error.clone(),
                        );
                        let _ = reply.send(Err(error));
                        return false;
                    }
                    let sender = self.sender.clone();
                    let remaining_input = input[consumed..].to_vec();
                    tokio::spawn(async move {
                        let outcome = execute_snapshot_control_async_work(None, &work).await;
                        let _ = sender
                            .send(AsyncRuntimeRequestEnvelope::new(
                                AsyncRuntimeRequest::CompleteSnapshotControlInput {
                                    message_restore_drained: false,
                                    consumed_prefix: consumed,
                                    output_prefix: Vec::new(),
                                    remaining_input,
                                    max_content_length,
                                    snapshots: None,
                                    retain_connection_cleanup,
                                    caller_lifetime,
                                    connection,
                                    work,
                                    outcome: Box::new(outcome),
                                    reply,
                                },
                            ))
                            .await;
                    });
                    return false;
                }
                let transition_result = if let Some((Err(body), consumed)) = reload_admission {
                    // Admission already answered this frame. In particular an
                    // unreserved reload must not fall through to direct apply.
                    Ok((encode_control_body(&body), consumed, Default::default()))
                } else {
                    self.service.handle_control_input_for_connection_transition(
                        &input[..frame_len],
                        max_content_length,
                        &mut connection,
                    )
                };
                let connection_cleanup = retain_connection_cleanup.then(|| {
                    Box::new(
                        crate::host::async_runtime::config::ControlConnectionCleanupLease {
                            cleanup_tx: self.client_clipboard_route_cleanup_tx.clone(),
                            connection: Some(Box::new(connection.clone())),
                        },
                    )
                });
                self.dispatch_queued_agent_history_preparations();
                let mut result = transition_result.and_then(|(output, consumed, transition)| {
                    let queued_prompt =
                        is_queued_control_prompt(&input[..frame_len], &output, max_content_length);
                    self.settle_control_frame_effects(queued_prompt, transition, &connection)?;
                    Ok(AsyncControlInputResult {
                        output,
                        consumed,
                        connection,
                        connection_cleanup,
                        terminal_lifecycle_flush: None,
                    })
                });
                let terminal_lifecycle_deferred = self
                    .defer_terminal_lifecycle_until_response_flush(
                        previous_lifecycle_state,
                        &mut result,
                    );
                let should_notify = result.as_ref().is_ok_and(|result| result.consumed > 0);
                // Wait for this frame's receipts before submitting its successor.
                // Retain initialization cleanup until the aggregate reply is owned
                // by the transport; a lost continuation must still release it.
                let reply = if frame_len < input.len()
                    && result.is_ok()
                    && !terminal_lifecycle_deferred
                {
                    let (frame_reply, frame_result) =
                        tokio::sync::oneshot::channel::<crate::Result<AsyncControlInputResult>>();
                    let sender = self.sender.clone();
                    let remaining_input = input[frame_len..].to_vec();
                    tokio::spawn(async move {
                        let aggregate = async {
                            let mut first = frame_result.await.map_err(|_| {
                                MezError::invalid_state("control frame lost its receipt reply")
                            })??;
                            let (next_reply, next_result) = tokio::sync::oneshot::channel();
                            sender
                                .send(AsyncRuntimeRequestEnvelope::new(
                                    AsyncRuntimeRequest::HandleControlInput {
                                        input: remaining_input,
                                        max_content_length,
                                        connection: first.connection.clone(),
                                        retain_connection_cleanup: false,
                                        caller_lifetime,
                                        reply: next_reply,
                                    },
                                ))
                                .await
                                .map_err(|_| {
                                    MezError::invalid_state("control continuation lost its actor")
                                })?;
                            let mut next = next_result.await.map_err(|_| {
                                MezError::invalid_state("control continuation lost its reply")
                            })??;
                            first.output.extend_from_slice(&next.output);
                            next.output = first.output;
                            next.consumed = first.consumed.saturating_add(next.consumed);
                            if next.connection_cleanup.is_none() {
                                next.connection_cleanup = first.connection_cleanup.take();
                            }
                            Ok(next)
                        }
                        .await;
                        let _ = reply.send(aggregate);
                    });
                    frame_reply
                } else {
                    reply
                };
                if let Some(TranscriptReceiptReply::Control(reply, result)) = self
                    .start_transcript_receipt_admission(
                        previous_id,
                        TranscriptReceiptReply::Control(reply, Box::new(result)),
                    )
                {
                    let _ = reply.send(*result);
                }
                if should_notify {
                    self.notify_event_delivery();
                }
                if !terminal_lifecycle_deferred {
                    self.notify_lifecycle_state_if_changed(previous_lifecycle_state);
                }
                false
            }
            AsyncRuntimeRequest::HandleControlInputWithSnapshots {
                input,
                mut output_prefix,
                consumed_prefix,
                record_metrics,
                max_content_length,
                mut connection,
                snapshots,
                reply,
            } => {
                let status_previous_id = self.side_effect_routes.next_transcript_claim_id();
                let status_previous_lifecycle = self.service.lifecycle_state();
                if let Ok((body, consumed)) = decode_control_frame(&input, max_content_length)
                    && let Some(prepared) =
                        self.service.prepare_status_control_work(&body, &connection)
                {
                    match prepared {
                        Ok(work) => {
                            let completion = AsyncRuntimeRequest::CompleteStatusControlInput {
                                work: Some(Box::new(work.clone())),
                                result: Ok(String::new()),
                                connection,
                                output_prefix,
                                consumed_prefix: consumed_prefix.saturating_add(consumed),
                                remaining_input: input[consumed..].to_vec(),
                                max_content_length,
                                snapshots: Some(snapshots),
                                caller_lifetime: None,
                                previous_lifecycle: status_previous_lifecycle,
                                reply,
                            };
                            self.admit_status_control_query(
                                status_previous_id,
                                Some(Box::new(work)),
                                completion,
                            );
                        }
                        Err(body) => {
                            self.admit_status_control_query(
                                status_previous_id,
                                None,
                                AsyncRuntimeRequest::CompleteStatusControlInput {
                                    work: None,
                                    result: Ok(body),
                                    output_prefix,
                                    consumed_prefix: consumed_prefix.saturating_add(consumed),
                                    remaining_input: input[consumed..].to_vec(),
                                    max_content_length,
                                    snapshots: Some(snapshots),
                                    caller_lifetime: None,
                                    connection,
                                    previous_lifecycle: status_previous_lifecycle,
                                    reply,
                                },
                            );
                        }
                    }
                    return false;
                }
                if let Some((id, consumed, prepared)) =
                    self.prepare_external_enrollment_input(&input, max_content_length, &connection)
                {
                    self.dispatch_external_enrollment_observation(
                        id,
                        prepared,
                        connection,
                        output_prefix,
                        consumed_prefix.saturating_add(consumed),
                        reply,
                    );
                    return false;
                }
                #[cfg(target_os = "linux")]
                if let Some((id, consumed, prepared)) =
                    self.prepare_copilot_classic_input(&input, max_content_length, &connection)
                {
                    self.dispatch_copilot_classic(
                        id,
                        prepared,
                        connection,
                        output_prefix,
                        consumed_prefix.saturating_add(consumed),
                        reply,
                    );
                    return false;
                }
                if let Some((id, consumed, prepared)) =
                    self.prepare_external_source_end_input(&input, max_content_length, &connection)
                {
                    self.dispatch_external_source_end(
                        id,
                        prepared,
                        connection,
                        output_prefix,
                        consumed_prefix.saturating_add(consumed),
                        reply,
                    );
                    return false;
                }
                if let Some((id, consumed, prepared)) =
                    self.prepare_external_usage_begin_input(&input, max_content_length, &connection)
                {
                    self.dispatch_external_usage_begin(
                        id,
                        prepared,
                        connection,
                        output_prefix,
                        consumed_prefix.saturating_add(consumed),
                        reply,
                    );
                    return false;
                }
                if let Ok((body, consumed)) = decode_control_frame(&input, max_content_length)
                    && let Ok(request) = crate::control::parse_json_rpc_request(&body)
                    && matches!(
                        request.method.as_str(),
                        "agent/external/usage"
                            | "agent/external/usage-end"
                            | "agent/external/opencode-observation"
                    )
                {
                    let prepared = if consumed == input.len()
                        && (!matches!(
                            request.method.as_str(),
                            "agent/external/usage-end" | "agent/external/opencode-observation"
                        ) || body.len() <= 8192)
                    {
                        if request.method == "agent/external/usage-end" {
                            self.service
                                .prepare_external_usage_end(&request, &connection)
                        } else if request.method == "agent/external/opencode-observation" {
                            self.service
                                .prepare_external_opencode_observation(&request, &connection)
                        } else {
                            self.service.prepare_external_usage(&request, &connection)
                        }
                    } else {
                        Err(MezError::invalid_args(
                            "external usage requires one control frame per request",
                        ))
                    };
                    match prepared {
                        Ok(work) => self.dispatch_external_usage_commit(
                            work,
                            connection,
                            output_prefix,
                            consumed_prefix.saturating_add(consumed),
                            reply,
                        ),
                        Err(error) => {
                            let body = crate::runtime::runtime_json_rpc_error(
                                &request.id,
                                error.kind(),
                                error.message(),
                            );
                            output_prefix.extend_from_slice(&encode_control_body(&body));
                            let _ = reply.send(Ok(AsyncControlInputResult {
                                output: output_prefix,
                                consumed: consumed_prefix.saturating_add(input.len()),
                                connection,
                                connection_cleanup: None,
                                terminal_lifecycle_flush: None,
                            }));
                        }
                    }
                    return false;
                }
                let previous_id = self.side_effect_routes.next_transcript_claim_id();
                if record_metrics {
                    self.record_terminal_control_request_metrics(&input, max_content_length);
                }
                if let Ok((body, frame_consumed)) = decode_control_frame(&input, max_content_length)
                    && let Some(prepared) = self
                        .service
                        .prepare_runtime_snapshot_control_async_work(&body, &connection)
                {
                    let remaining_input = input[frame_consumed..].to_vec();
                    let consumed_prefix = consumed_prefix.saturating_add(frame_consumed);
                    match prepared {
                        Ok(work) => {
                            let sender = self.sender.clone();
                            let join_handle = tokio::spawn(async move {
                                let outcome =
                                    execute_snapshot_control_async_work(Some(&snapshots), &work)
                                        .await;
                                let _ = sender
                                    .send(AsyncRuntimeRequestEnvelope::new(
                                        AsyncRuntimeRequest::CompleteSnapshotControlInput {
                                            message_restore_drained: false,
                                            consumed_prefix,
                                            output_prefix,
                                            remaining_input,
                                            max_content_length,
                                            snapshots: Some(snapshots),
                                            retain_connection_cleanup: false,
                                            caller_lifetime: None,
                                            connection,
                                            work,
                                            outcome: Box::new(outcome),
                                            reply,
                                        },
                                    ))
                                    .await;
                            });
                            std::mem::drop(join_handle);
                            return false;
                        }
                        Err(body) => {
                            output_prefix.extend_from_slice(&encode_control_body(&body));
                            if remaining_input.is_empty() {
                                let _ = reply.send(Ok(AsyncControlInputResult {
                                    output: output_prefix,
                                    consumed: consumed_prefix,
                                    connection,
                                    connection_cleanup: None,
                                    terminal_lifecycle_flush: None,
                                }));
                                self.notify_event_delivery();
                            } else {
                                let sender = self.sender.clone();
                                let join_handle = tokio::spawn(async move {
                                    let _ = sender
                                        .send(AsyncRuntimeRequestEnvelope::new(
                                            AsyncRuntimeRequest::HandleControlInputWithSnapshots {
                                                input: remaining_input,
                                                output_prefix,
                                                consumed_prefix,
                                                record_metrics: false,
                                                max_content_length,
                                                connection,
                                                snapshots,
                                                reply,
                                            },
                                        ))
                                        .await;
                                });
                                std::mem::drop(join_handle);
                            }
                            return false;
                        }
                    }
                }
                let previous_lifecycle_state = self.service.lifecycle_state();
                let frame_consumed = decode_control_frame(&input, max_content_length)
                    .map(|(_, consumed)| consumed)
                    .unwrap_or(input.len());
                let remaining_input = input[frame_consumed..].to_vec();
                let result = self
                    .service
                    .handle_control_input_for_connection_with_snapshots_transition(
                        &input[..frame_consumed],
                        max_content_length,
                        &mut connection,
                        &snapshots,
                    )
                    .await;
                self.dispatch_queued_agent_history_preparations();
                let result = result.and_then(|(output, consumed, transition)| {
                    let queued_prompt = is_queued_control_prompt(
                        &input[..frame_consumed],
                        &output,
                        max_content_length,
                    );
                    self.settle_control_frame_effects(queued_prompt, transition, &connection)?;
                    output_prefix.extend_from_slice(&output);
                    Ok(consumed)
                });
                let mut terminal_lifecycle_deferred = false;
                match result {
                    Err(error) => {
                        if let Some(TranscriptReceiptReply::Control(reply, result)) = self
                            .start_transcript_receipt_admission(
                                previous_id,
                                TranscriptReceiptReply::Control(reply, Box::new(Err(error))),
                            )
                        {
                            let _ = reply.send(*result);
                        }
                    }
                    Ok(consumed) if remaining_input.is_empty() => {
                        let mut result = Ok(AsyncControlInputResult {
                            output: output_prefix,
                            consumed: consumed_prefix.saturating_add(consumed),
                            connection,
                            connection_cleanup: None,
                            terminal_lifecycle_flush: None,
                        });
                        terminal_lifecycle_deferred = self
                            .defer_terminal_lifecycle_until_response_flush(
                                previous_lifecycle_state,
                                &mut result,
                            );
                        if let Some(TranscriptReceiptReply::Control(reply, result)) = self
                            .start_transcript_receipt_admission(
                                previous_id,
                                TranscriptReceiptReply::Control(reply, Box::new(result)),
                            )
                        {
                            let _ = reply.send(*result);
                        }
                        self.notify_event_delivery();
                    }
                    Ok(consumed) => {
                        let consumed_prefix = consumed_prefix.saturating_add(consumed);
                        let continuation = AsyncRuntimeRequest::HandleControlInputWithSnapshots {
                            input: remaining_input,
                            output_prefix,
                            consumed_prefix,
                            record_metrics: false,
                            max_content_length,
                            connection,
                            snapshots,
                            reply,
                        };
                        if let Some(TranscriptReceiptReply::ControlContinuation(continuation)) =
                            self.start_transcript_receipt_admission(
                                previous_id,
                                TranscriptReceiptReply::ControlContinuation(Box::new(continuation)),
                            )
                        {
                            self.dispatch_control_continuation(continuation);
                        }
                    }
                }
                if !terminal_lifecycle_deferred {
                    self.notify_lifecycle_state_if_changed(previous_lifecycle_state);
                }
                false
            }
            AsyncRuntimeRequest::CompleteExternalEnrollmentInput {
                work,
                result,
                connection,
                output_prefix,
                consumed,
                reply,
            } => {
                self.complete_enrollment_input(
                    work,
                    result,
                    connection,
                    output_prefix,
                    consumed,
                    reply,
                );
                false
            }
            #[cfg(target_os = "linux")]
            AsyncRuntimeRequest::CompleteCopilotClassicObservation {
                observation,
                result,
                connection,
                output_prefix,
                consumed,
                reply,
            } => {
                let body = self.service.complete_copilot_classic_observation(
                    observation,
                    result,
                    &connection,
                );
                super::copilot_classic::reply_classic(
                    body,
                    connection,
                    output_prefix,
                    consumed,
                    reply,
                );
                false
            }
            AsyncRuntimeRequest::CompleteExternalSourceEndInput {
                work,
                result,
                connection,
                mut output_prefix,
                consumed,
                reply,
            } => {
                let body = self
                    .service
                    .complete_external_source_end(*work, result, &connection);
                output_prefix.extend_from_slice(&encode_control_body(&body));
                let _ = reply.send(Ok(AsyncControlInputResult {
                    output: output_prefix,
                    consumed,
                    connection,
                    connection_cleanup: None,
                    terminal_lifecycle_flush: None,
                }));
                self.notify_event_delivery();
                false
            }
            AsyncRuntimeRequest::CompleteExternalUsageInput {
                work,
                result,
                connection,
                mut output_prefix,
                consumed,
                reply,
            } => {
                let body = self.service.complete_external_usage(work, result);
                output_prefix.extend_from_slice(&encode_control_body(&body));
                let _ = reply.send(Ok(AsyncControlInputResult {
                    output: output_prefix,
                    consumed,
                    connection,
                    connection_cleanup: None,
                    terminal_lifecycle_flush: None,
                }));
                self.notify_event_delivery();
                false
            }
            AsyncRuntimeRequest::CompleteExternalUsageBeginInput {
                work,
                result,
                connection,
                mut output_prefix,
                consumed,
                reply,
            } => {
                let body = self
                    .service
                    .complete_external_usage_begin(*work, result, &connection);
                output_prefix.extend_from_slice(&encode_control_body(&body));
                let _ = reply.send(Ok(AsyncControlInputResult {
                    output: output_prefix,
                    consumed,
                    connection,
                    connection_cleanup: None,
                    terminal_lifecycle_flush: None,
                }));
                self.notify_event_delivery();
                false
            }
            AsyncRuntimeRequest::CompleteStatusControlInput {
                previous_lifecycle,
                work,
                result,
                connection,
                mut output_prefix,
                consumed_prefix,
                remaining_input,
                max_content_length,
                snapshots,
                caller_lifetime,
                reply,
            } => {
                let body = match work {
                    // Report settlement itself grants no presentation authority.
                    Some(work) => self.service.complete_status_control_work(*work, result),
                    None => result.unwrap_or_else(|error| {
                        crate::runtime::runtime_json_rpc_error(
                            "null",
                            error.kind(),
                            error.message(),
                        )
                    }),
                };
                output_prefix.extend_from_slice(&encode_control_body(&body));
                // The terminal transition owns the reply flush even with later
                // pipelined frames. Never admit a successor after that fence.
                let mut response = Ok(AsyncControlInputResult {
                    output: output_prefix,
                    consumed: consumed_prefix,
                    connection,
                    connection_cleanup: None,
                    terminal_lifecycle_flush: None,
                });
                let lifecycle_deferred = self.defer_terminal_lifecycle_until_response_flush(
                    previous_lifecycle,
                    &mut response,
                );
                if lifecycle_deferred || remaining_input.is_empty() {
                    let _ = reply.send(response);
                } else if let Ok(response) = response {
                    let mut output_prefix = response.output;
                    let connection = response.connection;
                    if let Some(snapshots) = snapshots {
                        self.dispatch_control_continuation(Box::new(
                            AsyncRuntimeRequest::HandleControlInputWithSnapshots {
                                input: remaining_input,
                                output_prefix,
                                consumed_prefix,
                                record_metrics: false,
                                max_content_length,
                                connection,
                                snapshots,
                                reply,
                            },
                        ));
                    } else {
                        // Retain plain ingress: a report cannot grant repository access.
                        let (next_reply, next_result) = tokio::sync::oneshot::channel();
                        self.dispatch_control_continuation(Box::new(
                            AsyncRuntimeRequest::HandleControlInput {
                                input: remaining_input,
                                max_content_length,
                                connection,
                                retain_connection_cleanup: false,
                                caller_lifetime,
                                reply: next_reply,
                            },
                        ));
                        tokio::spawn(async move {
                            let result = next_result
                                .await
                                .map_err(|_| {
                                    MezError::invalid_state("control continuation lost its reply")
                                })
                                .and_then(|result| result)
                                .map(|mut result| {
                                    output_prefix.extend_from_slice(&result.output);
                                    result.output = output_prefix;
                                    result.consumed =
                                        consumed_prefix.saturating_add(result.consumed);
                                    result
                                });
                            let _ = reply.send(result);
                        });
                    }
                }
                self.notify_event_delivery();
                if !lifecycle_deferred {
                    self.notify_lifecycle_state_if_changed(previous_lifecycle);
                }
                false
            }
            AsyncRuntimeRequest::CompleteSnapshotControlInput {
                message_restore_drained,
                consumed_prefix,
                mut output_prefix,
                remaining_input,
                max_content_length,
                snapshots,
                retain_connection_cleanup,
                caller_lifetime,
                mut connection,
                mut work,
                mut outcome,
                reply,
            } => {
                if matches!(
                    work.kind,
                    crate::runtime::RuntimeSnapshotControlAsyncWorkKind::ConfigReload { .. }
                ) && let super::RuntimeSnapshotControlAsyncOutcome::ConfigReload(prepared) =
                    outcome.as_ref()
                {
                    let staged = crate::control::authorize_control_request(
                        self.service.session(),
                        &work.caller_client_id,
                        &work.request,
                    )
                    .and_then(|()| {
                        if self.audit_restore.is_some() {
                            Err(MezError::conflict("audit restoration already pending"))
                        } else if reply.is_closed()
                            || caller_lifetime
                                .as_ref()
                                .is_some_and(|lifetime| lifetime.has_changed().is_err())
                        {
                            Err(MezError::conflict(
                                "audit restoration caller or runtime has closed",
                            ))
                        } else if let Ok(prepared) = prepared {
                            self.service.stage_required_audit_restore(&work, prepared)
                        } else {
                            Ok(None)
                        }
                    });
                    match staged {
                        Ok(Some((staged, effect))) => {
                            let RuntimeSideEffect::PersistTrackedAuditLog { work: append } =
                                &effect
                            else {
                                unreachable!("audit restoration requires tracked persistence");
                            };
                            let append = append.clone();
                            let prior = self.service.drain_audit_persistence_transition();
                            let queued = self
                                .admit_committed_side_effects(prior.side_effects)
                                .and_then(|()| self.queue_runtime_side_effects(vec![effect]));
                            match queued {
                                Ok(()) => {
                                    self.side_effect_routes
                                        .retain_audit_restore(staged.receipt());
                                    self.audit_restore = Some(Box::new(
                                        super::audit_restore::PendingAuditRestore {
                                            appends: [(staged.receipt().clone(), append)].into(),
                                            staged:
                                                super::audit_restore::AuditReloadSettlement::Restore(
                                                    staged,
                                                ),
                                            continuation:
                                                AsyncRuntimeRequest::CompleteSnapshotControlInput {
                                                    message_restore_drained,
                                                    consumed_prefix,
                                                    output_prefix,
                                                    remaining_input,
                                                    max_content_length,
                                                    snapshots,
                                                    retain_connection_cleanup,
                                                    caller_lifetime,
                                                    connection,
                                                    work,
                                                    outcome,
                                                    reply,
                                                },
                                        },
                                    ));
                                    return false;
                                }
                                Err(error) => {
                                    let super::RuntimeSnapshotControlAsyncOutcome::ConfigReload(
                                        Ok(prepared),
                                    ) = *outcome
                                    else {
                                        unreachable!(
                                            "audit restoration retains the original candidate"
                                        );
                                    };
                                    let body = self.service.complete_required_audit_restore(
                                        &work,
                                        prepared,
                                        staged,
                                        Err(error),
                                    );
                                    outcome = Box::new(super::RuntimeSnapshotControlAsyncOutcome::AuditRestoreReply(body));
                                }
                            }
                        }
                        Ok(None) => {
                            let super::RuntimeSnapshotControlAsyncOutcome::ConfigReload(prepared) =
                                std::mem::replace(
                                    outcome.as_mut(),
                                    super::RuntimeSnapshotControlAsyncOutcome::AuditRestoreReply(
                                        String::new(),
                                    ),
                                )
                            else {
                                unreachable!("ordinary reload retains the original candidate");
                            };
                            let body = match self
                                .service
                                .stage_projected_config_reload(&work, prepared)
                            {
                                Ok(projected) => {
                                    let prior = self.service.drain_audit_persistence_transition();
                                    let appends = prior
                                        .side_effects
                                        .iter()
                                        .filter_map(|effect| {
                                            let RuntimeSideEffect::PersistTrackedAuditLog { work } =
                                                effect
                                            else {
                                                return None;
                                            };
                                            let receipt = work.receipt().ok()?;
                                            projected
                                                .required_audit()
                                                .contains(&receipt)
                                                .then(|| (receipt, work.clone()))
                                        })
                                        .collect::<std::collections::VecDeque<_>>();
                                    let complete =
                                        projected.required_audit().iter().all(|receipt| {
                                            receipt.worker_joined()
                                                || appends.iter().any(|(found, _)| found == receipt)
                                        });
                                    let disposition = self
                                        .admit_committed_side_effects(prior.side_effects)
                                        .and_then(|()| {
                                            if complete {
                                                Ok(())
                                            } else {
                                                Err(MezError::invalid_state(
                                                    "required reload audit work was not retained",
                                                ))
                                            }
                                        });
                                    if disposition.is_ok() && !appends.is_empty() {
                                        for (receipt, _) in &appends {
                                            self.side_effect_routes.retain_audit_restore(receipt);
                                        }
                                        self.audit_restore = Some(Box::new(super::audit_restore::PendingAuditRestore {
                                                staged: super::audit_restore::AuditReloadSettlement::Publish(Box::new(projected)),
                                                appends,
                                                continuation: AsyncRuntimeRequest::CompleteSnapshotControlInput {
                                                    message_restore_drained,
                                                    consumed_prefix,
                                                    output_prefix,
                                                    remaining_input,
                                                    max_content_length,
                                                    snapshots,
                                                    retain_connection_cleanup,
                                                    caller_lifetime,
                                                    connection,
                                                    work,
                                                    outcome,
                                                    reply,
                                                },
                                            }));
                                        return false;
                                    }
                                    self.service.finish_projected_config_reload(
                                        &work,
                                        projected,
                                        disposition,
                                    )
                                }
                                Err(error) => self.service.remember_runtime_reload_refusal(
                                    &work.request,
                                    &work.caller_client_id,
                                    error,
                                ),
                            };
                            *outcome =
                                super::RuntimeSnapshotControlAsyncOutcome::AuditRestoreReply(body);
                        }
                        Err(error) => {
                            *outcome = super::RuntimeSnapshotControlAsyncOutcome::AuditRestoreReply(
                                self.service.remember_runtime_reload_refusal(
                                    &work.request,
                                    &work.caller_client_id,
                                    error,
                                ),
                            );
                        }
                    }
                }
                if !message_restore_drained
                    && self.message_custody.is_some()
                    && let super::RuntimeSnapshotControlAsyncOutcome::Resume(result) =
                        outcome.as_mut()
                    && let Ok((payload, _)) = result.as_ref()
                {
                    let validation = if self.snapshot_resume.is_some()
                        || self.message_custody_shutdown_pending()
                    {
                        Err(MezError::conflict(
                            "layout restore or shutdown already pending",
                        ))
                    } else {
                        crate::control::authorize_control_request(
                            self.service.session(),
                            &work.caller_client_id,
                            &work.request,
                        )
                        .and_then(|()| self.service.require_snapshot_resume_hooks_allow(payload))
                        .and_then(|()| self.service.validate_runtime_snapshot_resume(payload))
                    };
                    match validation {
                        Ok(()) => {
                            if let super::RuntimeSnapshotControlAsyncWorkKind::Resume {
                                hooks_validated,
                                ..
                            } = &mut work.kind
                            {
                                *hooks_validated = true;
                            }
                            self.service.set_message_restore_pending(true);
                            self.snapshot_resume = Some(Box::new(
                                super::snapshot_resume::PendingSnapshotResume::new(
                                    AsyncRuntimeRequest::CompleteSnapshotControlInput {
                                        message_restore_drained: true,
                                        consumed_prefix,
                                        output_prefix,
                                        remaining_input,
                                        max_content_length,
                                        snapshots,
                                        retain_connection_cleanup,
                                        caller_lifetime,
                                        connection,
                                        work,
                                        outcome,
                                        reply,
                                    },
                                ),
                            ));
                            return false;
                        }
                        Err(error) => {
                            *outcome = super::RuntimeSnapshotControlAsyncOutcome::Resume(Box::new(
                                Err(error),
                            ));
                        }
                    }
                }
                let previous_lifecycle_state = self.service.lifecycle_state();
                let previous_id = self.side_effect_routes.next_transcript_claim_id();
                let (body, transition) = self
                    .service
                    .complete_runtime_snapshot_control_async_work_transition(
                        work,
                        *outcome,
                        &mut connection,
                    );
                output_prefix.extend_from_slice(&encode_control_body(&body));
                if snapshots.is_none() {
                    let connection_cleanup = retain_connection_cleanup.then(|| {
                        Box::new(
                            crate::host::async_runtime::config::ControlConnectionCleanupLease {
                                cleanup_tx: self.client_clipboard_route_cleanup_tx.clone(),
                                connection: Some(Box::new(connection.clone())),
                            },
                        )
                    });
                    self.dispatch_queued_agent_history_preparations();
                    let mut result = self
                        .settle_control_frame_effects(false, transition, &connection)
                        .map(|()| AsyncControlInputResult {
                            output: output_prefix,
                            consumed: consumed_prefix,
                            connection,
                            connection_cleanup,
                            terminal_lifecycle_flush: None,
                        });
                    let lifecycle_deferred = self.defer_terminal_lifecycle_until_response_flush(
                        previous_lifecycle_state,
                        &mut result,
                    );
                    let reply = if !remaining_input.is_empty()
                        && result.is_ok()
                        && !lifecycle_deferred
                    {
                        let (frame_reply, frame_result) = tokio::sync::oneshot::channel::<
                            crate::Result<AsyncControlInputResult>,
                        >();
                        let sender = self.sender.clone();
                        tokio::spawn(async move {
                            let aggregate = async {
                                let mut first = frame_result.await.map_err(|_| {
                                    MezError::invalid_state("control frame lost its receipt reply")
                                })??;
                                if reply.is_closed() {
                                    return Err(MezError::conflict("control caller closed"));
                                }
                                let (next_reply, next_result) = tokio::sync::oneshot::channel();
                                sender
                                    .send(AsyncRuntimeRequestEnvelope::new(
                                        AsyncRuntimeRequest::HandleControlInput {
                                            input: remaining_input,
                                            max_content_length,
                                            connection: first.connection.clone(),
                                            retain_connection_cleanup: false,
                                            caller_lifetime,
                                            reply: next_reply,
                                        },
                                    ))
                                    .await
                                    .map_err(|_| {
                                        MezError::invalid_state(
                                            "control continuation lost its actor",
                                        )
                                    })?;
                                let mut next = next_result.await.map_err(|_| {
                                    MezError::invalid_state("control continuation lost its reply")
                                })??;
                                first.output.extend_from_slice(&next.output);
                                next.output = first.output;
                                next.consumed = first.consumed.saturating_add(next.consumed);
                                if next.connection_cleanup.is_none() {
                                    next.connection_cleanup = first.connection_cleanup.take();
                                }
                                Ok(next)
                            }
                            .await;
                            let _ = reply.send(aggregate);
                        });
                        frame_reply
                    } else {
                        reply
                    };
                    if let Some(TranscriptReceiptReply::Control(reply, result)) = self
                        .start_transcript_receipt_admission(
                            previous_id,
                            TranscriptReceiptReply::Control(reply, Box::new(result)),
                        )
                    {
                        let _ = reply.send(*result);
                    }
                    self.notify_event_delivery();
                    if !lifecycle_deferred {
                        self.notify_lifecycle_state_if_changed(previous_lifecycle_state);
                    }
                    return false;
                }
                let queued = self
                    .queue_deferred_pane_io_side_effects_from_service()
                    .and_then(|_| self.queue_runtime_side_effects(transition.side_effects));
                let mut terminal_lifecycle_deferred = false;
                if let Err(error) = queued {
                    if let Some(TranscriptReceiptReply::Control(reply, result)) = self
                        .start_transcript_receipt_admission(
                            previous_id,
                            TranscriptReceiptReply::Control(reply, Box::new(Err(error))),
                        )
                    {
                        let _ = reply.send(*result);
                    }
                } else if remaining_input.is_empty() {
                    let mut result = Ok(AsyncControlInputResult {
                        output: output_prefix,
                        consumed: consumed_prefix,
                        connection,
                        connection_cleanup: None,
                        terminal_lifecycle_flush: None,
                    });
                    terminal_lifecycle_deferred = self
                        .defer_terminal_lifecycle_until_response_flush(
                            previous_lifecycle_state,
                            &mut result,
                        );
                    if let Some(TranscriptReceiptReply::Control(reply, result)) = self
                        .start_transcript_receipt_admission(
                            previous_id,
                            TranscriptReceiptReply::Control(reply, Box::new(result)),
                        )
                    {
                        let _ = reply.send(*result);
                    }
                    self.notify_event_delivery();
                } else {
                    let continuation = AsyncRuntimeRequest::HandleControlInputWithSnapshots {
                        input: remaining_input,
                        output_prefix,
                        consumed_prefix,
                        record_metrics: false,
                        max_content_length,
                        connection,
                        snapshots: snapshots.expect("plain completion handled above"),
                        reply,
                    };
                    if let Some(TranscriptReceiptReply::ControlContinuation(continuation)) = self
                        .start_transcript_receipt_admission(
                            previous_id,
                            TranscriptReceiptReply::ControlContinuation(Box::new(continuation)),
                        )
                    {
                        self.dispatch_control_continuation(continuation);
                    }
                }
                if !terminal_lifecycle_deferred {
                    self.notify_lifecycle_state_if_changed(previous_lifecycle_state);
                }
                false
            }
            AsyncRuntimeRequest::CompleteTerminalLayout {
                mut sequence,
                work,
                outcome,
                reply,
            } => {
                let previous_id = self.side_effect_routes.next_transcript_claim_id();
                let result = self.complete_terminal_layout_work(&mut sequence, &work, *outcome);
                self.advance_terminal_layout_sequence(previous_id, sequence, *reply, result.err());
                false
            }
            AsyncRuntimeRequest::CompleteTerminalLayoutReply { publication, tail } => {
                self.publish_terminal_layout_reply(publication, Some(tail));
                false
            }
            AsyncRuntimeRequest::HandleMessageInput { .. }
            | AsyncRuntimeRequest::RetireMessageConnection { .. }
            | AsyncRuntimeRequest::MessageFanoutReadyFor { .. } => {
                unreachable!("MMP is handled before async request dispatch")
            }
            #[cfg(test)]
            AsyncRuntimeRequest::AcknowledgeMessageFanout { .. } => {
                unreachable!("MMP is handled before async request dispatch")
            }
            #[cfg(test)]
            AsyncRuntimeRequest::EventWakeups {
                connections,
                limit_per_connection,
                reply,
            } => {
                let wakeups = connections.wakeups(self.service.event_log(), limit_per_connection);
                let _ = reply.send(Ok(wakeups));
                false
            }
            AsyncRuntimeRequest::EventWakeupsForClient {
                caller_client_id,
                connection_id,
                last_delivered_event_id,
                limit_per_connection,
                reply,
            } => {
                let result = self.service.authorized_event_wakeups(
                    &caller_client_id,
                    &connection_id,
                    last_delivered_event_id,
                    limit_per_connection,
                );
                let _ = reply.send(result);
                false
            }
            AsyncRuntimeRequest::RegisterClientClipboardRoute { client_id, reply } => {
                self.next_client_clipboard_route_generation = self
                    .next_client_clipboard_route_generation
                    .saturating_add(1);
                let generation = self.next_client_clipboard_route_generation;
                self.client_clipboard_routes.insert(client_id.clone(), None);
                self.client_clipboard_route_generations
                    .insert(client_id.clone(), generation);
                self.client_clipboard_sequences.insert(client_id, 0);
                let _ = reply.send(generation);
                false
            }
            AsyncRuntimeRequest::UnregisterClientClipboardRoute {
                client_id,
                generation,
                reply,
            } => {
                let removed = self.cleanup_client_clipboard_route(client_id, generation);
                let _ = reply.send(removed);
                false
            }
            #[cfg(test)]
            AsyncRuntimeRequest::EnqueueClientClipboardWrite {
                client_id,
                content,
                reply,
            } => {
                let accepted =
                    if let Some(pending) = self.client_clipboard_routes.get_mut(&client_id) {
                        let sequence = self
                            .client_clipboard_sequences
                            .get(&client_id)
                            .copied()
                            .unwrap_or(0)
                            .saturating_add(1);
                        if let Some(write) =
                            crate::runtime::ClientClipboardWrite::new(sequence, content)
                        {
                            self.client_clipboard_sequences.insert(client_id, sequence);
                            *pending = Some(write);
                            self.notify_event_delivery();
                            true
                        } else {
                            false
                        }
                    } else {
                        false
                    };
                let _ = reply.send(accepted);
                false
            }
            AsyncRuntimeRequest::TakeClientClipboardWrite {
                client_id,
                generation,
                reply,
            } => {
                let pending = (self.client_clipboard_route_generations.get(&client_id)
                    == Some(&generation))
                .then(|| {
                    self.client_clipboard_routes
                        .get_mut(&client_id)
                        .and_then(Option::take)
                })
                .flatten();
                let _ = reply.send(pending);
                false
            }
            AsyncRuntimeRequest::ConsumeUnixEventBinding {
                token,
                peer_uid,
                reply,
            } => {
                let result = self.service.consume_unix_event_binding(&token, peer_uid);
                let _ = reply.send(result);
                false
            }
            AsyncRuntimeRequest::ApplyAttachedTerminalStep {
                primary_client_id,
                render_token,
                step,
                reply,
            } => {
                let previous_lifecycle_state = self.service.lifecycle_state();
                let previous_id = self.side_effect_routes.next_transcript_claim_id();
                let stale_coordinate_input = render_token
                    .as_ref()
                    .filter(|_| Self::step_uses_render_coordinates(&step))
                    .map(|token| {
                        self.service
                            .client_render_identity(
                                &primary_client_id,
                                mez_mux::presentation::ClientViewRole::Primary,
                            )
                            .map(
                                |crate::runtime::RuntimeClientRenderIdentity {
                                     view_source_client_id,
                                     window_id,
                                     navigation_revision,
                                     layout_revision,
                                     presentation_revision,
                                     external_editor_session,
                                     pane_render_generations,
                                 }| {
                                    token.client_id != primary_client_id
                                        || token.view_source_client_id != view_source_client_id
                                        || token.window_id != window_id
                                        || token.navigation_revision != navigation_revision
                                        || token.layout_revision != layout_revision
                                        || token.presentation_revision != presentation_revision
                                        || token.external_editor_session != external_editor_session
                                        || token.pane_render_generations != pane_render_generations
                                },
                            )
                    })
                    .transpose();
                let result = stale_coordinate_input.and_then(|stale| {
                    if stale == Some(true) {
                        let application = self
                            .service
                            .cancel_stale_client_coordinate_input(&primary_client_id)?;
                        self.queue_runtime_side_effects(vec![
                            crate::runtime::RuntimeSideEffect::RenderClient {
                                client_id: primary_client_id.clone(),
                                reason: crate::runtime::RenderInvalidationReason::FullRedraw,
                            },
                        ])?;
                        return Ok(application);
                    }
                    let suppress_host_clipboard_copy = self
                        .client_clipboard_routes
                        .contains_key(&primary_client_id);
                    let (mut application, transition) = self
                        .service
                        .apply_attached_terminal_step_transition_with_clipboard_policy(
                            &primary_client_id,
                            &step,
                            suppress_host_clipboard_copy,
                        )?;
                    if let Some(candidate) = application.client_clipboard_write.take()
                        && let Some(pending) =
                            self.client_clipboard_routes.get_mut(&primary_client_id)
                    {
                        let sequence = self
                            .client_clipboard_sequences
                            .get(&primary_client_id)
                            .copied()
                            .unwrap_or(0)
                            .saturating_add(1);
                        if let Some(write) = crate::runtime::ClientClipboardWrite::new(
                            sequence,
                            candidate.into_content(),
                        ) {
                            self.client_clipboard_sequences
                                .insert(primary_client_id.clone(), sequence);
                            *pending = Some(write);
                            self.notify_event_delivery();
                        }
                    }
                    self.queue_runtime_side_effects(transition.side_effects)?;
                    self.queue_deferred_pane_io_side_effects_from_service()?;
                    self.queue_pending_provider_dispatch_side_effects()?;
                    self.queue_pending_deferred_agent_command_side_effects()?;
                    self.queue_shell_lifecycle_timer_side_effects()?;
                    self.ensure_client_render_timers_or_defer_to_pending_render(
                        &primary_client_id,
                    )?;
                    for mut refresh in self
                        .service
                        .take_pending_agent_prompt_provider_info_refreshes()
                    {
                        let Some(work) = refresh.work.take() else {
                            continue;
                        };
                        let sender = self.sender.clone();
                        let join_handle = tokio::spawn(async move {
                            let outcome =
                                RuntimeSessionService::execute_provider_info_refresh(work).await;
                            let _ = sender
                                .send(AsyncRuntimeRequestEnvelope::new(
                                    AsyncRuntimeRequest::CompleteAgentPromptProviderInfoRefresh {
                                        refresh,
                                        outcome,
                                    },
                                ))
                                .await;
                        });
                        std::mem::drop(join_handle);
                    }
                    self.dispatch_pending_agent_prompt_history();
                    // Deferred slash commands queued by this prompt submission
                    // become worker-claimed effects in the same drain, so the
                    // actor request that applied the input never performs the
                    // command's store or filesystem read itself.
                    self.queue_pending_deferred_agent_command_side_effects()?;
                    Ok(application)
                });
                if let Some(TranscriptReceiptReply::TerminalStep(reply, result)) = self
                    .start_transcript_receipt_admission(
                        previous_id,
                        TranscriptReceiptReply::TerminalStep(reply, result),
                    )
                {
                    let _ = reply.send(result);
                }
                self.notify_lifecycle_state_if_changed(previous_lifecycle_state);
                false
            }
            AsyncRuntimeRequest::ResizeAttachedPrimaryTerminal {
                primary_client_id,
                size,
                reply,
            } => {
                let previous_lifecycle_state = self.service.lifecycle_state();
                let result = self
                    .service
                    .resize_attached_primary_terminal(&primary_client_id, size)
                    .and_then(|updates| {
                        self.queue_deferred_pane_io_side_effects_from_service()?;
                        let resize_timer =
                            self.resize_debounce_timer_side_effects(&primary_client_id)?;
                        self.queue_runtime_side_effects(resize_timer)?;
                        self.queue_shell_transaction_timer_side_effects()?;
                        Ok(updates)
                    });
                let should_notify = result.as_ref().is_ok_and(|updates| !updates.is_empty());
                let _ = reply.send(result);
                if should_notify {
                    self.notify_event_delivery();
                }
                self.notify_lifecycle_state_if_changed(previous_lifecycle_state);
                false
            }
            AsyncRuntimeRequest::ExecuteTerminalCommand {
                primary_client_id,
                input,
                reply,
            } => {
                let previous_lifecycle_state = self.service.lifecycle_state();
                let previous_id = self.side_effect_routes.next_transcript_claim_id();
                if let Some(prepared) = self
                    .service
                    .prepare_terminal_status_work(&primary_client_id, &input)
                {
                    let effects = self.admit_terminal_status_sequence_effects();
                    let prepared = match (prepared, effects) {
                        (Ok(work), Err(error)) => {
                            let error = self
                                .service
                                .complete_terminal_status_work(&work, Err(error))
                                .err()
                                .unwrap_or_else(|| {
                                    MezError::invalid_state("terminal status admission failed")
                                });
                            Err(error)
                        }
                        (prepared, _) => prepared,
                    };
                    match prepared {
                        Err(error) => {
                            if let Some(TranscriptReceiptReply::Command(reply, result)) = self
                                .start_transcript_receipt_admission(
                                    previous_id,
                                    TranscriptReceiptReply::Command(reply, Err(error)),
                                )
                            {
                                let _ = reply.send(result);
                            }
                        }
                        Ok(work) => {
                            if let Some(TranscriptReceiptReply::TerminalStatus(work, reply)) = self
                                .start_transcript_receipt_admission(
                                    previous_id,
                                    TranscriptReceiptReply::TerminalStatus(Box::new(work), reply),
                                )
                            {
                                self.dispatch_terminal_status_query(work, reply);
                            }
                        }
                    }
                    self.notify_event_delivery();
                    self.notify_lifecycle_state_if_changed(previous_lifecycle_state);
                    return false;
                }
                let result = self
                    .service
                    .execute_terminal_command_async(&primary_client_id, &input)
                    .await
                    .and_then(|output| {
                        self.queue_deferred_pane_io_side_effects_from_service()?;
                        self.queue_command_pane_pipe_health_timer_side_effects()?;
                        self.queue_shell_lifecycle_timer_side_effects()?;
                        Ok(output)
                    });
                let should_notify = result.is_ok();
                if let Some(TranscriptReceiptReply::Command(reply, result)) = self
                    .start_transcript_receipt_admission(
                        previous_id,
                        TranscriptReceiptReply::Command(reply, result),
                    )
                {
                    let _ = reply.send(result);
                }
                if should_notify {
                    self.notify_event_delivery();
                }
                self.notify_lifecycle_state_if_changed(previous_lifecycle_state);
                false
            }
            AsyncRuntimeRequest::CompleteTerminalStatusCommand {
                work,
                result,
                reply,
            } => {
                let result = self.service.complete_terminal_status_work(&work, result);
                let _ = reply.send(result);
                self.notify_event_delivery();
                false
            }
            AsyncRuntimeRequest::RefreshProviderInfo { reply } => {
                match self.service.prepare_provider_info_refresh() {
                    Ok(work) => {
                        let sender = self.sender.clone();
                        let join_handle = tokio::spawn(async move {
                            let outcome =
                                RuntimeSessionService::execute_provider_info_refresh(work).await;
                            let _ = sender
                                .send(AsyncRuntimeRequestEnvelope::new(
                                    AsyncRuntimeRequest::CompleteProviderInfoRefresh {
                                        outcome,
                                        reply,
                                    },
                                ))
                                .await;
                        });
                        std::mem::drop(join_handle);
                    }
                    Err(error) => {
                        let _ = reply.send(Err(error));
                    }
                }
                false
            }
            AsyncRuntimeRequest::CompleteProviderInfoRefresh { outcome, reply } => {
                let result = self.service.apply_provider_info_refresh(outcome);
                let _ = reply.send(result);
                false
            }
            AsyncRuntimeRequest::ShowPrimaryDisplayOverlay { lines, reply } => {
                let result = self.service.show_primary_display_overlay(lines);
                let _ = reply.send(result);
                false
            }
            AsyncRuntimeRequest::ShowPrimaryErrorOverlay { lines, reply } => {
                let result = self.service.show_primary_error_overlay(lines);
                let _ = reply.send(result);
                false
            }
            AsyncRuntimeRequest::ExecuteAgentShellCommand {
                primary_client_id,
                input,
                reply,
            } => {
                match self
                    .service
                    .prepare_agent_shell_provider_info_refresh(&primary_client_id, &input)
                {
                    Ok(Some(work)) => {
                        let sender = self.sender.clone();
                        let join_handle = tokio::spawn(async move {
                            let outcome =
                                RuntimeSessionService::execute_provider_info_refresh(work).await;
                            let _ = sender
                                .send(AsyncRuntimeRequestEnvelope::new(
                                    AsyncRuntimeRequest::CompleteAgentShellProviderInfoRefresh {
                                        primary_client_id,
                                        input,
                                        outcome,
                                        reply,
                                    },
                                ))
                                .await;
                        });
                        std::mem::drop(join_handle);
                        return false;
                    }
                    Ok(None) => {}
                    Err(error) => {
                        let _ = reply.send(Err(error));
                        return false;
                    }
                }
                match self
                    .service
                    .prepare_agent_shell_mcp_discovery(&primary_client_id, &input)
                {
                    Ok(Some(work)) => {
                        let sender = self.sender.clone();
                        let join_handle = tokio::spawn(async move {
                            let preparation =
                                RuntimeSessionService::execute_agent_provider_preparation(work)
                                    .await;
                            let _ = sender
                                .send(AsyncRuntimeRequestEnvelope::new(
                                    AsyncRuntimeRequest::CompleteAgentShellMcpDiscovery {
                                        primary_client_id,
                                        input,
                                        preparation,
                                        reply,
                                    },
                                ))
                                .await;
                        });
                        std::mem::drop(join_handle);
                        return false;
                    }
                    Ok(None) => {}
                    Err(error) => {
                        let _ = reply.send(Err(error));
                        return false;
                    }
                }
                let previous_lifecycle_state = self.service.lifecycle_state();
                let previous_id = self.side_effect_routes.next_transcript_claim_id();
                let result = self
                    .service
                    .execute_agent_shell_command_async(&primary_client_id, &input)
                    .await
                    .and_then(|output| {
                        self.queue_deferred_pane_io_side_effects_from_service()?;
                        self.queue_shell_lifecycle_timer_side_effects()?;
                        self.queue_pending_provider_dispatch_side_effects()?;
                        self.queue_pending_deferred_agent_command_side_effects()?;
                        self.dispatch_pending_agent_prompt_history();
                        Ok(output)
                    });
                let should_notify = result.is_ok();
                if let Some(TranscriptReceiptReply::Command(reply, result)) = self
                    .start_transcript_receipt_admission(
                        previous_id,
                        TranscriptReceiptReply::Command(reply, result),
                    )
                {
                    let _ = reply.send(result);
                }
                if should_notify {
                    self.notify_event_delivery();
                }
                self.notify_lifecycle_state_if_changed(previous_lifecycle_state);
                false
            }
            AsyncRuntimeRequest::CompleteAgentShellMcpDiscovery {
                primary_client_id,
                input,
                preparation,
                reply,
            } => {
                let previous_lifecycle_state = self.service.lifecycle_state();
                let previous_id = self.side_effect_routes.next_transcript_claim_id();
                let result = self
                    .service
                    .apply_agent_provider_preparation(preparation)
                    .and_then(|_| {
                        self.service
                            .execute_agent_shell_command(&primary_client_id, &input)
                    })
                    .and_then(|output| {
                        self.queue_deferred_pane_io_side_effects_from_service()?;
                        self.queue_shell_lifecycle_timer_side_effects()?;
                        self.queue_pending_provider_dispatch_side_effects()?;
                        self.queue_pending_deferred_agent_command_side_effects()?;
                        self.dispatch_pending_agent_prompt_history();
                        Ok(output)
                    });
                let should_notify = result.is_ok();
                if let Some(TranscriptReceiptReply::Command(reply, result)) = self
                    .start_transcript_receipt_admission(
                        previous_id,
                        TranscriptReceiptReply::Command(reply, result),
                    )
                {
                    let _ = reply.send(result);
                }
                if should_notify {
                    self.notify_event_delivery();
                }
                self.notify_lifecycle_state_if_changed(previous_lifecycle_state);
                false
            }
            AsyncRuntimeRequest::CompleteAgentShellProviderInfoRefresh {
                primary_client_id,
                input,
                outcome,
                reply,
            } => {
                let previous_lifecycle_state = self.service.lifecycle_state();
                let previous_id = self.side_effect_routes.next_transcript_claim_id();
                let result = self
                    .service
                    .complete_agent_shell_provider_info_refresh(&primary_client_id, &input, outcome)
                    .and_then(|output| {
                        self.queue_deferred_pane_io_side_effects_from_service()?;
                        Ok(output)
                    });
                let should_notify = result.is_ok();
                if let Some(TranscriptReceiptReply::Command(reply, result)) = self
                    .start_transcript_receipt_admission(
                        previous_id,
                        TranscriptReceiptReply::Command(reply, result),
                    )
                {
                    let _ = reply.send(result);
                }
                if should_notify {
                    self.notify_event_delivery();
                }
                self.notify_lifecycle_state_if_changed(previous_lifecycle_state);
                false
            }
            AsyncRuntimeRequest::CompleteAgentPromptProviderInfoRefresh { refresh, outcome } => {
                let previous_lifecycle_state = self.service.lifecycle_state();
                let primary_client_id = refresh.primary_client_id.clone();
                let result = self
                    .service
                    .complete_agent_prompt_provider_info_refresh(refresh, outcome)
                    .and_then(|()| {
                        self.queue_deferred_pane_io_side_effects_from_service()?;
                        self.queue_runtime_side_effects(vec![
                            crate::runtime::RuntimeSideEffect::RenderClient {
                                client_id: primary_client_id,
                                reason: crate::runtime::RenderInvalidationReason::AgentPrompt,
                            },
                        ])
                    });
                if result.is_ok() {
                    self.notify_event_delivery();
                }
                self.notify_lifecycle_state_if_changed(previous_lifecycle_state);
                false
            }
            AsyncRuntimeRequest::CompleteBookkeepingCandidate { work, history } => {
                let previous_id = self.side_effect_routes.next_transcript_claim_id();
                let previous_sources = self.ready_dispatch_sources();
                let receive_owner_current = self
                    .service
                    .agent_shell_store()
                    .get(&work.candidate.turn.pane_id)
                    .is_some_and(|session| {
                        session.session_id == work.candidate.turn.conversation_id
                    })
                    && !self.service.pane_is_closing(&work.candidate.turn.pane_id);
                let stall_epoch = self.service.request_stall_settlement_epoch();
                let result = self.service.complete_bookkeeping_candidate(work, history);
                if result.as_ref().is_ok_and(|applied| *applied) {
                    let _ = self.service.start_ready_agent_turns();
                    // Checked adoption can release an existing hidden provider.
                    let _ = self.queue_fitting_deferred_service_side_effects();
                    self.queue_newly_ready_dispatch_sources(previous_sources);
                    let _ = self.start_transcript_receipt_admission(
                        previous_id,
                        TranscriptReceiptReply::Startup,
                    );
                    self.dispatch_pending_agent_prompt_history();
                    // Reconcile current recipients only after exact checked
                    // adoption, including an accepted empty append. Terminal
                    // handoff receipts remain fenced until persistence wakes
                    // this same owner. No captured pane or old turn is replayed.
                    if receive_owner_current
                        && let Err(error) = self.queue_peer_message_delivery_timer_if_needed(
                            crate::runtime::current_unix_millis(),
                        )
                    {
                        let _ = self.service.append_runtime_diagnostic_event(format!(
                            r#"{{"kind":"peer_receive_settlement_wake_failed","error_kind":"{:?}"}}"#,
                            error.kind(),
                        ));
                    }
                    if stall_epoch != self.service.request_stall_settlement_epoch()
                        && let Err(error) = self.queue_request_stall_timer_if_needed()
                    {
                        eprintln!("mez: could not schedule retained tracked wait check: {error}");
                    }
                }
                if result.is_err() {
                    // A blocked original archive must fail its retained loop
                    // locally instead of leaving an indistinguishable wait.
                    self.dispatch_pending_agent_prompt_history();
                }
                self.dispatch_bookkeeping_candidates();
                self.notify_event_delivery();
                false
            }
            AsyncRuntimeRequest::CompleteManualCompactionPreparation { work, result } => {
                let pane_id = work.pane_id.clone();
                let applied = self
                    .service
                    .complete_manual_compaction_preparation(&work, *result);
                #[cfg(test)]
                if let Some((_, _, completed)) = work.probe.as_ref() {
                    completed.notify_one();
                }
                if applied.as_ref().is_ok_and(|applied| *applied) || applied.is_err() {
                    // Preparation was already accepted; transfer only its adopted work.
                    self.queue_adopted_manual_compaction_dispatch(&pane_id);
                    let transition = self.service.runtime_pane_transition_with_render(
                        &pane_id,
                        true,
                        Some(crate::runtime::RenderInvalidationReason::AgentPrompt),
                    );
                    let _ = self.queue_runtime_side_effects(transition.side_effects);
                    self.dispatch_pending_agent_prompt_history();
                    self.notify_event_delivery();
                }
                false
            }
            AsyncRuntimeRequest::CompleteManualCompactionRequest { work, result } => {
                let pane_id = work.owner.pane_id.clone();
                let applied = self
                    .service
                    .complete_manual_compaction_request(&work, *result);
                #[cfg(test)]
                if let Some((_, _, completed)) = work.probe.as_ref() {
                    completed.notify_one();
                }
                if applied.as_ref().is_ok_and(|applied| *applied) || applied.is_err() {
                    // Request adoption is not a new producer admission or retry.
                    self.queue_adopted_manual_compaction_dispatch(&pane_id);
                    let transition = self.service.runtime_pane_transition_with_render(
                        &pane_id,
                        true,
                        Some(crate::runtime::RenderInvalidationReason::AgentPrompt),
                    );
                    let _ = self.queue_runtime_side_effects(transition.side_effects);
                    self.dispatch_pending_agent_prompt_history();
                    self.notify_event_delivery();
                }
                false
            }
            AsyncRuntimeRequest::CompleteLoopContinuationSource { work, result } => {
                let previous_sources = self.ready_dispatch_sources();
                let result = self
                    .service
                    .complete_loop_continuation_source(&work, *result);
                if result.as_ref().is_ok_and(|applied| *applied) || result.is_err() {
                    if let Err(error) = &result {
                        let _ = self.service.append_agent_error_text_to_terminal_buffer(
                            work.pane(),
                            error.message(),
                        );
                    }
                    let _ = self.queue_fitting_deferred_service_side_effects();
                    self.queue_newly_ready_dispatch_sources(previous_sources);
                    let clients = self
                        .service
                        .session()
                        .clients()
                        .iter()
                        .filter(|client| client.state == mez_mux::session::ClientState::Attached)
                        .map(|client| crate::runtime::RuntimeSideEffect::RenderClient {
                            client_id: client.id.clone(),
                            reason: crate::runtime::RenderInvalidationReason::AgentPrompt,
                        })
                        .collect();
                    let _ = self.queue_runtime_side_effects(clients);
                    self.notify_event_delivery();
                }
                false
            }
            AsyncRuntimeRequest::CompleteAgentPromptOverlayPreparation {
                dispatch,
                outcome,
                worker_elapsed_ms,
            } => {
                if let Some(elapsed_ms) = worker_elapsed_ms {
                    self.metrics.record_phase_latency(
                        AsyncRuntimeLatencyPhase::PromptOverlayWorker,
                        elapsed_ms,
                    );
                }
                let primary_client_id = dispatch.primary_client_id.clone();
                let pane = dispatch.pane_id.clone();
                let conversation = dispatch.conversation_id.clone();
                // Overlay settlement reserves history synchronously as the
                // next command on the same pane, if it reserves one at all.
                let successor = dispatch.claim_generation.checked_add(1);
                let previous_sources = self.ready_dispatch_sources();
                let previous_lifecycle_state = self.service.lifecycle_state();
                let apply_started = std::time::Instant::now();
                let result = self
                    .service
                    .complete_agent_prompt_overlay_preparation(*dispatch, *outcome);
                self.metrics.record_phase_latency(
                    AsyncRuntimeLatencyPhase::PromptOverlayApply,
                    u64::try_from(apply_started.elapsed().as_millis()).unwrap_or(u64::MAX),
                );
                if !matches!(result, Ok(false)) {
                    let _ = self.queue_fitting_deferred_service_side_effects();
                    self.queue_newly_ready_dispatch_sources(previous_sources);
                    if matches!(result, Ok(true))
                        && let Some(generation) = successor
                    {
                        let preparations = self.service.take_matching_agent_history_preparations(
                            Some((&pane, &conversation, generation)),
                        );
                        self.dispatch_agent_history_preparations(preparations);
                    }
                    let _ = self.queue_runtime_side_effects(vec![
                        crate::runtime::RuntimeSideEffect::RenderClient {
                            client_id: primary_client_id,
                            reason: crate::runtime::RenderInvalidationReason::AgentPrompt,
                        },
                    ]);
                    self.notify_event_delivery();
                }
                self.notify_lifecycle_state_if_changed(previous_lifecycle_state);
                false
            }
            AsyncRuntimeRequest::CompleteAgentPromptHistoryPreparation {
                dispatch,
                history,
                worker_elapsed_ms,
            } => {
                if let Some(elapsed_ms) = worker_elapsed_ms {
                    self.metrics.record_phase_latency(
                        AsyncRuntimeLatencyPhase::PromptHistoryWorker,
                        elapsed_ms,
                    );
                }
                let previous_lifecycle_state = self.service.lifecycle_state();
                let primary_client_id = dispatch.primary_client_id.clone();
                let previous_sources = self.ready_dispatch_sources();
                let apply_started = std::time::Instant::now();
                let result = self
                    .service
                    .complete_agent_prompt_history_preparation(&dispatch, history);
                self.metrics.record_phase_latency(
                    AsyncRuntimeLatencyPhase::PromptHistoryApply,
                    u64::try_from(apply_started.elapsed().as_millis()).unwrap_or(u64::MAX),
                );
                let should_notify =
                    result.as_ref().is_ok_and(|applied| *applied) || result.is_err();
                if should_notify {
                    // Adoption is already accepted. Service pressure must neither
                    // consume its sources nor short-circuit dispatch transfer.
                    // Previously eligible work keeps its ordinary producer owner.
                    let _ = self.queue_fitting_deferred_service_side_effects();
                    self.queue_newly_ready_dispatch_sources(previous_sources);
                    let _ = self.queue_runtime_side_effects(vec![
                        crate::runtime::RuntimeSideEffect::RenderClient {
                            client_id: primary_client_id,
                            reason: crate::runtime::RenderInvalidationReason::AgentPrompt,
                        },
                    ]);
                }
                if should_notify {
                    self.notify_event_delivery();
                }
                self.notify_lifecycle_state_if_changed(previous_lifecycle_state);
                false
            }
            AsyncRuntimeRequest::PendingAgentProviderTasks { reply } => {
                let _ = reply.send(Ok(self.service.pending_agent_provider_tasks()));
                false
            }
            AsyncRuntimeRequest::AgentTurnIsRunning { turn_id, reply } => {
                let _ = reply.send(Ok(self.service.agent_turn_is_running(&turn_id)));
                false
            }
            #[cfg(test)]
            AsyncRuntimeRequest::ProviderTurnStateAndOwnershipForTests { turn_id, reply } => {
                let _ = reply.send((
                    self.service
                        .agent_turn_ledger()
                        .turn(&turn_id)
                        .map(|turn| turn.state),
                    self.service.provider_ownership_for_tests(&turn_id),
                ));
                false
            }
            #[cfg(test)]
            AsyncRuntimeRequest::SchedulerReacquiringForTests { turn_id, reply } => {
                let _ = reply.send(
                    self.service
                        .agent_scheduler()
                        .reacquiring_turns()
                        .any(|work| work.turn_id == turn_id),
                );
                false
            }
            #[cfg(test)]
            AsyncRuntimeRequest::ExternalPublicationHeldForTests { key, reply } => {
                let _ = reply.send(self.service.external_publication_held_for_tests(&key));
                false
            }
            #[cfg(test)]
            AsyncRuntimeRequest::QueuedProviderTurnsForTests { reply } => {
                let _ = reply.send(self.side_effect_routes.queued_provider_turns_for_tests());
                false
            }
            #[cfg(test)]
            AsyncRuntimeRequest::RetainsPaneActionForTests {
                turn_id,
                pane_id,
                mut expected,
                reply,
            } => {
                let service = &self.service;
                let retained = service
                    .agent_turn_ledger()
                    .turn(&turn_id)
                    .is_some_and(|turn| {
                        if turn.pane_id != pane_id
                            || service.effective_agent_shell_mode_for_pane(&pane_id).name()
                                != "pane"
                            || service
                                .scope_provider_execution_action_ids(turn, &mut expected)
                                .is_err()
                        {
                            return false;
                        }
                        let Some(expected_batch) = expected.response.action_batch.as_ref() else {
                            return false;
                        };
                        let mut shell_actions = expected_batch.actions.iter().filter(|action| {
                            matches!(
                                action.payload,
                                mez_agent::AgentActionPayload::ShellCommand { .. }
                            ) && (expected_batch
                                .actions
                                .iter()
                                .filter(|candidate| candidate.action_type() == "shell_command")
                                .count()
                                == 1
                                || expected.action_results.iter().any(|slot| {
                                    slot.action_id == action.id
                                        && slot.status == mez_agent::ActionStatus::Blocked
                                }))
                        });
                        let (Some(action), None) = (shell_actions.next(), shell_actions.next())
                        else {
                            return false;
                        };
                        service
                            .agent_turn_executions()
                            .get(&turn_id)
                            .is_some_and(|execution| {
                                execution
                                    .response
                                    .action_batch
                                    .as_ref()
                                    .is_some_and(|batch| batch.actions == expected_batch.actions)
                                    && execution.action_results.len()
                                        == expected_batch.actions.len()
                                    && execution.action_results.iter().any(|result| {
                                        result.action_id == action.id
                                            && result.status == mez_agent::ActionStatus::Running
                                    })
                                    && service
                                        .execution_has_pending_shell_dispatch(&turn_id, execution)
                                    && !service.agent_action_has_native_owner(&turn_id, &action.id)
                                    && !service.agent_action_has_running_shell_transaction(
                                        &turn_id, &action.id,
                                    )
                            })
                    });
                let _ = reply.send(retained);
                false
            }
            #[cfg(test)]
            AsyncRuntimeRequest::PaneScreenTextForTests { pane_id, reply } => {
                let text = self
                    .service
                    .pane_screen(&pane_id)
                    .map(|screen| screen.normal_content_lines().join("\n"))
                    .unwrap_or_default();
                let _ = reply.send(text);
                false
            }
            #[cfg(test)]
            AsyncRuntimeRequest::BudgetTitleClaimIsQuiescent {
                conversation,
                reply,
            } => {
                let _ = reply.send(Ok(self
                    .service
                    .budget_title_claim_is_quiescent(&conversation)));
                false
            }
            AsyncRuntimeRequest::ParkBudgetAuxiliaryClaim {
                capture,
                waiter,
                reply,
            } => {
                let result = if let Some((pane, generation)) = capture.compaction_subject() {
                    let key =
                        RuntimeTimerKey::new(RuntimeTimerKind::CompactionClaim, pane, generation);
                    if self.available_committed_side_effect_capacity() < 2 {
                        Ok(false)
                    } else if !self.timers.compaction_claim.contains(&key)
                        && !self
                            .service
                            .compaction_budget_watchdog_pending(pane, generation)
                    {
                        Err(MezError::conflict(
                            "original compaction watchdog unavailable",
                        ))
                    } else {
                        (|| {
                            let transition = self.service.park_budget_compaction_claim(
                                capture,
                                waiter,
                                crate::runtime::current_unix_millis(),
                            )?;
                            self.admit_committed_side_effects(transition.side_effects)?;
                            Ok(true)
                        })()
                    }
                } else {
                    self.service.park_budget_auxiliary_claim(
                        capture,
                        waiter,
                        crate::runtime::current_unix_millis(),
                    )
                };
                let _ = reply.send(result);
                false
            }
            #[cfg(test)]
            AsyncRuntimeRequest::BudgetRememberClaimIsQuiescent { pane, reply } => {
                let _ = reply.send(Ok(self.service.budget_remember_claim_is_quiescent(&pane)));
                false
            }
            #[cfg(test)]
            AsyncRuntimeRequest::BudgetCompactionClaimIsQuiescent {
                pane,
                generation,
                reply,
            } => {
                let _ = reply.send(Ok(self
                    .service
                    .budget_compaction_claim_is_quiescent(&pane, generation)));
                false
            }
            AsyncRuntimeRequest::SelectBudgetReconsideration {
                capture,
                future,
                window,
                reply,
            } => {
                let _ = reply.send(
                    self.service
                        .select_budget_reconsideration(&capture, future, window),
                );
                false
            }
            AsyncRuntimeRequest::BudgetInitialAdmissionContended { work, reply } => {
                let _ = reply.send(Ok(self.service.budget_initial_admission_contended(&work)));
                false
            }
            AsyncRuntimeRequest::PrepareBudgetActivityRead { turn_id, reply } => {
                let _ = reply.send(self.service.prepare_budget_activity_claim(&turn_id));
                false
            }
            #[cfg(test)]
            AsyncRuntimeRequest::BudgetActivityHasOnlyNumericHoldForTests { turn_id, reply } => {
                let _ = reply.send(
                    self.service
                        .budget_activity_has_only_numeric_hold_for_tests(&turn_id),
                );
                false
            }
            #[cfg(test)]
            AsyncRuntimeRequest::SweepParkedProviderBudgetActivityForTests { member, reply } => {
                drop(self.service.fill_budget_activity_metadata_for_tests(false));
                assert_eq!(
                    self.service.budget_activity_metadata_count_for_tests(),
                    4096
                );
                let retained = self
                    .service
                    .sweep_budget_activity_without_membership_for_tests(&member);
                let _ = reply.send(retained);
                false
            }
            #[cfg(test)]
            AsyncRuntimeRequest::BudgetActivityObservedLimitsForTests { turn_id, reply } => {
                let _ = reply.send(
                    self.service
                        .budget_activity_observed_limits_for_tests(&turn_id),
                );
                false
            }
            #[cfg(test)]
            AsyncRuntimeRequest::NativeShellJoinPendingForTests { root, reply } => {
                let _ = reply.send(self.service.native_shell_join_pending_for_tests(&root));
                false
            }
            #[cfg(test)]
            AsyncRuntimeRequest::BudgetCapabilityLiftEvidenceForTests { turn_id, reply } => {
                let _ = reply.send((
                    self.service
                        .budget_activity_observed_unlimited_input_for_tests(&turn_id),
                    self.service
                        .provider_failure_cause_for_tests(&turn_id)
                        .is_some_and(|cause| cause.message() == "bubblewrap_probe_timeout"),
                ));
                false
            }
            #[cfg(test)]
            AsyncRuntimeRequest::BudgetTurnDeadlineForTests { turn_id, reply } => {
                let _ = reply.send(
                    self.service
                        .agent_turn_ledger()
                        .turn(&turn_id)
                        .map(|turn| turn.deadline_at_unix_millis),
                );
                false
            }
            AsyncRuntimeRequest::PrepareHeldProviderBudgetActivity { reply } => {
                let _ = reply.send(self.service.prepare_held_provider_budget_activity());
                false
            }
            AsyncRuntimeRequest::PrepareBudgetActionReadiness { reply } => {
                let _ = reply.send(self.service.prepare_budget_action_readiness_claim());
                false
            }
            AsyncRuntimeRequest::FinishBudgetActionReadiness { claim, reply } => {
                let turn = claim.subject().0.to_owned();
                let result = if claim.is_pane_workload() {
                    let permit = self.service.finish_budget_pane_workload_claim(*claim);
                    // Lease, input and timer must fit before consuming the grant.
                    // A refused grant leaves the original action for the next sweep.
                    match permit {
                        Some(permit) if self.available_committed_side_effect_capacity() >= 3 => {
                            self.service
                                .transfer_budget_pane_workload(permit)
                                .map(|_| ())
                        }
                        _ => Ok(()),
                    }
                } else {
                    self.service
                        .finish_budget_action_readiness_claim(*claim)
                        .or_else(|error| {
                            self.service
                                .fail_configured_agent_provider_task(&turn, &error)
                        })
                };
                let result = result.and_then(|_| {
                    // Both sources remain owned by the actor when this
                    // sweep cannot fit them; never resubmit the claim.
                    self.queue_fitting_budget_readiness_timers()?;
                    self.queue_fitting_deferred_service_side_effects()?;
                    Ok(())
                });
                let _ = reply.send(result);
                false
            }
            #[cfg(test)]
            AsyncRuntimeRequest::FillBudgetReadinessTimerLaneForTests { reply } => {
                self.seed_budget_timer_pressure_for_tests(
                    RuntimeTimerKey::new(RuntimeTimerKind::PanePipeHealth, "readiness-pressure", 1),
                    0,
                );
                let _ = reply.send(());
                false
            }
            #[cfg(test)]
            AsyncRuntimeRequest::ReplaceBudgetReadinessCommandForTests {
                turn_id,
                command,
                reply,
            } => {
                let execution = self
                    .service
                    .agent_turn_executions_mut()
                    .get_mut(&turn_id)
                    .unwrap();
                let live_shell_ids: std::collections::BTreeSet<_> = execution
                    .action_results
                    .iter()
                    .filter(|slot| slot.action_type == "shell_command" && !slot.is_terminal())
                    .map(|slot| slot.action_id.as_str())
                    .collect();
                let mut shell_actions = execution
                    .response
                    .action_batch
                    .as_mut()
                    .unwrap()
                    .actions
                    .iter_mut()
                    .filter(|action| {
                        matches!(
                            action.payload,
                            mez_agent::AgentActionPayload::ShellCommand { .. }
                        ) && live_shell_ids.contains(action.id.as_str())
                    });
                let (Some(action), None) = (shell_actions.next(), shell_actions.next()) else {
                    panic!("expected exactly one live shell action in the readiness fixture");
                };
                let mez_agent::AgentActionPayload::ShellCommand {
                    command: retained, ..
                } = &mut action.payload
                else {
                    panic!("expected a retained shell fixture action");
                };
                let _ = reply.send(std::mem::replace(retained, command));
                false
            }
            #[cfg(test)]
            AsyncRuntimeRequest::RedispatchStoredShellForTests { turn_id, reply } => {
                let result = self
                    .service
                    .dispatch_stored_running_shell_actions(&turn_id)
                    .map(|_| {
                        self.service
                            .native_shell_progress_turn_ids()
                            .contains(&turn_id)
                    });
                let _ = reply.send(result);
                false
            }
            #[cfg(test)]
            AsyncRuntimeRequest::ReplacePersistenceBindingForTests {
                pane,
                conversation,
                reply,
            } => {
                if let Some(turn) = self
                    .service
                    .agent_shell_store()
                    .get(&pane)
                    .and_then(|session| session.running_turn_id.clone())
                {
                    self.service
                        .agent_shell_store_mut()
                        .finish_turn(&pane, &turn)
                        .unwrap();
                }
                let result = self
                    .service
                    .agent_shell_store_mut()
                    .bind_conversation(&pane, &conversation, 0)
                    .map(|_| ())
                    .map_err(|_| {
                        MezError::invalid_state("fixture persistence binding unavailable")
                    });
                let _ = reply.send(result);
                false
            }
            AsyncRuntimeRequest::ApplyBudgetActivityRead {
                read,
                wake_provider,
                reply,
            } => {
                let previous = wake_provider.then(|| self.ready_dispatch_sources());
                let adopted = self.service.apply_budget_activity_read(*read);
                let result = if let Some(previous) = previous.filter(|_| adopted) {
                    // Refill does not consume the source under queue pressure.
                    // The next drain can still admit the same retained offer.
                    self.service.start_ready_agent_turns().map(|_| {
                        self.queue_newly_ready_dispatch_sources(previous);
                        self.notify_event_delivery();
                        true
                    })
                } else {
                    Ok(adopted)
                };
                let _ = reply.send(result);
                false
            }
            AsyncRuntimeRequest::FailBudgetActivityRead { failure, reply } => {
                let _ = reply.send(self.service.fail_budget_activity_read(failure));
                false
            }
            AsyncRuntimeRequest::NoticeBudgetPolicyChange { notice, reply } => {
                self.service.notice_budget_policy_change(notice);
                // Capacity pressure leaves the original descriptor in the
                // service queue, just as ordinary event reconciliation does.
                let result = self
                    .queue_fitting_deferred_service_side_effects()
                    .map(|_| ());
                let _ = reply.send(result);
                false
            }
            #[cfg(test)]
            AsyncRuntimeRequest::DeferBudgetPersistenceReofferForTests { turn_id, reply } => {
                self.service
                    .defer_budget_persistence_reoffer_for_tests(&turn_id);
                let _ = reply.send(());
                false
            }
            AsyncRuntimeRequest::PrepareBudgetPersistenceClaim { work, reply } => {
                let preparation = self.service.prepare_budget_persistence_claim(&work);
                self.reconcile_persistence_budget_clock(&work.turn.turn_id);
                let expired = self
                    .timers
                    .provider_persistence
                    .get(&work.turn.turn_id)
                    .is_some_and(|clock| clock.expired(tokio::time::Instant::now()));
                let _ = reply.send(if expired {
                    crate::runtime::RuntimeBudgetNativeClaimPreparation::Refused
                } else {
                    preparation
                });
                false
            }
            AsyncRuntimeRequest::FinishBudgetPersistenceClaim { claim, reply } => {
                let turn = claim.subject().0.to_owned();
                let expired = self
                    .timers
                    .provider_persistence
                    .get(&turn)
                    .is_some_and(|clock| clock.expired(tokio::time::Instant::now()));
                if claim.is_inline_effect() {
                    let result = if expired {
                        Ok((false, None))
                    } else {
                        Box::pin(self.service.finish_budget_inline_phase_ordered(*claim)).await
                    };
                    // The original query/result has now released its cell.
                    // Coalesced policy debt may offer that same descriptor,
                    // never an effect grant or concurrent writer reservation.
                    self.service.reoffer_budget_persistence_work();
                    let mut transition = crate::runtime::RuntimeTransition::default();
                    let admission = self.admit_provider_settlement_deadline(&turn, &mut transition);
                    let queued = self.queue_runtime_side_effects(transition.side_effects);
                    let deferred = self.queue_fitting_deferred_service_side_effects();
                    self.reconcile_persistence_budget_clock(&turn);
                    // The config result never enters the SQLite executor. An
                    // error is already retained by its original actor owner.
                    let _ = reply.send(result.and_then(|(_, work)| match work {
                        Some(work) => Ok(Some(
                            super::super::actor_types::BudgetPersistenceDispatch::Fork(work),
                        )),
                        None => admission.and(queued).and(deferred).map(|_| None),
                    }));
                    self.notify_event_delivery();
                    return false;
                }
                let work = if expired {
                    None
                } else {
                    self.service.finish_budget_persistence_claim(*claim)
                };
                let result = if work.is_none() && !expired {
                    // A refused original result has released its reservation.
                    // Reconcile notice debt now, not only on a later idle poll.
                    // Never put a transferred executor behind fallible queue
                    // admission: its original worker already owns that work.
                    self.service.reoffer_budget_persistence_work();
                    self.queue_fitting_deferred_service_side_effects()
                        .map(|_| None)
                } else {
                    Ok(work.map(super::super::actor_types::BudgetPersistenceDispatch::Provider))
                };
                self.reconcile_persistence_budget_clock(&turn);
                let _ = reply.send(result);
                self.notify_event_delivery();
                false
            }
            AsyncRuntimeRequest::AdoptOrderedFork {
                turn,
                issuance,
                child,
                result,
                reply,
            } => {
                let current = self
                    .service
                    .owns_provider_persistence_issuance(&turn, &issuance);
                let allow = current
                    && !self
                        .timers
                        .provider_persistence
                        .get(&turn)
                        .is_some_and(|clock| clock.expired(tokio::time::Instant::now()));
                let decision = Box::pin(self.service.finish_ordered_fork_publication(
                    turn.clone(),
                    issuance,
                    *child,
                    result,
                    allow,
                ))
                .await;
                if current {
                    let mut transition = crate::runtime::RuntimeTransition::default();
                    let _ = self.admit_provider_settlement_deadline(&turn, &mut transition);
                    let _ = self.queue_runtime_side_effects(transition.side_effects);
                    self.reconcile_persistence_budget_clock(&turn);
                }
                let _ = self.queue_fitting_deferred_service_side_effects();
                let _ = reply.send(decision);
                self.notify_event_delivery();
                false
            }
            AsyncRuntimeRequest::PrepareBudgetNativeClaim {
                turn_id,
                action_id,
                reply,
            } => {
                let _ = reply.send(
                    self.service
                        .prepare_budget_native_shell_claim(&turn_id, &action_id),
                );
                false
            }
            AsyncRuntimeRequest::FinishBudgetNativeClaim { claim, reply } => {
                let (turn, action) = claim.subject();
                let (turn, action) = (turn.to_owned(), action.to_owned());
                let result = self.service.finish_budget_native_shell_claim(*claim);
                self.settle_native_offer(&turn, &action);
                let should_notify = result.is_ok();
                let _ = reply.send(result);
                if should_notify {
                    self.notify_event_delivery();
                }
                false
            }
            AsyncRuntimeRequest::PrepareBudgetExternalClaim {
                turn_id,
                action_id,
                reply,
            } => {
                let _ = reply.send(
                    self.service
                        .prepare_budget_external_claim(&turn_id, &action_id),
                );
                false
            }
            AsyncRuntimeRequest::FinishBudgetExternalClaim { claim, reply } => {
                let (turn, action) = claim.subject();
                let (turn, action) = (turn.to_owned(), action.to_owned());
                if reply.is_closed() {
                    // No caller can receive this dispatch. Drop the original
                    // writer reservation without leasing a transport or issuing
                    // an attempt; normal readiness must qualify any later claim.
                    drop(claim);
                    self.settle_source_offer(super::SourceDispatch::External(turn, action));
                    self.notify_event_delivery();
                    return false;
                }
                let result = self.service.finish_budget_external_claim(*claim);
                self.settle_source_offer(super::SourceDispatch::External(turn, action));
                let should_notify = result.is_ok();
                let _ = reply.send(result);
                if should_notify {
                    self.notify_event_delivery();
                }
                false
            }
            #[cfg(test)]
            AsyncRuntimeRequest::DetachedExternalReceiptForTests { key, root, reply } => {
                let _ = reply.send(
                    self.service
                        .detached_external_receipt_for_tests(&key, &root)
                        .map(|(joined_without_outcome, raw)| {
                            (joined_without_outcome, raw.is_some())
                        }),
                );
                false
            }
            #[cfg(test)]
            AsyncRuntimeRequest::BudgetMcpSchemaProbeForTests {
                turn,
                action,
                server,
                refresh,
                reply,
            } => {
                let _ = reply.send(
                    self.service
                        .budget_mcp_schema_probe_for_tests(&turn, &action, &server, refresh),
                );
                false
            }
            #[cfg(test)]
            AsyncRuntimeRequest::ProviderPersistenceAuditProbeForTests {
                expected,
                audit_path,
                reply,
            } => {
                if let Some(path) = audit_path {
                    self.service
                        .set_audit_log(crate::security::audit::AuditLog::new(
                            crate::security::audit::AuditConfig {
                                enabled: false,
                                required: true,
                                path,
                                hash_chain: true,
                            },
                        ));
                }
                let _ = reply.send(
                    self.service
                        .retained_persistence_outcome_matches_for_tests(&expected),
                );
                false
            }
            #[cfg(test)]
            AsyncRuntimeRequest::InjectBudgetActivityFault {
                turn_id,
                panic_reader,
                reply,
            } => {
                self.service
                    .inject_budget_activity_fault(turn_id, panic_reader);
                let _ = reply.send(());
                false
            }
            AsyncRuntimeRequest::ResumeBudgetAuxiliaryClaim { capture, reply } => {
                let result = if capture.compaction_subject().is_some() {
                    if self.available_committed_side_effect_capacity() < 2 {
                        Ok(false)
                    } else {
                        (|| {
                            let transition = self.service.resume_budget_compaction_claim(
                                &capture,
                                crate::runtime::current_unix_millis(),
                            )?;
                            let Some(transition) = transition else {
                                return Ok(false);
                            };
                            self.admit_committed_side_effects(transition.side_effects)?;
                            Ok(true)
                        })()
                    }
                } else {
                    self.service.resume_budget_auxiliary_claim(
                        &capture,
                        crate::runtime::current_unix_millis(),
                    )
                };
                let _ = reply.send(result);
                false
            }
            AsyncRuntimeRequest::ParkBudgetProviderClaim {
                agent_id,
                turn_id,
                generation,
                capture,
                reply,
            } => {
                // Two bounded timers (claim cancel and optional provider poll).
                // No await/interleaving occurs between this conservative reserve
                // check, service mutation and committed lane adoption.
                let crossing = self.service.observe_parked_provider_budget_crossing(
                    &agent_id, &turn_id, generation, &capture,
                );
                let result = match crossing {
                    Err(error) => Err(error),
                    Ok(true) => Ok(true),
                    Ok(false) if self.available_committed_side_effect_capacity() < 2 => Ok(false),
                    Ok(false) => (|| {
                        let now = crate::runtime::current_unix_millis();
                        let transition = self.service.park_budget_provider_claim(
                            &agent_id, &turn_id, generation, capture, now,
                        )?;
                        // Mandatory original cancellation precedes ALL fallible
                        // sibling pumping. A retained sibling refusal cannot
                        // destroy the parked worker or its timer ownership.
                        self.admit_committed_side_effects(transition.side_effects)?;
                        self.service.pump_budget_provider_wait(&turn_id);
                        self.admit_committed_side_effects(
                            self.service
                                .provider_poll_timer_transition(
                                    self.timers.provider_poll.is_some(),
                                    now,
                                    0,
                                )
                                .side_effects,
                        )?;
                        Ok(true)
                    })(),
                };
                let _ = reply.send(result);
                false
            }
            AsyncRuntimeRequest::ReacquireBudgetProviderClaim {
                agent_id,
                turn_id,
                generation,
                capture,
                reply,
            } => {
                let result = if self.available_committed_side_effect_capacity() < 2 {
                    Ok(false)
                } else {
                    (|| {
                        let pumped = self.service.try_requeue_budget_provider_claim(
                            &agent_id, &turn_id, generation, &capture,
                        )?;
                        let now = crate::runtime::current_unix_millis();
                        let ready = pumped
                            && self
                                .service
                                .budget_provider_claim_can_resume(&turn_id, generation);
                        let mut effects = if ready {
                            self.service
                                .resume_budget_provider_claim(
                                    &agent_id, &turn_id, generation, &capture, now,
                                )?
                                .side_effects
                        } else {
                            Vec::new()
                        };
                        effects.extend(
                            self.service
                                .provider_poll_timer_transition(
                                    self.timers.provider_poll.is_some(),
                                    now,
                                    0,
                                )
                                .side_effects,
                        );
                        self.admit_committed_side_effects(effects)?;
                        Ok(ready)
                    })()
                };
                let _ = reply.send(result);
                false
            }
            AsyncRuntimeRequest::AgentCompactionClaimIsCurrent {
                pane_id,
                task_generation,
                reply,
            } => {
                let current = self
                    .service
                    .agent_compaction_task_is_current(&pane_id, task_generation)
                    && self
                        .service
                        .agent_compaction_task_is_claimed(&pane_id, task_generation)
                    && self.service.agent_shell_store().get(&pane_id).is_some();
                let _ = reply.send(Ok(current));
                false
            }
            AsyncRuntimeRequest::QueueProviderPollTimerIfNeeded {
                generation,
                delay_ms,
                reply,
            } => {
                let result = self.queue_provider_poll_timer_if_needed(generation, delay_ms);
                let _ = reply.send(result);
                false
            }
            AsyncRuntimeRequest::PrepareConfiguredAgentProviderTask {
                agent_id,
                turn_id,
                reply,
            } => {
                let result = match self.prepare_provider_budget_source(&agent_id, &turn_id) {
                    Ok(work) => Ok(work),
                    Err(error) => self
                        .service
                        .fail_configured_agent_provider_task(&turn_id, &error)
                        .map(|_| None),
                };
                // Admission can retire stale ownership, dispatch stored shell
                // work, or fail a live turn. Publish those transitions just as
                // the later claim handler does, even when no work is returned.
                let result = result.and_then(|work| {
                    self.queue_deferred_pane_io_side_effects_from_service()?;
                    self.queue_shell_transaction_timer_side_effects()?;
                    Ok(work)
                });
                // A no-work/failed preparation returns the descriptor to its
                // original source. A real preparation keeps its offer fenced
                // through the later actor-validated claim request.
                if !matches!(&result, Ok(Some(_)))
                    && !self.provider_preparation_is_retained(&turn_id)
                {
                    self.settle_provider_offer(&turn_id);
                }
                let should_notify = result.is_ok();
                let _ = reply.send(result);
                if should_notify {
                    self.notify_event_delivery();
                }
                false
            }
            AsyncRuntimeRequest::ClaimConfiguredAgentProviderTask {
                agent_id,
                turn_id,
                mut preparation,
                reply,
            } => {
                if !self.provider_preparation_result_is_current(&turn_id, &preparation) {
                    let _ = reply.send(Ok(None));
                    return false;
                }
                let result = match preparation.budget_readiness.take() {
                    Some(Ok(claim)) => self
                        .service
                        .finish_budget_provider_readiness_claim(&agent_id, &turn_id, *claim)
                        .map(|_| None),
                    Some(Err(failure)) => {
                        self.service.fail_budget_activity_read(failure);
                        Ok(None)
                    }
                    None => self
                        .service
                        .apply_agent_provider_preparation(preparation)
                        .and_then(|_| {
                            self.service
                                .claim_configured_agent_provider_task(&agent_id, &turn_id)
                        }),
                };
                // Preparation failures belong to the turn, just like claim
                // failures. Letting them escape stops the supervised provider
                // service and can tear down an otherwise usable attachment.
                let result = match result {
                    Ok(dispatch) => Ok(dispatch),
                    Err(error) => self
                        .service
                        .fail_configured_agent_provider_task(&turn_id, &error)
                        .map(|_| None),
                };
                let mut result = result.and_then(|dispatch| {
                    if let Some(mut dispatch) = dispatch {
                        self.timers.next_provider_claim_generation =
                            self.timers.next_provider_claim_generation.saturating_add(1);
                        let generation = self.timers.next_provider_claim_generation;
                        let (transition, handoff) =
                            match self.service.record_claimed_agent_provider_task(
                                &dispatch,
                                generation,
                                DEFAULT_PROVIDER_CLAIM_TIMEOUT_MS,
                            ) {
                                Ok(transition) => transition,
                                Err(error) => {
                                    self.service
                                        .fail_configured_agent_provider_task(&turn_id, &error)?;
                                    self.queue_deferred_pane_io_side_effects_from_service()?;
                                    self.queue_shell_transaction_timer_side_effects()?;
                                    return Ok(None);
                                }
                            };
                        dispatch.claim_generation = generation;
                        if !self.admit_worker_claim_lease_with_refusal(
                            WorkerClaimLease::Provider {
                                agent_id: &agent_id,
                                turn_id: &turn_id,
                                generation,
                            },
                            transition.side_effects,
                            |service, error| {
                                service.reject_completion_provider_lease(&handoff, error);
                            },
                        )? {
                            self.queue_deferred_pane_io_side_effects_from_service()?;
                            self.queue_shell_transaction_timer_side_effects()?;
                            return Ok(None);
                        }
                        #[cfg(test)]
                        if self
                            .service
                            .take_provider_handoff_fault_for_tests("driver_retained_pressure")
                        {
                            for index in 0..self.committed_side_effect_overshoot() + 3 {
                                self.service.queue_deferred_pane_input_for_tests(
                                    RuntimeSideEffect::WritePaneInput {
                                        pane_id: dispatch.turn.pane_id.clone(),
                                        bytes: format!("driver-retained-{index}").into_bytes(),
                                    },
                                );
                            }
                        }
                        #[cfg(test)]
                        let deferred = if self
                            .service
                            .take_provider_handoff_fault_for_tests("after_lease")
                        {
                            Err(MezError::invalid_state(
                                "injected post-lease provider queue failure",
                            ))
                        } else {
                            self.admit_deferred_service_prefix()
                        };
                        #[cfg(not(test))]
                        let deferred = self.admit_deferred_service_prefix();
                        let retained_suffix =
                            matches!(&deferred, Ok(DeferredServiceAdmission::RetainedSuffix));
                        if let Err(error) =
                            deferred.and_then(DeferredServiceAdmission::into_strict_result)
                        {
                            let rejected = self.service.reject_completion_provider_queue(
                                &handoff,
                                retained_suffix,
                                &error,
                            );
                            let settlement = self
                                .service
                                .fail_configured_agent_provider_task(&turn_id, &error);
                            if retained_suffix && rejected {
                                if settlement.is_ok() {
                                    match self
                                        .service
                                        .accept_local_completion_provider_pressure(&handoff)
                                    {
                                        Some(true) => return Ok(None),
                                        Some(false) => {
                                            return Err(
                                                error.with_settled_provider_refusal_overflow()
                                            );
                                        }
                                        None => {}
                                    }
                                }
                                self.service.fence_unsettled_provider_pressure(&error);
                                return Err(error);
                            }
                            settlement?;
                            return Err(error);
                        }
                        if !self.service.accept_completion_provider_handoff(&handoff) {
                            return Ok(None);
                        }
                        self.service.acknowledge_admitted_steering(&dispatch);
                        Ok(Some(dispatch))
                    } else {
                        self.queue_deferred_pane_io_side_effects_from_service()?;
                        self.queue_shell_transaction_timer_side_effects()?;
                        Ok(None)
                    }
                });
                // Claim settlement either moved work to the existing worker
                // owner or returned no work. Neither retains an unclaimed offer.
                self.settle_provider_offer(&turn_id);
                // A settled overflow has already failed the turn locally,
                // even though the claim reply must still refuse dispatch.
                let should_notify = result.is_ok()
                    || result
                        .as_ref()
                        .is_err_and(|error| error.is_settled_provider_refusal_overflow());
                let budget_transfer = result.as_mut().ok().and_then(|dispatch| {
                    let dispatch = dispatch.as_mut()?;
                    let member = &dispatch.budget_owner.as_ref()?.member;
                    let delivery = crate::runtime::RuntimeCompactionDispatchDelivery::new();
                    let observer = delivery.observer();
                    dispatch.delivery = Some(delivery);
                    Some((
                        dispatch.claim_generation,
                        (member.namespace.clone(), member.root.as_str().to_owned()),
                        observer,
                    ))
                });
                if reply.send(result).is_ok()
                    && let Some((generation, root, observer)) = budget_transfer
                {
                    self.service.record_transferred_provider_budget_root(
                        turn_id,
                        generation,
                        root,
                        Some(observer),
                    );
                }
                if should_notify {
                    self.notify_event_delivery();
                }
                false
            }
            #[cfg(test)]
            AsyncRuntimeRequest::RecordClaimedAgentProviderTaskForTests {
                turn_id,
                generation,
                reply,
            } => {
                let result = self
                    .service
                    .record_claimed_agent_provider_generation_for_tests(&turn_id, generation);
                self.settle_provider_offer(&turn_id);
                let _ = reply.send(result);
                false
            }
            AsyncRuntimeRequest::ClaimApprovedExternalAction {
                turn_id,
                action_id,
                reply,
            } => {
                let result = self
                    .service
                    .claim_approved_external_action(&turn_id, &action_id);
                self.settle_source_offer(super::SourceDispatch::External(turn_id, action_id));
                let should_notify = result.is_ok();
                let _ = reply.send(result);
                if should_notify {
                    self.notify_event_delivery();
                }
                false
            }
            AsyncRuntimeRequest::ClaimNativeShellAction {
                turn_id,
                action_id,
                reply,
            } => {
                let result = self.service.claim_native_shell_action(&turn_id, &action_id);
                self.settle_native_offer(&turn_id, &action_id);
                let should_notify = result.is_ok();
                let _ = reply.send(result);
                if should_notify {
                    self.notify_event_delivery();
                }
                false
            }
            AsyncRuntimeRequest::RecoverNativeFilesystemProducers { reply } => {
                let recovery = self.service.recoverable_native_filesystem_actions();
                self.side_effect_routes.withdraw_filesystem_offers();
                self.offered_dispatch_sources
                    .retain(|source| !matches!(source, super::SourceDispatch::Filesystem(_)));
                self.refused_dispatch_sources
                    .retain(|source| !matches!(source, super::SourceDispatch::Filesystem(_)));
                for (offer, producer) in &recovery {
                    if producer.is_none() {
                        self.offered_dispatch_sources
                            .insert(super::SourceDispatch::Filesystem(offer.clone()));
                    }
                }
                let _ = reply.send(recovery);
                false
            }
            AsyncRuntimeRequest::ClaimNativeFilesystemProducer { producer, reply } => {
                let result = self.service.prepare_budget_filesystem_claim(&producer);
                self.settle_source_offer(super::SourceDispatch::Filesystem(
                    crate::runtime::RuntimeNativeFilesystemOffer::new(producer.attempt().clone()),
                ));
                let _ = reply.send(result);
                false
            }
            AsyncRuntimeRequest::FinishBudgetFilesystemClaim {
                producer,
                claim,
                reply,
            } => {
                let result = self
                    .service
                    .finish_budget_filesystem_claim(&producer, *claim);
                self.settle_source_offer(super::SourceDispatch::Filesystem(
                    crate::runtime::RuntimeNativeFilesystemOffer::new(producer.attempt().clone()),
                ));
                let _ = reply.send(result);
                false
            }
            AsyncRuntimeRequest::RefuseNativeFilesystemProducer { producer, reply } => {
                let result = self.service.refuse_native_filesystem_producer(&producer);
                self.settle_source_offer(super::SourceDispatch::Filesystem(
                    crate::runtime::RuntimeNativeFilesystemOffer::new(producer.attempt().clone()),
                ));
                self.dispatch_bookkeeping_candidates();
                let _ = reply.send(result);
                self.notify_event_delivery();
                false
            }
            AsyncRuntimeRequest::TransferRefusedNativeFilesystemProducer {
                producer,
                storage,
                reply,
            } => {
                let previous_sources = self.ready_dispatch_sources();
                let result = self
                    .service
                    .transfer_refused_native_filesystem_producer(&producer, &storage);
                self.dispatch_bookkeeping_candidates();
                if result.as_ref().is_ok_and(|accepted| accepted.is_some()) {
                    self.queue_newly_ready_dispatch_sources(previous_sources);
                }
                let _ = reply.send(result);
                self.notify_event_delivery();
                false
            }
            AsyncRuntimeRequest::TransferNativeFilesystemProducer {
                producer,
                storage,
                reply,
            } => {
                let previous_sources = self.ready_dispatch_sources();
                let result = self
                    .service
                    .transfer_native_filesystem_producer(&producer, &storage);
                self.dispatch_bookkeeping_candidates();
                if result.as_ref().is_ok_and(|accepted| accepted.is_some()) {
                    self.queue_newly_ready_dispatch_sources(previous_sources);
                }
                let _ = reply.send(result);
                self.notify_event_delivery();
                false
            }
            AsyncRuntimeRequest::ObserveNativeFilesystemArchiveStorage { source, reply } => {
                let result = self
                    .service
                    .classify_native_filesystem_archive_storage(&source);
                let _ = reply.send(result);
                false
            }
            AsyncRuntimeRequest::ValidateNativeFilesystemArchiveSettlement {
                settlement,
                reply,
            } => {
                let current = self
                    .service
                    .native_filesystem_archive_settlement_is_current(&settlement);
                let _ = reply.send(Ok(current));
                false
            }
            AsyncRuntimeRequest::ValidateNativeFilesystemArchive { acceptance, reply } => {
                let current = self
                    .service
                    .native_filesystem_archive_acceptance_is_current(&acceptance);
                let _ = reply.send(Ok(current));
                false
            }
            AsyncRuntimeRequest::PrepareNativeFilesystemArchive {
                attempt,
                producer,
                reply,
            } => {
                use crate::runtime::native_filesystem::NativeFilesystemProjection;
                let result = (|| {
                    if let Some(producer) = producer {
                        match self
                            .service
                            .project_joined_filesystem_completion(&attempt, &producer)?
                        {
                            NativeFilesystemProjection::Advanced(_) => {}
                            NativeFilesystemProjection::RetainedAuditFailure(error) => {
                                return Ok(NativeFilesystemProjection::RetainedAuditFailure(error));
                            }
                            NativeFilesystemProjection::RetainedHookDiagnosticRefusal(error) => {
                                return Ok(
                                    NativeFilesystemProjection::RetainedHookDiagnosticRefusal(
                                        error,
                                    ),
                                );
                            }
                            NativeFilesystemProjection::RetainedArchiveAppendRefusal(error) => {
                                return Ok(
                                    NativeFilesystemProjection::RetainedArchiveAppendRefusal(error),
                                );
                            }
                        }
                    }
                    // No audit callback can install a new failure between
                    // joined projection and this source admission check.
                    self.service
                        .prepare_native_filesystem_archive(&attempt)
                        .map(NativeFilesystemProjection::Advanced)
                })();
                let audit = self.service.drain_audit_persistence_transition();
                let admission = self.admit_committed_side_effects(audit.side_effects);
                let result = result.and_then(|value| admission.map(|()| value));
                // Preparation can retain a new original archive candidate even
                // when there is no unrelated runtime event to wake bookkeeping.
                self.dispatch_bookkeeping_candidates();
                let _ = reply.send(result);
                self.notify_event_delivery();
                false
            }
            AsyncRuntimeRequest::NativeFilesystemProgress { delivery } => {
                let progress = delivery
                    .confirmed()
                    .ok()
                    .and_then(|progress| progress.first().cloned());
                let applied = self.service.apply_native_filesystem_progress(&delivery);
                if !matches!(applied, Ok(false))
                    && let Some(progress) = progress
                    && let Some(turn) = self.service.agent_turn_ledger().turn(&progress.turn_id)
                {
                    let transition = self.service.runtime_pane_transition_with_render(
                        &turn.pane_id,
                        true,
                        Some(crate::runtime::RenderInvalidationReason::AgentPrompt),
                    );
                    let _ = self.queue_runtime_side_effects(transition.side_effects);
                    self.notify_event_delivery();
                }
                false
            }
            AsyncRuntimeRequest::NativeFilesystemScopes {
                attempt,
                identity,
                phase,
                path,
                reply,
            } => {
                let result = self
                    .service
                    .native_filesystem_preparation_scopes(&attempt, &identity, phase, &path);
                let _ = reply.send(result);
                false
            }
            AsyncRuntimeRequest::NativeFilesystemCommit {
                attempt,
                identity,
                proposal,
                reply,
            } => {
                let result = self
                    .service
                    .authorize_native_filesystem_commit(&attempt, &identity, &proposal);
                let _ = reply.send(result);
                false
            }
            #[cfg(test)]
            AsyncRuntimeRequest::RetainNativeFilesystemOutcome {
                attempt,
                outcome,
                reply,
            } => {
                let result = self
                    .service
                    .retain_native_filesystem_outcome(&attempt, outcome);
                let _ = reply.send(result);
                false
            }
            AsyncRuntimeRequest::ProjectNativeFilesystemCompletion {
                attempt,
                producer,
                reply,
            } => {
                use crate::runtime::native_filesystem::NativeFilesystemProjection;
                let result = if let Some(producer) = producer {
                    self.service
                        .project_joined_filesystem_completion(&attempt, &producer)
                } else {
                    self.service
                        .project_native_filesystem_completion(&attempt)
                        .map(NativeFilesystemProjection::Advanced)
                };
                // Projection can stage a required audit append while the
                // ordered writer is idle. It must not depend on another
                // event or successful drain to become runnable.
                let audit = self.service.drain_audit_persistence_transition();
                let admission = self.admit_committed_side_effects(audit.side_effects);
                let result = result.and_then(|value| admission.map(|()| value));
                let _ = reply.send(result);
                false
            }
            AsyncRuntimeRequest::CompleteApprovedExternalAction { outcome, reply } => {
                use crate::host::async_runtime::actor_types::ExternalActionCompletion;
                let previous_lifecycle_state = self.service.lifecycle_state();
                let previous_id = self.side_effect_routes.next_transcript_claim_id();
                let result = self
                    .service
                    .complete_external_action_with_retained_refusal(outcome);
                let result = match result {
                    Ok((true, None)) => Box::pin(self.resume_actor_search_suffix())
                        .await
                        .map(|()| (true, None)),
                    result => result,
                };
                self.dispatch_bookkeeping_candidates();
                let result = result.and_then(|(applied, refusal)| {
                    if let Some(error) = refusal {
                        // Preserve the failed reducer's dispatch behavior. The
                        // negative reply still passes through receipt admission.
                        return Ok(ExternalActionCompletion::RetainedAuditRefusal(error));
                    }
                    self.queue_deferred_pane_io_side_effects_from_service()?;
                    self.queue_pending_provider_dispatch_side_effects()?;
                    self.queue_shell_lifecycle_timer_side_effects()?;
                    Ok(ExternalActionCompletion::Applied(applied))
                });
                let should_notify = matches!(result, Ok(ExternalActionCompletion::Applied(_)));
                if let Some(TranscriptReceiptReply::ExternalAction(reply, result)) = self
                    .start_transcript_receipt_admission(
                        previous_id,
                        TranscriptReceiptReply::ExternalAction(reply, result),
                    )
                {
                    let _ = reply.send(result);
                }
                if should_notify {
                    self.notify_event_delivery();
                }
                self.notify_lifecycle_state_if_changed(previous_lifecycle_state);
                false
            }
            AsyncRuntimeRequest::CompleteJoinedBudgetExternalAction {
                key,
                custody,
                adopted,
                reply,
            } => {
                use crate::host::async_runtime::actor_types::ExternalActionCompletion;
                let previous_lifecycle_state = self.service.lifecycle_state();
                let previous_id = self.side_effect_routes.next_transcript_claim_id();
                let result = self
                    .service
                    .complete_joined_budget_external_action(key, custody);
                let _ = adopted.send(());
                let result = match result {
                    Ok((true, None)) => Box::pin(self.resume_actor_search_suffix())
                        .await
                        .map(|()| (true, None)),
                    result => result,
                };
                self.dispatch_bookkeeping_candidates();
                let result = result.and_then(|(applied, refusal)| {
                    if let Some(error) = refusal {
                        return Ok(ExternalActionCompletion::RetainedAuditRefusal(error));
                    }
                    self.queue_deferred_pane_io_side_effects_from_service()?;
                    self.queue_pending_provider_dispatch_side_effects()?;
                    self.queue_shell_lifecycle_timer_side_effects()?;
                    Ok(ExternalActionCompletion::Applied(applied))
                });
                let should_notify = matches!(result, Ok(ExternalActionCompletion::Applied(_)));
                if let Some(TranscriptReceiptReply::ExternalAction(reply, result)) = self
                    .start_transcript_receipt_admission(
                        previous_id,
                        TranscriptReceiptReply::ExternalAction(reply, result),
                    )
                {
                    let _ = reply.send(result);
                }
                if should_notify {
                    self.notify_event_delivery();
                }
                self.notify_lifecycle_state_if_changed(previous_lifecycle_state);
                false
            }
            AsyncRuntimeRequest::ObserveBudgetExternalStdioRetirement {
                key,
                custody,
                reply,
            } => {
                let _ = reply.send(
                    self.service
                        .observe_budget_external_stdio_retirement(&key, &custody),
                );
                false
            }
            AsyncRuntimeRequest::ClaimAgentCommandWork {
                primary_client_id,
                pane_id,
                command,
                input,
                claim_generation,
                conversation_id,
                reply,
            } => {
                let result = self.service.claim_agent_command_work(
                    &primary_client_id,
                    &pane_id,
                    &command,
                    &input,
                    claim_generation,
                    &conversation_id,
                );
                let should_notify = result.is_ok();
                let _ = reply.send(result);
                if should_notify {
                    self.notify_event_delivery();
                }
                false
            }
            AsyncRuntimeRequest::CompleteAgentCommandWork {
                work,
                outcome,
                reply,
            } => {
                let previous_lifecycle_state = self.service.lifecycle_state();
                let previous_id = self.side_effect_routes.next_transcript_claim_id();
                let result = self
                    .service
                    .complete_agent_command_work(&work, *outcome)
                    .and_then(|applied| {
                        self.queue_deferred_pane_io_side_effects_from_service()?;
                        Ok(applied)
                    });
                let should_notify = result.as_ref().is_ok_and(|applied| *applied);
                if let Some(TranscriptReceiptReply::Applied(reply, result)) = self
                    .start_transcript_receipt_admission(
                        previous_id,
                        TranscriptReceiptReply::Applied(reply, result),
                    )
                {
                    let _ = reply.send(result);
                }
                if should_notify {
                    self.notify_event_delivery();
                }
                self.notify_lifecycle_state_if_changed(previous_lifecycle_state);
                false
            }
            AsyncRuntimeRequest::ClaimRecordBrowserRefresh {
                refresh_key,
                generation,
                reply,
            } => {
                let result = self
                    .service
                    .claim_record_browser_refresh(&refresh_key, generation);
                let should_notify = result.is_ok();
                let _ = reply.send(result);
                if should_notify {
                    self.notify_event_delivery();
                }
                false
            }
            AsyncRuntimeRequest::CompleteRecordBrowserRefresh {
                work,
                outcome,
                reply,
            } => {
                let result = self
                    .service
                    .complete_record_browser_refresh(&work, *outcome);
                let should_notify = result.as_ref().is_ok_and(|applied| *applied);
                let _ = reply.send(result);
                if should_notify {
                    self.notify_event_delivery();
                }
                false
            }
            AsyncRuntimeRequest::PrepareAuxiliaryBudget { source, reply } => {
                let result = self.prepare_auxiliary_budget_source(&source);
                let _ = reply.send(result);
                false
            }
            AsyncRuntimeRequest::ClaimAgentCompactionTask {
                pane_id,
                task_generation,
                budget_preparation,
                reply,
            } => {
                let result = budget_preparation
                    .and_then(|preparation| {
                        preparation.map_or(Ok(()), |preparation| {
                            self.service.apply_agent_provider_preparation(preparation)
                        })
                    })
                    .and_then(|()| {
                        self.service
                            .claim_agent_compaction_task(&pane_id, task_generation)
                    });
                // Settle before mandatory lease admission can return early. A
                // constructor failure may already have consumed the pending task.
                self.settle_source_offer(super::SourceDispatch::Compaction(
                    pane_id.clone(),
                    task_generation,
                ));
                if self
                    .service
                    .agent_compaction_task_is_claimed(&pane_id, task_generation)
                {
                    let timer = RuntimeSideEffect::ScheduleTimer {
                        key: RuntimeTimerKey::new(
                            RuntimeTimerKind::CompactionClaim,
                            pane_id.clone(),
                            task_generation,
                        ),
                        delay_ms: DEFAULT_PROVIDER_CLAIM_TIMEOUT_MS,
                    };
                    let lease_started_at = crate::runtime::current_unix_millis();
                    match self.admit_worker_claim_lease(
                        WorkerClaimLease::Compaction {
                            pane_id: &pane_id,
                            generation: task_generation,
                        },
                        vec![timer],
                    ) {
                        Ok(true) => self.service.note_compaction_budget_lease(
                            &pane_id,
                            task_generation,
                            lease_started_at,
                            DEFAULT_PROVIDER_CLAIM_TIMEOUT_MS,
                        ),
                        Ok(false) => {
                            let _ = reply.send(Ok(None));
                            self.notify_event_delivery();
                            return false;
                        }
                        Err(error) => {
                            let _ = reply.send(Err(error));
                            self.notify_event_delivery();
                            return false;
                        }
                    }
                }
                if let Err(Ok(Some(_dispatch))) = reply.send(result) {
                    // This exact dispatch is still ours: no receiver obtained
                    // it, and no worker can produce a future usage callback.
                    let cause = MezError::invalid_state(
                        "compaction claim reply was lost before worker dispatch",
                    );
                    if let Err(error) = self.service.reject_undispatched_agent_compaction_task(
                        &pane_id,
                        task_generation,
                        &cause,
                    ) {
                        // No reply recipient remains. Logical/expense state
                        // was already retired; report secondary failure without
                        // serializing its potentially private error message.
                        eprintln!(
                            "mezzanine: undispatched compaction settlement failed: dispatch={task_generation}; error_kind={:?}",
                            error.kind()
                        );
                    }
                }
                // Constructor refusals also changed logical state and status.
                self.notify_event_delivery();
                false
            }
            AsyncRuntimeRequest::ClaimAgentRememberTask {
                pane_id,
                observation_id,
                budget_preparation,
                reply,
            } => {
                let result = budget_preparation
                    .and_then(|preparation| {
                        preparation.map_or(Ok(()), |preparation| {
                            self.service.apply_agent_provider_preparation(preparation)
                        })
                    })
                    .and_then(|()| {
                        self.service
                            .claim_agent_remember_task(&pane_id, &observation_id)
                    });
                self.settle_source_offer(super::SourceDispatch::Remember(pane_id, observation_id));
                let should_notify = result.is_ok();
                let _ = reply.send(result);
                if should_notify {
                    self.notify_event_delivery();
                }
                false
            }
            AsyncRuntimeRequest::ClaimAgentSessionTitleTask {
                conversation_id,
                dispatch_id,
                budget_preparation,
                reply,
            } => {
                let result = budget_preparation
                    .and_then(|preparation| {
                        preparation.map_or(Ok(()), |preparation| {
                            self.service.apply_agent_provider_preparation(preparation)
                        })
                    })
                    .and_then(|()| {
                        self.service
                            .claim_agent_session_title_dispatch(&conversation_id, &dispatch_id)
                    });
                self.settle_source_offer(super::SourceDispatch::Title(
                    conversation_id,
                    dispatch_id,
                ));
                let should_notify = result.is_ok();
                let _ = reply.send(result);
                if should_notify {
                    self.notify_event_delivery();
                }
                false
            }
            AsyncRuntimeRequest::TakeStreamingSayProjectionWork {
                pane_id,
                turn_id,
                reply,
            } => {
                let result = self
                    .service
                    .take_agent_streaming_say_projection_work(&pane_id, &turn_id);
                let _ = reply.send(result);
                false
            }
            AsyncRuntimeRequest::TakeAgentPresentationResizeWork { pane_id, reply } => {
                let result = self.service.take_agent_presentation_resize_work(&pane_id);
                let _ = reply.send(result);
                false
            }
            AsyncRuntimeRequest::ClaimResizePresentationIndexRecovery { pane_id, reply } => {
                let _ = reply.send(match pane_id {
                    Some(pane_id) => self
                        .service
                        .claim_resize_presentation_index_recovery(&pane_id),
                    None => self.service.poll_recorded_presentation_recovery(),
                });
                false
            }
            AsyncRuntimeRequest::AdoptResizePresentationIndexRecovery { completion, reply } => {
                let adopted = self
                    .service
                    .adopt_resize_presentation_index_recovery(completion);
                if adopted {
                    // The settlement is final even if the bounded route cannot
                    // take all resize dispatches yet. Keep those at their source.
                    let _ = self.queue_fitting_deferred_service_side_effects();
                }
                let _ = reply.send(adopted);
                false
            }
            AsyncRuntimeRequest::ApplyStreamingSayProjection { result, reply } => {
                let applied = self
                    .service
                    .apply_agent_streaming_say_projection_result(result);
                if applied.as_ref().is_ok_and(|applied| *applied) {
                    let side_effects = self
                        .render_side_effects(crate::runtime::RenderInvalidationReason::PaneOutput);
                    let _ = self.queue_runtime_side_effects(side_effects);
                }
                let _ = reply.send(applied);
                false
            }
            AsyncRuntimeRequest::ApplyAgentPresentationResize { result, reply } => {
                let applied = self
                    .service
                    .apply_agent_presentation_resize_result(*result)
                    .and_then(|applied| {
                        self.queue_deferred_pane_io_side_effects_from_service()?;
                        Ok(applied)
                    });
                if applied.as_ref().is_ok_and(|applied| *applied) {
                    let side_effects = self
                        .render_side_effects(crate::runtime::RenderInvalidationReason::PaneOutput);
                    let _ = self.queue_runtime_side_effects(side_effects);
                }
                let _ = reply.send(applied);
                false
            }
            AsyncRuntimeRequest::SubmitRuntimeEvents {
                batch,
                release_reader_on_history_fence,
                reply,
            } => {
                let previous_lifecycle_state = self.service.lifecycle_state();
                let previous_id = self.side_effect_routes.next_transcript_claim_id();
                #[cfg(test)]
                if self.service.hook_audit_receipt().is_some()
                    && let Some((selected, resume)) =
                        self.side_effect_routes.hold_duplicate_for_test.take()
                {
                    selected.send(()).unwrap();
                    resume.await.unwrap();
                }
                let joined_hook = self.service.dispatching_joined_hook();
                let result = Box::pin(self.apply_runtime_event_batch(batch)).await;
                let should_notify = result.as_ref().is_ok_and(|report| report.applied > 0);
                if should_notify {
                    // An applied event can queue a deferred dispatch - a settled
                    // generated title queues one saved-session refresh - and the
                    // control-input and command arms are the only other drains, so
                    // an otherwise idle session would keep the stale page.
                    // Queue pressure retains the service-owned dispatches for
                    // admission after the next side-effect drain.
                    let _ = self.queue_pending_deferred_agent_command_side_effects();
                }
                if should_notify {
                    self.notify_event_delivery();
                }
                self.notify_lifecycle_state_if_changed(previous_lifecycle_state);
                if joined_hook {
                    let failure = self.side_effect_routes.retain_hook_application(&result);
                    if let Some(TranscriptReceiptReply::HookEvent(reply, result, _)) = self
                        .start_transcript_receipt_admission(
                            previous_id,
                            TranscriptReceiptReply::HookEvent(reply, result, failure),
                        )
                    {
                        let _ = reply.send(result);
                    }
                } else if let Ok(report) = result {
                    if let Some(TranscriptReceiptReply::Event(reply, report)) = self
                        .start_transcript_receipt_admission_with_reply(
                            previous_id,
                            TranscriptReceiptReply::Event(reply, report),
                            release_reader_on_history_fence,
                        )
                    {
                        let _ = reply.send(Ok(report));
                    }
                } else if let Err(error) = result
                    && let Some(TranscriptReceiptReply::EventError(reply, error)) = self
                        .start_transcript_receipt_admission(
                            previous_id,
                            TranscriptReceiptReply::EventError(reply, error),
                        )
                {
                    let _ = reply.send(Err(error));
                }
                false
            }
            #[cfg(test)]
            AsyncRuntimeRequest::DrainRuntimeSideEffects { limit, reply } => {
                let _ = reply.send(self.drain_runtime_side_effects(limit));
                false
            }
            AsyncRuntimeRequest::QueueRuntimeSideEffects {
                side_effects,
                reply,
            } => {
                if side_effects
                    .iter()
                    .any(|effect| self.receipt_target_quarantined(effect))
                {
                    let _ = reply.send(Err(MezError::conflict(
                        "original reuse history is quarantined; start a fresh conversation",
                    )));
                    return false;
                }
                let queued = side_effects.len();
                let previous_id = self.side_effect_routes.next_transcript_claim_id();
                let result = self
                    .queue_runtime_side_effects(side_effects)
                    .map(|()| queued);
                if result.is_ok() {
                    self.side_effect_routes
                        .mark_direct_transcript_claims_after(previous_id);
                    if let Some(TranscriptReceiptReply::SideEffects(reply, queued)) = self
                        .start_transcript_receipt_admission(
                            previous_id,
                            TranscriptReceiptReply::SideEffects(reply, queued),
                        )
                    {
                        let _ = reply.send(Ok(queued));
                    }
                } else {
                    let _ = reply.send(result);
                }
                false
            }
            AsyncRuntimeRequest::CompleteTranscriptReceipts {
                results,
                dispatch,
                mut elapsed_ms,
                mut reply,
            } => {
                let group = match &reply {
                    TranscriptReceiptReply::Group(group) => Some(group.clone()),
                    _ => None,
                };
                let group_id = match (group.as_ref(), results.as_slice()) {
                    (Some(group), [(id, _)])
                        if group
                            .lock()
                            .expect("actor-owned receipt reply group")
                            .remaining
                            .contains(id) =>
                    {
                        Some(*id)
                    }
                    (Some(_), _) => return false,
                    (None, _) => None,
                };
                let mut failure = None;
                #[cfg(test)]
                let mut admitted = 0;
                self.side_effect_routes
                    .refresh_reuse_quarantine(&self.service);
                for (id, result) in results {
                    let accepted = result.is_ok();
                    let receipt = result.as_ref().ok().cloned().flatten();
                    let capacity_refused = result
                        .as_ref()
                        .is_err_and(MezError::is_transcript_receipt_capacity_refusal);
                    let Some(first_service_admission) = self
                        .side_effect_routes
                        .finish_dispatched_transcript_receipt(
                            id,
                            dispatch.as_ref(),
                            accepted,
                            receipt,
                            capacity_refused,
                        )
                    else {
                        if group_id.is_some() {
                            // A duplicate or stale callback cannot spend a group slot.
                            return false;
                        }
                        failure.get_or_insert_with(|| {
                            (
                                false,
                                MezError::invalid_state(
                                    "transcript receipt dispatch is no longer current",
                                ),
                            )
                        });
                        continue;
                    };
                    // Count the worker once and only for a current dispatch.
                    if let Some((dependency_wait, blocking)) = elapsed_ms.take() {
                        self.metrics.record_phase_latency(
                            AsyncRuntimeLatencyPhase::TranscriptReceiptDependencyWait,
                            dependency_wait,
                        );
                        self.metrics.record_phase_latency(
                            AsyncRuntimeLatencyPhase::TranscriptReceiptBlocking,
                            blocking,
                        );
                    }
                    if accepted && self.side_effect_routes.park_admitted_reuse_receipt(id) {
                        failure.get_or_insert_with(|| {
                            (first_service_admission, MezError::conflict(
                                "receipt committed but original reuse history is quarantined; start a fresh conversation",
                            ))
                        });
                        continue;
                    }
                    #[cfg(test)]
                    if accepted {
                        admitted += 1;
                    }
                    if let Err(error) = result {
                        if error.is_transcript_receipt_quarantine_refusal() {
                            // An unsubmitted direct descriptor has already been removed.
                            // Service-owned chronology retains its original fence.
                            self.side_effect_routes.retain_reuse_receipt_quarantine(id);
                        }
                        if first_service_admission
                            && !capacity_refused
                            && let Some(RuntimeSideEffect::PersistTranscriptEntries {
                                store,
                                path,
                                batch,
                            }) = self.side_effect_routes.refused_service_receipt(id)
                            && self
                                .service
                                .retain_reuse_archive_receipt_refusal(store, path, batch)
                        {
                            self.side_effect_routes.retain_reuse_receipt_quarantine(id);
                            self.dispatch_pending_agent_prompt_history();
                        }
                        if first_service_admission
                            && error.transcript_receipt_overlap_observations()
                                == Some((true, false))
                            && let Some(RuntimeSideEffect::PersistTranscriptEntries {
                                store,
                                path,
                                batch,
                            }) = self.side_effect_routes.refused_service_receipt(id)
                        {
                            // A shared snapshot can owe both MCP bookkeeping and
                            // native producer settlement. Neither subsumes the other.
                            let mcp = self
                                .service
                                .retain_ordinary_mcp_receipt_refusal(store, path, batch, &error);
                            let native = self
                                .service
                                .retain_native_filesystem_first_archive_receipt_refusal(
                                    store, path, batch, &error,
                                );
                            if mcp || native {
                                self.side_effect_routes.retain_original_receipt_refusal(id);
                            }
                        }
                        failure.get_or_insert((first_service_admission, error));
                    }
                }
                // A successful prefix may be ready even when a later receipt
                // in the same producer submission was rejected.
                self.notify_side_effect_delivery();
                if let (Some(group), Some(id)) = (group, group_id) {
                    let mut group = group.lock().expect("actor-owned receipt reply group");
                    if !group.remaining.remove(&id) {
                        return false;
                    }
                    if let Some((first_admission, error)) = failure.take()
                        && group
                            .failure
                            .as_ref()
                            .is_none_or(|(earlier, ..)| id < *earlier)
                    {
                        group.failure = Some((id, first_admission, error));
                    }
                    #[cfg(test)]
                    {
                        group.admitted += admitted;
                        admitted = group.admitted;
                    }
                    if !group.remaining.is_empty() {
                        return false;
                    }
                    reply = group
                        .reply
                        .take()
                        .expect("receipt group owns one producer reply");
                    failure = group.failure.take().map(|(_, first, error)| (first, error));
                }
                // These producers have no error-bearing reply. Report only the
                // stage, kind and qualified mismatch; no storage paths or payloads.
                let report_failure = match &reply {
                    TranscriptReceiptReply::Startup => true,
                    #[cfg(test)]
                    TranscriptReceiptReply::Recovery(..) => true,
                    _ => false,
                };
                if report_failure && let Some((first_service_admission, error)) = &failure {
                    let mut diagnostic = serde_json::json!({
                        "kind": "transcript_receipt_admission_failed",
                        "error_kind": format!("{:?}", error.kind()),
                    });
                    if let Some((artifacts_observed_absent, recovered_prior_history)) =
                        error.transcript_receipt_overlap_observations()
                    {
                        diagnostic["verified_overlap_mismatch"] = true.into();
                        diagnostic["receipt_artifacts_observed_absent"] =
                            artifacts_observed_absent.into();
                        diagnostic["recovered_prior_history"] = recovered_prior_history.into();
                        diagnostic["first_service_admission"] = (*first_service_admission).into();
                    }
                    if self
                        .service
                        .append_runtime_diagnostic_event(diagnostic.to_string())
                        .is_ok()
                    {
                        self.notify_event_delivery();
                    }
                }
                let failure = failure.map(|(_, error)| error);
                match reply {
                    TranscriptReceiptReply::Startup => {}
                    TranscriptReceiptReply::Group(_) => {
                        unreachable!("receipt group reply was resolved above")
                    }
                    #[cfg(test)]
                    TranscriptReceiptReply::Recovery(sender, already_recovered) => {
                        let _ = sender.send(Ok(already_recovered.saturating_add(admitted)));
                    }
                    TranscriptReceiptReply::ControlContinuation(continuation) => {
                        if let Some(error) = failure {
                            if let AsyncRuntimeRequest::HandleControlInputWithSnapshots {
                                reply,
                                ..
                            } = *continuation
                            {
                                let _ = reply.send(Err(error));
                            }
                        } else {
                            self.dispatch_control_continuation(continuation);
                        }
                    }
                    TranscriptReceiptReply::Control(sender, result) => {
                        let _ = sender.send(match failure {
                            Some(error) if result.is_ok() => Err(error),
                            _ => *result,
                        });
                    }
                    TranscriptReceiptReply::Command(sender, result) => {
                        let _ = sender.send(match failure {
                            Some(error) if result.is_ok() => Err(error),
                            _ => result,
                        });
                    }
                    TranscriptReceiptReply::TerminalStatus(work, reply) => {
                        if let Some(error) = failure {
                            let result = self
                                .service
                                .complete_terminal_status_work(&work, Err(error));
                            let _ = reply.send(result);
                        } else {
                            self.dispatch_terminal_status_query(work, reply);
                        }
                    }
                    TranscriptReceiptReply::StatusControl(work, mut completion) => {
                        if let Some(error) = failure {
                            if let AsyncRuntimeRequest::CompleteStatusControlInput {
                                result, ..
                            } = &mut *completion
                            {
                                *result = Err(error);
                            }
                            self.dispatch_control_continuation(completion);
                        } else {
                            match work {
                                Some(work) => {
                                    self.dispatch_status_control_query(*work, *completion)
                                }
                                None => self.dispatch_control_continuation(completion),
                            }
                        }
                    }
                    TranscriptReceiptReply::TerminalLayout {
                        sequence,
                        work,
                        reply,
                    } => {
                        if let Some(error) = failure {
                            if let crate::runtime::RuntimeTerminalSequenceWork::Status(status) =
                                work.as_ref()
                            {
                                let _ = self
                                    .service
                                    .complete_terminal_status_outcomes(status, Err(error.clone()));
                            }
                            self.advance_terminal_layout_sequence(
                                self.side_effect_routes.next_transcript_claim_id(),
                                sequence,
                                *reply,
                                Some(error),
                            );
                        } else {
                            self.dispatch_terminal_layout_work(sequence, work, reply);
                        }
                    }
                    TranscriptReceiptReply::TerminalLayoutTail(publication) => {
                        self.finish_terminal_layout_tail(publication, failure);
                    }
                    TranscriptReceiptReply::Applied(sender, result) => {
                        let _ = sender.send(match failure {
                            Some(error) if result.is_ok() => Err(error),
                            _ => result,
                        });
                    }
                    TranscriptReceiptReply::ExternalAction(sender, result) => {
                        let _ = sender.send(
                            result.and_then(|disposition| failure.map_or(Ok(disposition), Err)),
                        );
                    }
                    TranscriptReceiptReply::TerminalStep(sender, result) => {
                        let _ = sender.send(match failure {
                            Some(error) if result.is_ok() => Err(error),
                            _ => result,
                        });
                    }
                    TranscriptReceiptReply::Event(sender, report) => {
                        let _ = sender.send(failure.map_or(Ok(report), Err));
                    }
                    TranscriptReceiptReply::EventError(sender, error) => {
                        let _ = sender.send(Err(error));
                    }
                    TranscriptReceiptReply::HookEvent(sender, result, _) => {
                        let result = match (result, failure) {
                            (Err(primary), Some(error)) => {
                                let mut errors = crate::error::TeardownErrors::default();
                                errors.record("hook reconciliation", primary);
                                errors.record("hook transcript receipt", error);
                                Err(errors.finish().unwrap_err())
                            }
                            (Ok(_), Some(error)) => Err(error),
                            (result, None) => result,
                        };
                        let _ = sender.send(result);
                    }
                    TranscriptReceiptReply::SideEffects(sender, queued) => {
                        let _ = sender.send(failure.map_or(Ok(queued), Err));
                    }
                }
                false
            }
            AsyncRuntimeRequest::DrainAgentProviderDispatchSideEffects {
                limit,
                for_driver,
                reply,
            } => {
                let result = if for_driver {
                    self.drain_provider_driver_dispatches(limit)
                } else {
                    self.drain_agent_provider_dispatch_side_effects(limit)
                };
                let _ = reply.send(result);
                false
            }
            AsyncRuntimeRequest::DrainAgentCommandDispatchSideEffects { limit, reply } => {
                let _ = reply.send(self.drain_agent_command_dispatch_side_effects(limit));
                false
            }
            AsyncRuntimeRequest::DrainRenderSideEffects { limit, reply } => {
                let _ = reply.send(self.drain_render_side_effects(limit));
                false
            }
            AsyncRuntimeRequest::DrainRenderSideEffectsForClient {
                client_id,
                limit,
                reply,
            } => {
                let _ = reply.send(self.drain_render_side_effects_for_client(&client_id, limit));
                false
            }
            AsyncRuntimeRequest::DrainClientOutputFlushSideEffects {
                client_id,
                limit,
                reply,
            } => {
                let _ = reply
                    .send(self.drain_client_output_flush_side_effects(client_id.as_ref(), limit));
                false
            }
            AsyncRuntimeRequest::DrainTimerSideEffects { limit, reply } => {
                let _ = reply.send(self.drain_timer_side_effects(limit));
                false
            }
            AsyncRuntimeRequest::DrainPersistenceSideEffects { limit, reply } => {
                let _ = reply.send(self.drain_persistence_side_effects(limit));
                false
            }
            #[cfg(test)]
            AsyncRuntimeRequest::InspectQueuedPersistenceForTests { limit, reply } => {
                let _ = reply.send(
                    self.side_effect_routes
                        .inspect_queued_persistence_for_tests(limit),
                );
                false
            }
            #[cfg(test)]
            AsyncRuntimeRequest::DrainPersistenceClaims { limit, reply } => {
                let _ = reply.send(self.drain_persistence_claims(limit));
                false
            }
            AsyncRuntimeRequest::DrainPersistenceAttempts {
                limit,
                separate_bookkeeping,
                parallel_append_only,
                ordered_writer,
                final_drain,
                audit_batch_finished,
                reply,
            } => {
                if !reply.is_closed() {
                    if ordered_writer {
                        let mut recovered = super::RuntimeEventBatch::new();
                        for outcome in self.side_effect_routes.recover_retention_writes() {
                            recovered.push(super::RuntimeEvent::Persistence(outcome));
                        }
                        for outcome in self
                            .side_effect_routes
                            .reconcile_reuse_archive_claims(&self.service)
                        {
                            recovered.push(super::RuntimeEvent::Persistence(outcome));
                        }
                        if !recovered.events.is_empty() {
                            let previous_id = self.side_effect_routes.next_transcript_claim_id();
                            let result = Box::pin(self.apply_runtime_event_batch(recovered)).await;
                            let _ = self.start_transcript_receipt_admission(
                                previous_id,
                                TranscriptReceiptReply::Startup,
                            );
                            self.notify_event_delivery();
                            if let Err(error) = result {
                                let _ = reply.send(Err(error));
                                return false;
                            }
                        }
                    }
                    if ordered_writer
                        && self.transcript_receipt_slots.available_permits() != 0
                        && let Some(receipt) = self
                            .side_effect_routes
                            .take_receipt_capacity_retry(self.first_unreserved_deferred_receipt())
                    {
                        self.dispatch_transcript_receipt_worker(
                            vec![receipt],
                            TranscriptReceiptReply::Startup,
                        );
                    }
                    // Decide again at the actual selection point. A receipt
                    // may have become ready since the writer's lateral probe.
                    let attempts = if ordered_writer {
                        self.drain_parallel_append().and_then(|appends| {
                            if parallel_append_only || !appends.is_empty() {
                                Ok(appends)
                            } else {
                                self.drain_persistence_attempts_observed(
                                    limit,
                                    separate_bookkeeping,
                                    true,
                                    audit_batch_finished,
                                )
                            }
                        })
                    } else {
                        self.drain_persistence_attempts_observed(
                            limit,
                            separate_bookkeeping,
                            false,
                            None,
                        )
                    };
                    let result = attempts.and_then(|attempts| {
                        if final_drain {
                            self.side_effect_routes.mark_final_drain_attempts(&attempts);
                        }
                        let drained = final_drain
                            && !parallel_append_only
                            && attempts.is_empty()
                            && self.side_effect_routes.final_writer_drain_ready()?;
                        Ok((attempts, drained))
                    });
                    let _ = reply.send(result);
                }
                false
            }
            AsyncRuntimeRequest::TakeProviderBookkeeping { reply } => {
                if !reply.is_closed() {
                    // A cancelled request must not discard unissued work.
                    let work = self
                        .side_effect_routes
                        .take_provider_bookkeeping(&self.service);
                    let owner = work
                        .as_ref()
                        .map(|work| (work.turn.conversation_id.clone(), work.issuance.clone()));
                    match (reply.send(work), owner) {
                        (Ok(()), Some((conversation, issuance))) => {
                            let witness =
                                std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
                            issuance.bind_independent_read(witness.clone());
                            self.side_effect_routes
                                .note_independent_read(conversation, &witness);
                            self.record_provider_bookkeeping_drain();
                        }
                        (Err(Some(work)), _) => {
                            self.side_effect_routes.restore_provider_bookkeeping(work);
                        }
                        _ => {}
                    }
                }
                false
            }
            AsyncRuntimeRequest::PollObjectiveMirror { allow_claim, reply } => {
                let _ = reply.send(self.service.poll_runtime_objective_mirror(allow_claim));
                false
            }
            AsyncRuntimeRequest::StartTranscriptWriter { reply } => {
                if !reply.is_closed() {
                    if self.side_effect_routes.has_live_transcript_write() {
                        let _ = reply.send(Err(MezError::conflict(
                            "original transcript write reservation is still active",
                        )));
                    } else {
                        self.side_effect_routes.recover_claimed_transcripts();
                        self.side_effect_routes.retry_failed_transcript_receipts();
                        let _ = self
                            .start_transcript_receipt_admission(0, TranscriptReceiptReply::Startup);
                        let _ = reply.send(Ok(()));
                    }
                }
                false
            }
            #[cfg(test)]
            AsyncRuntimeRequest::RecoverClaimedTranscripts { reply } => {
                if self.side_effect_routes.has_live_transcript_write() {
                    let _ = reply.send(Err(MezError::conflict(
                        "original transcript write reservation is still active",
                    )));
                    return false;
                }
                let recovered = self.side_effect_routes.recover_claimed_transcripts();
                self.side_effect_routes.retry_failed_transcript_receipts();
                if let Some(TranscriptReceiptReply::Recovery(reply, recovered)) = self
                    .start_transcript_receipt_admission(
                        0,
                        TranscriptReceiptReply::Recovery(reply, recovered),
                    )
                {
                    let _ = reply.send(Ok(recovered));
                }
                false
            }
            #[cfg(test)]
            AsyncRuntimeRequest::DrainHookSideEffects { limit, reply } => {
                let _ = reply.send(self.drain_hook_side_effects(limit));
                false
            }
            AsyncRuntimeRequest::OfferProgramHook { reply } => {
                if !reply.is_closed() {
                    let _ = reply.send(self.offer_program_hook());
                }
                false
            }
            AsyncRuntimeRequest::AuthorizeRetainedPromptHook { receipt, reply } => {
                if reply.is_closed() {
                    return false;
                }
                let Some(owner) = self
                    .side_effect_routes
                    .retained_prompt_hook_owner(&receipt)
                    .cloned()
                else {
                    let _ = reply.send(Ok(None));
                    return false;
                };
                if !self
                    .side_effect_routes
                    .begin_retained_hook_observation(&receipt)
                {
                    let _ = reply.send(Ok(None));
                    return false;
                }
                let (work, permit) = match self.service.capture_retained_hook_policy(&owner) {
                    Ok(Some(input)) => input,
                    Ok(None) | Err(_) => {
                        self.service.cancel_retained_prompt_hook(&owner);
                        let _ = reply.send(Ok(None));
                        return false;
                    }
                };
                let sender = self.sender.clone();
                self.spawn_history_worker(async move {
                    let observation = tokio::task::spawn_blocking(move || {
                        let _permit = permit;
                        work.observe()
                    })
                    .await
                    .map_err(|error| {
                        MezError::invalid_state(format!(
                            "retained hook policy worker failed: {error}"
                        ))
                    });
                    let _ = sender
                        .send(AsyncRuntimeRequestEnvelope::new(
                            AsyncRuntimeRequest::CompleteRetainedPromptHookAuthorization {
                                receipt,
                                observation: Box::new(observation),
                                reply,
                            },
                        ))
                        .await;
                });
                false
            }
            AsyncRuntimeRequest::CompleteRetainedPromptHookAuthorization {
                receipt,
                observation,
                reply,
            } => {
                if !reply.is_closed() {
                    let result = (|| {
                        let Some(owner) = self
                            .side_effect_routes
                            .retained_prompt_hook_owner(&receipt)
                            .cloned()
                        else {
                            return Ok(None);
                        };
                        if !self
                            .service
                            .authorize_retained_prompt_hook(&owner, *observation)?
                        {
                            return Ok(None);
                        }
                        let Some(permit) =
                            self.side_effect_routes.grant_retained_hook_launch(&receipt)
                        else {
                            return Ok(None);
                        };
                        if !self
                            .service
                            .bind_retained_hook_launch_permit(&owner, permit.clone())
                        {
                            permit.store(false, std::sync::atomic::Ordering::SeqCst);
                            return Ok(None);
                        }
                        Ok(Some(permit))
                    })();
                    let _ = reply.send(result);
                }
                false
            }
            AsyncRuntimeRequest::CompleteRetainedPromptHookContinuation { event, observation } => {
                let crate::runtime::AsyncHookEvent::ProgramCompleted {
                    receipt,
                    plan,
                    result,
                    continuation:
                        Some(
                            owner @ crate::runtime::ProgramHookContinuation::RetainedPrompt {
                                ..
                            },
                        ),
                    ..
                } = *event
                else {
                    return false;
                };
                if !receipt.is_adopted() {
                    return false;
                }
                if !self.service.retained_prompt_hook_owner_is_current(&owner) {
                    self.service.cancel_retained_prompt_hook(&owner);
                    return false;
                }
                let previous_sources = self.ready_dispatch_sources();
                match self.service.complete_retained_prompt_submit_hook(
                    &owner,
                    &plan,
                    &result,
                    *observation,
                ) {
                    Ok(true) => {
                        if let crate::runtime::ProgramHookContinuation::RetainedPrompt {
                            pane,
                            conversation,
                            command,
                            ..
                        } = &owner
                        {
                            let preparations =
                                self.service.take_matching_agent_history_preparations(Some((
                                    pane,
                                    conversation,
                                    *command,
                                )));
                            self.dispatch_agent_history_preparations(preparations);
                        }
                    }
                    Ok(false) => {}
                    Err(error) => {
                        let _ = self.service.append_runtime_diagnostic_event(format!(
                            r#"{{"kind":"retained_hook_continuation_failed","error_kind":"{:?}"}}"#,
                            error.kind(),
                        ));
                    }
                }
                let _ = self.queue_fitting_deferred_service_side_effects();
                self.queue_newly_ready_dispatch_sources(previous_sources);
                self.notify_event_delivery();
                false
            }
            AsyncRuntimeRequest::CompleteRetainedTrustObservation {
                pane,
                permit,
                receipt,
                observation,
            } => {
                let previous_sources = self.ready_dispatch_sources();
                match self.service.complete_retained_trust_observation(
                    &pane,
                    &receipt,
                    *observation,
                    permit,
                ) {
                    Ok(None) => return false,
                    Ok(Some(preparations)) => {
                        self.dispatch_agent_history_preparations(preparations)
                    }
                    Err(error) => {
                        let _ = self.service.append_runtime_diagnostic_event(format!(
                            r#"{{"kind":"retained_trust_preparation_failed","error_kind":"{:?}"}}"#,
                            error.kind(),
                        ));
                    }
                }
                let _ = self.queue_fitting_deferred_service_side_effects();
                self.queue_newly_ready_dispatch_sources(previous_sources);
                self.notify_event_delivery();
                false
            }
            AsyncRuntimeRequest::DrainHostClipboardSideEffects { limit, reply } => {
                let _ = reply.send(self.drain_host_clipboard_side_effects(limit));
                false
            }
            AsyncRuntimeRequest::DrainStatusPillSideEffects { limit, reply } => {
                let _ = reply.send(self.drain_status_pill_side_effects(limit));
                false
            }
            AsyncRuntimeRequest::DrainPaneIoSideEffects {
                pane_id,
                limit,
                reply,
            } => {
                let _ = reply.send(self.drain_pane_io_side_effects(&pane_id, limit));
                false
            }
            AsyncRuntimeRequest::DrainPaneProcessIoSideEffects {
                instance,
                limit,
                reply,
            } => {
                let _ = reply.send(self.drain_pane_process_io_side_effects(&instance, limit));
                false
            }
            AsyncRuntimeRequest::AcceptJoinedNativePaneRetirement { receipt, reply } => {
                self.service
                    .record_budget_child_native_join(receipt.instance());
                let _ = reply.send(());
                false
            }
            AsyncRuntimeRequest::TakeExactShellInputCancellation {
                instance,
                marker,
                reply,
            } => {
                let _ = reply.send(self.take_exact_shell_input_cancellation(&instance, &marker));
                false
            }
            AsyncRuntimeRequest::TakeRunningPaneProcessesForAdapter { limit, reply } => {
                let result = self
                    .service
                    .take_running_pane_process_instances_for_adapter(limit);
                let _ = reply.send(result);
                false
            }
            AsyncRuntimeRequest::Shutdown { .. } => {
                unreachable!("shutdown is handled before async request dispatch")
            }
        }
    }
}
