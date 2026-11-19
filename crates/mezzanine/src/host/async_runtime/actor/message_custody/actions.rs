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

pub(super) struct StoredSendBudgetReader {
    source: RuntimeMessageActionSource,
    failure: RuntimeBudgetActivityFailure,
    pub(super) task:
        std::sync::Arc<tokio::sync::Mutex<tokio::task::JoinHandle<Box<RuntimeBudgetNativeClaim>>>>,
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

    /// Selects at most one queued original when the actual root lane is idle.
    /// Errors before issuance settle only an unaccepted original; issued errors
    /// remain under Pending::Action until actual positive/refusal reconciliation.
    pub(super) fn pump_stored_message_actions(&mut self) {
        if let Err(error) = self.service.recover_stored_message_continuations()
            && let Some(owner) = self.message_custody.as_mut()
        {
            owner.failure.get_or_insert(error);
        }
        self.pump_native_message_continuity();
        let Some(owner) = self.message_custody.as_mut() else {
            return;
        };
        if owner.wake.is_some()
            || owner.pending.is_some()
            || owner.failure.is_some()
            || owner.shutdown.is_some()
            || owner.stored_send_budget_reader.is_some()
        {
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
                let gate = owner.stored_send_reader_gate.take();
                owner.stored_send_budget_reader = Some(StoredSendBudgetReader {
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
        let Some(owner) = self.message_custody.as_mut() else {
            return;
        };
        let Some(reader) = owner.stored_send_budget_reader.take() else {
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
            && owner.pending.is_none()
            && owner.wake.is_none()
            && owner.failure.is_none()
            && owner.shutdown.is_none()
        {
            self.issue_stored_message_action(reader.source, Some(permit));
        } else {
            self.service
                .defer_stored_message_budget_claim(&reader.source);
            #[cfg(test)]
            if let Some(denial) = denial
                && let Some(probe) = owner.stored_send_denial_probe.take()
            {
                let _ = probe.send(denial);
            }
        }
    }

    fn issue_stored_message_action(
        &mut self,
        source: RuntimeMessageActionSource,
        budget: Option<RuntimeBudgetStoredMessagePermit>,
    ) {
        let Some(owner) = self.message_custody.as_mut() else {
            return;
        };
        let now_ms = super::super::coalesce::async_runtime_current_unix_millis();
        let admission = match self.service.prepare_stored_message_action(&source, now_ms) {
            Ok(admission) => admission,
            Err(error) => {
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

    /// Completes only an actually adopted original source's canonical result.
    /// Receiver recovery errors cannot undo that irreversible acceptance.
    pub(super) fn deliver_stored_message_action_input(&mut self) {
        if self
            .service
            .deliver_pending_runtime_agent_messages(
                super::super::coalesce::async_runtime_current_unix_millis(),
            )
            .is_err()
        {
            eprintln!("mez: native MMP delivery deferred after action storage acceptance");
        }
        self.notify_event_delivery();
    }
}
