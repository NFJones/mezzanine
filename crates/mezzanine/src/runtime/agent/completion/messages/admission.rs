//! Selected original semantic source to exact lower storage ownership.
//!
//! Sender telemetry is sampled only after actor capacity selection. The immutable
//! semantic action and original turn never change; queued retired sources cannot
//! issue work. Actual root operations are bounded trusted callbacks, and positive
//! acceptance is retained before any fallible result/context publication.

use super::*;
use mez_agent::messaging::{MessageRequests, MessageService};

impl RuntimeSessionService {
    #[cfg(test)]
    pub(crate) fn shorten_pressure_deadline_for_tests(&mut self) {
        self.agent.completion_settlements.short_pressure_deadline = true;
    }

    fn pressure_interval(&self) -> std::time::Duration {
        #[cfg(test)]
        if self.agent.completion_settlements.short_pressure_deadline {
            return std::time::Duration::from_millis(100);
        }
        std::time::Duration::from_secs(30)
    }

    /// Exercises actual finite-TTL action acceptance without fabricating a
    /// terminal slot, action owner, context event or canonical proof. The TTL is
    /// frozen in the real lower source and revalidated by the original port.
    #[cfg(test)]
    pub(crate) fn set_native_action_ttl_for_tests(&mut self, ttl_ms: u64) {
        self.agent.native_action_test_ttl_ms = Some(ttl_ms);
    }

    #[cfg(test)]
    pub(crate) fn prepare_stored_message_action(
        &mut self,
        source: &RuntimeMessageActionSource,
        now_ms: u64,
    ) -> Result<RuntimeMessageActionAdmission> {
        self.select_stored_message_action(source, now_ms)?
            .ok_or_else(|| MezError::conflict("message pending admission"))
    }

    /// None retains an unissued original with no lower ticket, request edge,
    /// worker, or provider permit. The actor can continue draining ACKs.
    pub(crate) fn select_stored_message_action(
        &mut self,
        source: &RuntimeMessageActionSource,
        now_ms: u64,
    ) -> Result<Option<RuntimeMessageActionAdmission>> {
        let Some((turn, envelope, scope, expect_reply)) =
            self.select_original_send(source, now_ms)?
        else {
            return Ok(None);
        };
        let dependency = self.source_unblocks_wait(self.message_source(source)?);
        let waiting_for_registration = self.message_service().pending_native_continuity().is_some();
        let lower = if expect_reply {
            match self.prepare_tracked_runtime_message(&turn, envelope, scope, now_ms) {
                Ok(ticket) => MessageAdmission::Tracked(ticket),
                Err(error) if error.is_message_capacity() => {
                    self.defer_after_prepared_capacity(
                        source,
                        dependency,
                        waiting_for_registration,
                    )?;
                    return Ok(None);
                }
                Err(error) => return Err(error),
            }
        } else {
            let sender = envelope.sender.clone();
            let prepared = if dependency {
                self.message_service_mut().prepare_dependency_reply(
                    &sender.agent_id,
                    envelope,
                    scope,
                    now_ms,
                    4096,
                )
            } else {
                self.message_service_mut().prepare_acceptance(
                    &sender.agent_id,
                    envelope,
                    scope,
                    now_ms,
                    4096,
                    None,
                )
            };
            match prepared {
                Ok(ticket) => MessageAdmission::Untracked(ticket),
                Err(error) if error.kind() == mez_agent::messaging::MessageErrorKind::Capacity => {
                    self.defer_after_prepared_capacity(
                        source,
                        dependency,
                        waiting_for_registration,
                    )?;
                    return Ok(None);
                }
                Err(error) => return Err(error.into()),
            }
        };
        let identity = Arc::new(());
        let receipt = self
            .agent
            .completion_settlements
            .messages
            .get_mut(&(source.turn_id.clone(), source.action_id.clone()))
            .ok_or_else(|| MezError::invalid_state("prepared message source disappeared"))?;
        // Only an actual prepared lower reservation clears the pressure waiter;
        // a capacity refusal below keeps its deadline for bounded recovery.
        receipt.dependency = dependency;
        receipt.pressure = None;
        receipt.admission_identity = Some(Arc::clone(&identity));
        receipt.prepared_lower = Some(lower.clone());
        receipt.phase = Phase::Prepared;
        Ok(Some(RuntimeMessageActionAdmission {
            source: source.clone(),
            identity,
            lower,
        }))
    }

    /// A full recipient must not consume accounting work. The idle lane
    /// observes expiration even when new writer grants are unavailable.
    /// Recheck the selection again after a potentially asynchronous grant.
    pub(crate) fn preflight_message_source(
        &mut self,
        source: &RuntimeMessageActionSource,
        now_ms: u64,
    ) -> Result<bool> {
        let refusal = match self.select_original_send(source, now_ms) {
            Ok(Some(_)) => return Ok(true),
            Err(error) if error.is_message_capacity() => MessageError::new(
                mez_agent::messaging::MessageErrorKind::Capacity,
                error.message(),
            ),
            Err(error) => MessageError::invalid_state(error.message()),
            Ok(None) => {
                if let Some(wait) = &self.message_source(source)?.pressure
                    && wait
                        .deadline
                        .is_none_or(|at| at > std::time::Instant::now())
                {
                    return Ok(false);
                }
                let generation = self.message_service().pending_release_generation();
                self.agent
                    .message_pressure_decisions
                    .insert(source.turn_id.clone(), generation);
                MessageError::new(
                    mez_agent::messaging::MessageErrorKind::Capacity,
                    "message capacity unavailable; message not accepted; inspect prior results before choosing a new action",
                )
            }
        };
        self.reject_queued_stored_message_action(source, refusal)?;
        self.project_stored_message_action(source)?;
        Ok(false)
    }

    /// Ordinary sessions use the same original owner but never issue a disk
    /// ticket. Record acceptance before any fallible context or wake step.
    pub(crate) fn resume_volatile_send(
        &mut self,
        source: &RuntimeMessageActionSource,
        now_ms: u64,
        permit: Option<crate::runtime::RuntimeBudgetStoredMessagePermit>,
    ) -> Result<bool> {
        if self.stored_message_actions_enabled() {
            return Err(MezError::invalid_state(
                "volatile admission on a stored ledger",
            ));
        }
        if self.runtime_budget_assembly_enabled()
            && !self
                .stored_message_budget_binding(source, Phase::Queued)
                .is_some_and(|r| {
                    r.budget_offer.as_ref().is_some_and(|offer| {
                        permit
                            .as_ref()
                            .is_some_and(|p| p.allows(offer, &r.budget_claim))
                    })
                })
        {
            return Err(MezError::conflict("message budget permit unavailable"));
        }
        let outcome = match self.select_original_send(source, now_ms) {
            Ok(None) => return Ok(false),
            Ok(Some((turn, envelope, scope, true))) => {
                self.accept_tracked_runtime_message(&turn, envelope, scope, now_ms)
            }
            Ok(Some((_, envelope, scope, false))) => {
                let sender = envelope.sender.agent_id.clone();
                if self.source_unblocks_wait(self.message_source(source)?) {
                    self.message_service_mut()
                        .accept_dependency_reply(&sender, envelope, scope, now_ms)
                } else {
                    self.message_service_mut()
                        .accept_at_with_scope(&sender, envelope, scope, now_ms)
                }
            }
            Err(error) => Err(MessageError::invalid_state(error.message())),
        };
        let accepted = outcome.is_ok();
        self.retain_message_source_outcome(source, outcome)?;
        Ok(accepted)
    }

    fn select_original_send(
        &mut self,
        source: &RuntimeMessageActionSource,
        now_ms: u64,
    ) -> Result<Option<(AgentTurnRecord, Envelope, MessageScope, bool)>> {
        self.ensure_completion_admission_open()?;
        let receipt = self.message_source(source)?;
        if self.agent_turn_is_human_paused(&receipt.turn.turn_id) {
            return Err(MezError::conflict(
                "original message source is human paused",
            ));
        }
        if !self.request_parent_anchor_is_current(&receipt.turn, &receipt.parent_anchor) {
            return Err(MezError::conflict(
                "original message native process incarnation changed",
            ));
        }
        if !self
            .message_service()
            .sender_registration_is_current(&receipt.registration)
        {
            return Err(MezError::conflict(
                "original message sender registration retired",
            ));
        }
        if receipt
            .recipients
            .iter()
            .zip(&receipt.native_recipients)
            .any(|(token, expected)| {
                self.native_send_target(token.agent_id())
                    != expected.as_ref().map(|(id, epoch)| (id.as_str(), epoch))
            })
        {
            return Err(MezError::conflict("original message recipient unavailable"));
        }
        if receipt.phase != Phase::Queued
            || !self
                .agent_turn_ledger()
                .turn(&receipt.turn.turn_id)
                .is_some_and(|turn| {
                    matches!(
                        turn.state,
                        AgentTurnState::Running | AgentTurnState::Blocked
                    ) && (turn.deadline_at_unix_millis == 0
                        || now_ms < turn.deadline_at_unix_millis)
                })
            || self.subagent_descendant_is_fenced(&receipt.turn.agent_id)
            || self
                .agent_shell_store()
                .get(&receipt.turn.pane_id)
                .is_none_or(|shell| {
                    shell.session_id != receipt.turn.conversation_id
                        || shell.native_message_incarnation != receipt.sender_epoch
                })
        {
            return Err(MezError::conflict(
                "original message source retired before acceptance",
            ));
        }
        let turn = receipt.turn.clone();
        let action = receipt.action.clone();
        let (_, execution) = self.completion_original_execution(&turn, &receipt.owner.group)?;
        if execution
            .response
            .action_batch
            .as_ref()
            .and_then(|batch| batch.actions.get(receipt.owner.ordinal))
            != Some(&action)
        {
            return Err(MezError::conflict("original message source action changed"));
        }
        let AgentActionPayload::SendMessage {
            recipient,
            scope,
            content_type,
            payload,
            correlation_id,
            expect_reply,
        } = action.payload
        else {
            return Err(MezError::invalid_args(
                "stored message source is not send_message",
            ));
        };
        let sender = self.runtime_message_sender_identity(&turn)?;
        self.refresh_native_message_bindings()?;
        let envelope = Envelope {
            protocol: "mmp/1",
            id: format!("{}:{}", turn.turn_id, action.id),
            message_type: "send".into(),
            time: format!("runtime:{now_ms}"),
            sender: sender.clone(),
            recipient: runtime_message_recipient(&recipient)?,
            correlation_id: correlation_id.or_else(|| Some(turn.turn_id.clone())),
            ttl_ms: None,
            content_type: runtime_maap_message_content_type(&content_type),
            payload,
            extension_fields: vec![],
        };
        #[cfg(test)]
        let envelope = Envelope {
            ttl_ms: self.agent.native_action_test_ttl_ms,
            ..envelope
        };
        let scope = runtime_message_scope(scope.as_deref())?;
        let receipt = self.message_source(source)?;
        let dependency = self.source_unblocks_wait(receipt);
        let waiting_for_registration = self.message_service().pending_native_continuity().is_some();
        let ready = match self.message_service().pending_admission_ready(
            &envelope,
            scope,
            &receipt.recipients,
            dependency,
        ) {
            Ok(ready) => ready,
            Err(error) if error.kind() == mez_agent::messaging::MessageErrorKind::Capacity => false,
            Err(error) => return Err(error.into()),
        };
        if !ready || waiting_for_registration {
            self.defer_message_admission(source, dependency, waiting_for_registration)?;
            return Ok(None);
        }
        Ok(Some((turn, envelope, scope, expect_reply)))
    }

    /// Retains an unissued original after temporary capacity pressure. The
    /// exact source, turn and recipients stay owned; no acceptance is implied.
    /// Returns typed provably-unaccepted capacity feedback when the bounded
    /// waiter pool itself is full.
    /// A ready preflight cannot issue while another root or budget owner is busy.
    /// Clear its exhausted waiter so the actor sleeps on that owner wake
    /// instead of treating the expired pressure timestamp as an immediate retry.
    pub(crate) fn clear_pressure_waiter_after_ready_preflight(
        &mut self,
        source: &RuntimeMessageActionSource,
    ) -> Result<()> {
        if let Some(receipt) = self
            .agent
            .completion_settlements
            .messages
            .get_mut(&(source.turn_id.clone(), source.action_id.clone()))
            && receipt.phase == Phase::Queued
        {
            receipt.pressure = None;
        }
        Ok(())
    }

    fn defer_after_prepared_capacity(
        &mut self,
        source: &RuntimeMessageActionSource,
        dependency: bool,
        waiting_for_registration: bool,
    ) -> Result<()> {
        let exhausted = {
            let receipt = self.message_source(source)?;
            let wait_exhausted = receipt.pressure.as_ref().is_some_and(|pressure| {
                pressure
                    .deadline
                    .is_none_or(|deadline| deadline <= std::time::Instant::now())
            });
            wait_exhausted
                || (receipt.pressure.is_none()
                    && self.turn_has_spent_pressure_decision(&source.turn_id))
        };
        if exhausted {
            let generation = self.message_service().pending_release_generation();
            self.agent
                .message_pressure_decisions
                .insert(source.turn_id.clone(), generation);
            return Err(MezError::invalid_state(
                "message capacity unavailable; message not accepted",
            )
            .with_message_capacity());
        }
        self.defer_message_admission(source, dependency, waiting_for_registration)
    }

    fn defer_message_admission(
        &mut self,
        source: &RuntimeMessageActionSource,
        dependency: bool,
        waiting_for_registration: bool,
    ) -> Result<()> {
        let (fits, existing_deadline) = {
            let receipt = self.message_source(source)?;
            (
                self.pressure_wait_fits(receipt),
                receipt.pressure.as_ref().and_then(|p| p.deadline),
            )
        };
        if !fits {
            return Err(MezError::invalid_state(
                "pending message admission waiters full; message not accepted",
            )
            .with_message_capacity());
        }
        let now = std::time::Instant::now();
        let generation = self.message_service().pending_release_generation();
        let spent = self.agent.message_pressure_decisions.get(&source.turn_id) == Some(&generation);
        let deadline =
            (!spent).then(|| existing_deadline.unwrap_or_else(|| now + self.pressure_interval()));
        let receipt = self
            .agent
            .completion_settlements
            .messages
            .get_mut(&(source.turn_id.clone(), source.action_id.clone()))
            .ok_or_else(|| MezError::invalid_state("queued message owner disappeared"))?;
        receipt.pressure = Some(PendingAdmission {
            generation,
            waiting_for_registration,
            deadline,
        });
        receipt.dependency = dependency;
        receipt.budget_retry_at = None;
        Ok(())
    }

    /// Checks the exact original source and this preparation allocation.
    fn message_action_admission(
        &self,
        admission: &RuntimeMessageActionAdmission,
    ) -> Result<&MessageCompletionReceipt> {
        let receipt = self.message_source(admission.source())?;
        if !receipt
            .admission_identity
            .as_ref()
            .is_some_and(|identity| Arc::ptr_eq(identity, &admission.identity))
        {
            return Err(MezError::conflict("original message preparation changed"));
        }
        Ok(receipt)
    }

    /// Issues only this exact source/lower pair through the selected idle root.
    /// Failed start remains safely cancellable and never marks actual issuance.
    pub(crate) fn start_stored_message_action(
        &mut self,
        admission: &RuntimeMessageActionAdmission,
        budget: Option<crate::runtime::RuntimeBudgetStoredMessagePermit>,
        start: impl FnOnce(
            &mut MessageService,
            &MessageAcceptanceTicket,
            Option<&MessageRequests>,
        ) -> Result<()>,
    ) -> Result<()> {
        let receipt = self.message_action_admission(admission)?;
        if receipt.phase != Phase::Prepared {
            return Err(MezError::conflict(
                "message source is not prepared for issuance",
            ));
        }
        if self.runtime_budget_assembly_enabled() {
            let source = admission.source();
            if self
                .stored_message_budget_binding(source, Phase::Prepared)
                .is_none()
                || self.budget_activity_operationally_inhibits_turn(&source.turn_id)
                || !self.request_parent_anchor_is_current(&receipt.turn, &receipt.parent_anchor)
                || !self
                    .message_service()
                    .sender_registration_is_current(&receipt.registration)
                || !receipt.budget_offer.as_ref().is_some_and(|offer| {
                    budget
                        .as_ref()
                        .is_some_and(|permit| permit.allows(offer, &receipt.budget_claim))
                })
            {
                return Err(MezError::conflict(
                    "original stored message budget permit unavailable",
                ));
            }
        }
        match &admission.lower {
            MessageAdmission::Tracked(ticket) => self
                .start_prepared_tracked_runtime_message(ticket, |messages, requests, ticket| {
                    start(messages, ticket, Some(requests))
                })?,
            MessageAdmission::Untracked(ticket) => start(self.message_service_mut(), ticket, None)?,
        }
        let source = admission.source();
        let key = (source.turn_id.clone(), source.action_id.clone());
        let reconcile_at = std::time::Instant::now() + self.pressure_interval();
        let receipt = self
            .agent
            .completion_settlements
            .messages
            .get_mut(&key)
            .ok_or_else(|| MezError::invalid_state("issued message source disappeared"))?;
        receipt.phase = Phase::Issued;
        receipt.reconcile_at = Some(reconcile_at);
        receipt.budget_offer = None;
        let attempt = receipt.owner.attempt.clone();
        self.record_completion_issued_attempt(&source.turn_id, &source.action_id, &attempt)
    }

    /// Cancels only a never-issued exact lower pair. It does not remove the
    /// authorized source, permitting capacity re-selection without reapproval.
    pub(crate) fn cancel_stored_message_preparation(
        &mut self,
        admission: &RuntimeMessageActionAdmission,
    ) -> Result<()> {
        if self.message_action_admission(admission)?.phase != Phase::Prepared {
            return Err(MezError::conflict(
                "issued message source cannot be cancelled",
            ));
        }
        match &admission.lower {
            MessageAdmission::Tracked(ticket) => {
                self.cancel_prepared_tracked_runtime_message(ticket)?
            }
            MessageAdmission::Untracked(ticket) => {
                self.message_service_mut().cancel_acceptance(ticket)?
            }
        }
        let source = admission.source();
        let receipt = self
            .agent
            .completion_settlements
            .messages
            .get_mut(&(source.turn_id.clone(), source.action_id.clone()))
            .ok_or_else(|| MezError::invalid_state("cancelled message source disappeared"))?;
        receipt.phase = Phase::Queued;
        receipt.admission_identity = None;
        receipt.prepared_lower = None;
        Ok(())
    }

    /// Owns real positive acceptance before any result projection. Re-observation
    /// returns that same historical fact without repeating root publication.
    pub(crate) fn adopt_stored_message_action(
        &mut self,
        admission: &RuntimeMessageActionAdmission,
        adopt: impl FnOnce(&mut MessageService, Option<&mut MessageRequests>) -> Result<Delivery>,
    ) -> Result<Delivery> {
        let source = admission.source();
        let receipt = self.message_action_admission(admission)?;
        if let Some(Ok(delivery)) = &receipt.outcome {
            return Ok(delivery.clone());
        }
        if receipt.phase != Phase::Issued {
            return Err(MezError::conflict("message source has no issued original"));
        }
        let delivery = match &admission.lower {
            MessageAdmission::Tracked(ticket) => self
                .adopt_prepared_tracked_runtime_message(ticket, |messages, requests| {
                    adopt(messages, Some(requests))
                })?,
            MessageAdmission::Untracked(_) => adopt(self.message_service_mut(), None)?,
        };
        self.retain_message_source_outcome(source, Ok(delivery.clone()))?;
        Ok(delivery)
    }

    /// Releases only actual root-qualified noncommit and its exact lower pair,
    /// then records a rejected original result or reparks an unaccepted choice.
    /// False means the source remains queued and has no result to project.
    pub(crate) fn refuse_stored_message_action(
        &mut self,
        admission: &RuntimeMessageActionAdmission,
        release: impl FnOnce(&mut MessageService, Option<&mut MessageRequests>) -> Result<()>,
    ) -> Result<bool> {
        if self.message_action_admission(admission)?.phase != Phase::Issued {
            return Err(MezError::conflict("message refusal has no issued original"));
        }
        match &admission.lower {
            MessageAdmission::Tracked(ticket) => self
                .release_rejected_tracked_runtime_message(ticket, |messages, requests| {
                    release(messages, Some(requests))
                })?,
            MessageAdmission::Untracked(_) => release(self.message_service_mut(), None)?,
        }
        let source = admission.source();
        let error = if self.message_source(source)?.quota_recovery {
            let generation = self.message_service().pending_release_generation();
            if self.agent.message_pressure_decisions.get(&source.turn_id) == Some(&generation)
                && !self.agent.completion_settlements.message_storage_stopping
                && !self.message_restore_pending()
                && self.pressure_wait_fits(self.message_source(source)?)
                && !self.pressure_binding_changed(self.message_source(source)?)
                && self.completion_settlement_binding_current(&source.turn_id)
            {
                // The paired lower owners have been released by exact absence
                // proof. Keep the original semantic offer and attempt, but no
                // grant or preparation from the prior physical reservation.
                let receipt = self
                    .agent
                    .completion_settlements
                    .messages
                    .get_mut(&(source.turn_id.clone(), source.action_id.clone()))
                    .ok_or_else(|| MezError::invalid_state("quota source disappeared"))?;
                receipt.phase = Phase::Queued;
                receipt.pressure = Some(PendingAdmission {
                    generation,
                    waiting_for_registration: false,
                    deadline: None,
                });
                receipt.admission_identity = None;
                receipt.prepared_lower = None;
                receipt.budget_offer = Some(Arc::new(()));
                receipt.budget_claim = RuntimeBudgetEffectClaim::new();
                receipt.budget_retry_at = None;
                receipt.reconcile_at = None;
                receipt.quota_recovery = false;
                return Ok(false);
            }
            self.agent
                .message_pressure_decisions
                .insert(source.turn_id.clone(), generation);
            MessageError::new(
                mez_agent::messaging::MessageErrorKind::Capacity,
                "message storage capacity unavailable; original message not accepted",
            )
        } else {
            MessageError::invalid_state("message storage original did not commit")
        };
        self.retain_message_source_outcome(source, Err(error))?;
        Ok(true)
    }

    /// Retains a deterministic pre-issuance refusal without reserving a sequence.
    pub(crate) fn reject_queued_stored_message_action(
        &mut self,
        source: &RuntimeMessageActionSource,
        error: MessageError,
    ) -> Result<()> {
        if self.message_source(source)?.phase != Phase::Queued {
            return Err(MezError::conflict(
                "issued message source is not unaccepted",
            ));
        }
        self.retain_message_source_outcome(source, Err(error))
    }

    /// Installs original outcome in the same private source before later errors.
    fn retain_message_source_outcome(
        &mut self,
        source: &RuntimeMessageActionSource,
        outcome: std::result::Result<Delivery, MessageError>,
    ) -> Result<()> {
        self.message_source(source)?;
        let key = (source.turn_id.clone(), source.action_id.clone());
        let receipt = self
            .agent
            .completion_settlements
            .messages
            .get_mut(&key)
            .ok_or_else(|| MezError::invalid_state("message outcome source unavailable"))?;
        if outcome.is_ok() {
            self.agent.completion_settlements.message_rotation.accepted(
                receipt.dependency,
                receipt.recipients.first().map(|r| r.agent_id().clone()),
            );
        }
        receipt.outcome = Some(outcome);
        receipt.prepared_lower = None;
        receipt.budget_offer = None;
        receipt.phase = Phase::Outcome;
        if let Some(group) = self
            .agent
            .completion_settlements
            .groups
            .get_mut(&source.turn_id)
        {
            group
                .observed
                .insert((source.action_id.clone(), receipt.owner.attempt.clone()));
            group.source_changed();
        }
        Ok(())
    }
}

impl RuntimeSessionService {
    /// Recovery mode is sticky at the root. Do not turn ambiguous storage errors
    /// into a capacity result, or repeatedly grant a turn the same decision.
    pub(crate) fn reconcile_stored_send(
        &mut self,
        admission: &RuntimeMessageActionAdmission,
        quota: bool,
    ) -> bool {
        let Ok(receipt) = self.message_action_admission(admission) else {
            return false;
        };
        if receipt.phase != Phase::Issued
            || receipt
                .reconcile_at
                .is_none_or(|at| at > std::time::Instant::now())
        {
            return false;
        }
        let source = admission.source();
        if quota
            && let Some(receipt) = self
                .agent
                .completion_settlements
                .messages
                .get_mut(&(source.turn_id.clone(), source.action_id.clone()))
        {
            receipt.quota_recovery = true;
        }
        true
    }

    /// Validates original issued source/native metadata before bounded root retry.
    /// Retired senders remain valid historical owners of already-issued work.
    /// Preserve qualified storage capacity before a forced shutdown recovery
    /// that may not wait for the ordinary reconciliation deadline.
    pub(crate) fn note_stored_message_quota_recovery(
        &mut self,
        admission: &RuntimeMessageActionAdmission,
        quota: bool,
    ) -> Result<()> {
        if self.message_action_admission(admission)?.phase != Phase::Issued {
            return Err(MezError::conflict("message retry has no issued original"));
        }
        if quota {
            let source = admission.source();
            if let Some(receipt) = self
                .agent
                .completion_settlements
                .messages
                .get_mut(&(source.turn_id.clone(), source.action_id.clone()))
            {
                receipt.quota_recovery = true;
            }
        }
        Ok(())
    }

    pub(crate) fn retry_stored_message_action(
        &mut self,
        admission: &RuntimeMessageActionAdmission,
        retry: impl FnOnce(&mut MessageService) -> Result<bool>,
    ) -> Result<bool> {
        if self.message_action_admission(admission)?.phase != Phase::Issued {
            return Err(MezError::conflict("message retry has no issued original"));
        }
        if let MessageAdmission::Tracked(ticket) = &admission.lower {
            self.validate_prepared_tracked_runtime_message(ticket)?;
        }
        retry(self.message_service_mut())
    }
}
