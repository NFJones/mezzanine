//! Actor admission of original authorized native message-action sources.
//!
//! Semantic/permission custody precedes the root's capacity selection. One FIFO
//! source is prepared per actor turn; actual issued work joins the same private
//! acceptance lane as raw sends. Provider permits and observer receivers do not
//! own storage progress or final original result attribution.

use super::*;
use crate::runtime::{
    RuntimeBudgetActivityFailure, RuntimeBudgetNativeClaim, RuntimeBudgetNativeClaimPreparation,
    RuntimeBudgetStoredMessagePermit, RuntimeMessageActionSource,
};

pub(in crate::host::async_runtime) struct StoredSendBudgetReader {
    source: RuntimeMessageActionSource,
    failure: RuntimeBudgetActivityFailure,
    pub(super) task:
        std::sync::Arc<tokio::sync::Mutex<tokio::task::JoinHandle<Box<RuntimeBudgetNativeClaim>>>>,
}

impl std::fmt::Debug for StoredSendBudgetReader {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StoredSendBudgetReader")
            .field("source", &self.source)
            .finish_non_exhaustive()
    }
}

#[cfg(test)]
pub(super) struct StoredSendReaderGate {
    entered: std::sync::Arc<tokio::sync::Notify>,
    release: std::sync::mpsc::Receiver<()>,
}

impl AsyncRuntimeSessionActor {
    #[cfg(test)]
    pub(in crate::host) fn gate_stored_send_reader_for_tests(
        &mut self,
    ) -> (
        std::sync::Arc<tokio::sync::Notify>,
        std::sync::mpsc::Sender<()>,
    ) {
        let entered = std::sync::Arc::new(tokio::sync::Notify::new());
        let (release, receiver) = std::sync::mpsc::channel();
        let owner = self.message_custody.as_mut().expect("fixture custody root");
        assert!(
            owner
                .stored_send_reader_gate
                .replace(StoredSendReaderGate {
                    entered: entered.clone(),
                    release: receiver,
                })
                .is_none()
        );
        (entered, release)
    }

    #[cfg(test)]
    pub(in crate::host) fn observe_stored_send_denial_for_tests(
        &mut self,
    ) -> oneshot::Receiver<(String, String)> {
        let (sender, receiver) = oneshot::channel();
        let owner = self.message_custody.as_mut().expect("fixture custody root");
        assert!(owner.stored_send_denial_probe.replace(sender).is_none());
        receiver
    }

    pub(super) fn send_admission_ready(&self) -> bool {
        self.storage_lane_ready()
            && self
                .message_custody
                .as_ref()
                .is_none_or(|o| o.continuity_retry_at.is_none())
    }

    /// Registration backoff prevents issuance, not pressure accounting for a
    /// queued action. A metadata-only retry also owns no issued work; keep
    /// its timer intact while starting the independent sender deadline.
    pub(super) fn registration_preflight_ready(&self) -> bool {
        self.message_state.send_reader.is_none()
            && self.message_state.send_shutdown.is_none()
            && !self.service.message_restore_pending()
            && self.message_custody.as_ref().is_some_and(|o| {
                o.can_interrupt_metadata_capture()
                    || (o.continuity_retry_at.is_some() && self.storage_lane_ready())
            })
            && self
                .service
                .message_service()
                .pending_native_continuity()
                .is_some()
    }

    /// Unissued registration backoff fences new sends, not the reclamation
    /// that can release enough storage to publish the registration itself.
    pub(super) fn storage_lane_ready(&self) -> bool {
        self.message_state.send_reader.is_none()
            && self.message_state.send_shutdown.is_none()
            && !self.service.message_restore_pending()
            && self.message_custody.as_ref().is_none_or(|o| {
                o.wake.is_none()
                    && o.pending.is_none()
                    && o.failure.is_none()
                    && o.shutdown.is_none()
            })
    }

    /// Selects at most one queued original when the actual root lane is idle.
    /// Errors before issuance settle only an unaccepted original; issued errors
    /// remain under Pending::Action until actual positive/refusal reconciliation.
    pub(super) fn pump_stored_message_actions(&mut self) {
        if let Err(error) = self.service.recover_stored_message_continuations() {
            if let Some(owner) = self.message_custody.as_mut() {
                owner.failure.get_or_insert(error);
            } else {
                self.message_state.send_failure.get_or_insert(error);
            }
        }
        self.pump_native_message_continuity();
        if !self.send_admission_ready() {
            // Recheck one queued original independently of another source's
            // worker or budget read. A positive check never issues through it.
            if let Some((at, source)) = self.service.next_pressure_check()
                && at <= std::time::Instant::now()
            {
                if self.preflight_or_drain(&source) {
                    let _ = self
                        .service
                        .clear_pressure_waiter_after_ready_preflight(&source);
                }
            } else if self.registration_preflight_ready()
                && let Some(source) = self.service.pending_stored_message_actions().first()
            {
                self.preflight_or_drain(source);
            }
            return;
        }
        let Some(source) = self
            .service
            .pending_stored_message_actions()
            .into_iter()
            .next()
        else {
            return;
        };
        if !self.preflight_or_drain(&source) {
            return;
        }
        match self.service.prepare_budget_stored_message_claim(&source) {
            RuntimeBudgetNativeClaimPreparation::Disabled => {
                self.issue_stored_message_action(source, None)
            }
            RuntimeBudgetNativeClaimPreparation::Refused => {
                self.service.defer_stored_message_budget_claim(&source)
            }
            RuntimeBudgetNativeClaimPreparation::Work(work) => {
                let failure = work.failure_capture();
                #[cfg(test)]
                let gate = self
                    .message_custody
                    .as_mut()
                    .and_then(|o| o.stored_send_reader_gate.take());
                self.message_state.send_reader = Some(StoredSendBudgetReader {
                    source,
                    failure,
                    task: std::sync::Arc::new(tokio::sync::Mutex::new(
                        tokio::task::spawn_blocking(move || {
                            #[cfg(test)]
                            if let Some(gate) = gate {
                                gate.entered.notify_one();
                                gate.release
                                    .recv_timeout(std::time::Duration::from_secs(8))
                                    .unwrap();
                            }
                            work.execute()
                        }),
                    )),
                });
            }
        }
    }

    pub(super) fn finish_stored_send_budget_reader(
        &mut self,
        result: std::result::Result<Box<RuntimeBudgetNativeClaim>, tokio::task::JoinError>,
    ) {
        let Some(reader) = self.message_state.send_reader.take() else {
            return;
        };
        #[cfg(test)]
        let denial = result.as_ref().ok().and_then(|claim| {
            claim.writer_numerically_denied_for_tests().then(|| {
                let (turn, action) = claim.subject();
                (turn.to_owned(), action.to_owned())
            })
        });
        let permit = match result {
            Ok(claim) => self
                .service
                .finish_budget_stored_message_claim(&reader.source, *claim),
            Err(_) => {
                self.service.fail_budget_activity_read(reader.failure);
                None
            }
        };
        if let Some(permit) = permit
            && self.send_admission_ready()
        {
            if self.preflight_or_drain(&reader.source) {
                self.issue_stored_message_action(reader.source, Some(permit));
            }
        } else {
            self.service
                .defer_stored_message_budget_claim(&reader.source);
            #[cfg(test)]
            if let Some(denial) = denial
                && let Some(owner) = self.message_custody.as_mut()
                && let Some(probe) = owner.stored_send_denial_probe.take()
            {
                let _ = probe.send(denial);
            }
        }
    }

    /// A transition to pressure can leave every sender holding unread input.
    /// Use the same receive path before and after an asynchronous budget read.
    fn preflight_or_drain(&mut self, source: &RuntimeMessageActionSource) -> bool {
        let now = super::super::coalesce::async_runtime_current_unix_millis();
        match self.service.preflight_message_source(source, now) {
            Ok(true) => return true,
            Ok(false)
                if !self.service.stored_message_action_outcome_is_owned(source)
                    && !self.service.native_input_storage_required() =>
            {
                self.deliver_stored_message_action_input();
                if let Err(error) = self.queue_peer_message_delivery_timer_if_needed(now) {
                    self.message_state.send_failure.get_or_insert(error);
                }
            }
            Ok(false) => self.notify_event_delivery(),
            Err(error) => {
                self.message_state.send_failure.get_or_insert(error);
            }
        }
        false
    }

    fn issue_stored_message_action(
        &mut self,
        source: RuntimeMessageActionSource,
        budget: Option<RuntimeBudgetStoredMessagePermit>,
    ) {
        let now_ms = super::super::coalesce::async_runtime_current_unix_millis();
        let Some(owner) = self.message_custody.as_mut() else {
            match self.service.resume_volatile_send(&source, now_ms, budget) {
                Ok(true) => {
                    self.deliver_stored_message_action_input();
                    self.notify_message_delivery();
                    if let Err(error) = self.queue_peer_message_delivery_timer_if_needed(now_ms) {
                        self.message_state.send_failure.get_or_insert(error);
                    }
                }
                Ok(false) => self.notify_event_delivery(),
                Err(error) => {
                    self.message_state.send_failure.get_or_insert(error);
                }
            }
            // A committed delivery and a sender-side projection error are
            // independent. The exact group retains any projection failure.
            if self.service.stored_message_action_outcome_is_owned(&source)
                && let Err(error) = self.service.project_stored_message_action(&source)
            {
                self.message_state.send_failure.get_or_insert(error);
            }
            return;
        };
        let admission = match self.service.select_stored_message_action(&source, now_ms) {
            Ok(Some(admission)) => admission,
            Ok(None) => return,
            Err(error) => {
                let refusal = if error.is_message_capacity() {
                    MessageError::new(
                        mez_agent::messaging::MessageErrorKind::Capacity,
                        error.message(),
                    )
                } else {
                    MessageError::invalid_state(error.message())
                };
                let result = self
                    .service
                    .reject_queued_stored_message_action(&source, refusal)
                    .and_then(|()| {
                        self.service
                            .project_stored_message_action(&source)
                            .map(|_| ())
                    });
                if let Err(error) = result {
                    owner.failure = Some(error);
                }
                self.notify_event_delivery();
                return;
            }
        };
        // Install continuation ownership before a physical worker can start.
        owner.pending = Some(Pending::Action(admission));
        owner.wake = Some(Wake::Observe);
        let result = match &owner.pending {
            Some(Pending::Action(admission)) => self.service.start_stored_message_action(
                admission,
                budget,
                |messages, ticket, requests| owner.root.start(messages, ticket, requests),
            ),
            _ => Err(MezError::invalid_state(
                "message actor preparation owner unavailable",
            )),
        };
        if let Err(error) = result {
            let cancelled = match &owner.pending {
                Some(Pending::Action(admission)) => {
                    self.service.cancel_stored_message_preparation(admission)
                }
                _ => Err(MezError::invalid_state(
                    "message actor cancellation owner unavailable",
                )),
            };
            match cancelled {
                Ok(()) => {
                    owner.pending.take();
                    owner.wake = None;
                    let result = self
                        .service
                        .reject_queued_stored_message_action(
                            &source,
                            MessageError::invalid_state(error.message()),
                        )
                        .and_then(|()| {
                            self.service
                                .project_stored_message_action(&source)
                                .map(|_| ())
                        });
                    if let Err(error) = result {
                        owner.failure = Some(error);
                    }
                }
                Err(cancel_error) => {
                    // Uncertain/issued work keeps its exact actor/root owner;
                    // failure to cancel is never evidence of noncommit.
                    owner.failure = Some(cancel_error);
                    owner.wake = Some(Wake::Observe);
                }
            }
            self.notify_event_delivery();
        }
    }

    /// Drain accepted peer input independently of the sending action. A
    /// receive failure can neither undo acceptance nor release a pending send.
    pub(super) fn deliver_stored_message_action_input(&mut self) {
        if self
            .service
            .deliver_pending_runtime_agent_messages(
                super::super::coalesce::async_runtime_current_unix_millis(),
            )
            .is_err()
        {
            eprintln!("mez: native MMP delivery deferred during send admission");
        }
        self.notify_event_delivery();
    }
}
