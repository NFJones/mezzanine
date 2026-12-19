//! Original authorized native message actions across storage capacity and I/O.
//!
//! Semantic sources belong to existing completion groups before lower admission.
//! They retain the original permission/approval disposition and exact action, not
//! a stale sender envelope. Selected admission refreshes telemetry only while the
//! original turn still owns its conversation. Opaque allocation identity fences
//! stale callbacks; original failed backing receives late committed results.
//! No source or capability is serialized, and this is not a restart permission.

use super::*;
use crate::runtime::{RuntimeBudgetEffectClaim, RuntimePreparedTrackedMessage};
use mez_agent::messaging::{Delivery, MessageAcceptanceTicket, MessageError, MessageScope};
use std::sync::Arc;

mod admission;
pub(super) mod bridge;
mod continuation;
mod pressure;
pub(super) use pressure::AdmissionRotation;
mod projection;

/// Same-runtime source identity; tuple labels alone never authorize completion.
#[derive(Clone)]
pub(crate) struct RuntimeMessageActionSource {
    identity: Arc<()>,
    turn_id: String,
    action_id: String,
}
impl fmt::Debug for RuntimeMessageActionSource {
    /// Reveals only public attribution, never semantic payload or permissions.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RuntimeMessageActionSource")
            .field("turn_id", &self.turn_id)
            .field("action_id", &self.action_id)
            .finish_non_exhaustive()
    }
}

/// Exact lower owner selected for the original action, without another payload.
pub(crate) struct RuntimeMessageActionAdmission {
    /// Exact original semantic owner.
    source: RuntimeMessageActionSource,
    /// This preparation allocation, distinct from cancelled earlier selections.
    identity: Arc<()>,
    lower: MessageAdmission,
}
/// Private lower variant cannot be rebound to another public source/ticket pair.
#[derive(Clone)]
enum MessageAdmission {
    Tracked(RuntimePreparedTrackedMessage),
    Untracked(MessageAcceptanceTicket),
}
impl RuntimeMessageActionAdmission {
    /// Original source allocation independent of the lower admission variant.
    pub(crate) fn source(&self) -> &RuntimeMessageActionSource {
        &self.source
    }
}

/// Source stages advance only through actual original acceptance and projection.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Phase {
    /// Authorized semantics only; no lower reservation exists.
    Queued,
    /// Exact never-issued lower owner remains cancellable.
    Prepared,
    Issued,
    Outcome,
    Canonical,
    Context,
    Published,
}

/// Canonical permission remains in original backing; this records its disposition.
#[derive(Clone, PartialEq, Eq)]
enum Authorization {
    Policy,
    Approval(String),
}

/// Additional source text is bounded separately from the charged lower ledger.
const MAX_SOURCES: usize = 128;
const MAX_DEFERRED_PAYLOAD_BYTES: usize = 4 * 1024 * 1024;
const MAX_DEFERRED_METADATA_BYTES: usize = 1024 * 1024;
const RESERVED_POSITIONS: usize = 2;
const RESERVED_PAYLOAD_BYTES: usize = RESERVED_POSITIONS * 16 * 1024;
const RESERVED_METADATA_BYTES: usize = RESERVED_POSITIONS * 4 * 1024;
/// At most this many queued candidates are exposed to one actor admission sweep.
const MAX_ADMISSION_CANDIDATES: usize = 16;

/// One original action under its existing bounded completion-group lifetime.
pub(super) struct MessageCompletionReceipt {
    source: RuntimeMessageActionSource,
    // Admission order only; never part of the source or its completion identity.
    sequence: u64,
    original_order: u64,
    payload_bytes: usize,
    dependency: bool,
    group_identity: Arc<()>,
    pub(super) owner: ExternalCompletionOwner,
    turn: AgentTurnRecord,
    registration: mez_agent::messaging::MessageSenderRegistration,
    parent_anchor: crate::runtime::agent::request_waits::ParentAnchor,
    action: AgentAction,
    result_index: usize,
    authorization: Authorization,
    /// Only this queued receipt holds the strong reference; source descriptors do not.
    budget_offer: Option<Arc<()>>,
    budget_claim: RuntimeBudgetEffectClaim,
    budget_retry_at: Option<std::time::Instant>,
    /// Opaque, same-runtime selection. Equal public IDs cannot replace it.
    recipients: Vec<mez_agent::messaging::MessageSenderRegistration>,
    native_recipients: Vec<Option<(String, mez_agent::messaging::MessageNativeIncarnation)>>,
    sender_epoch: mez_agent::messaging::MessageNativeIncarnation,
    pressure: Option<PendingAdmission>,
    /// Time to switch from retrying this original to exact reconciliation.
    reconcile_at: Option<std::time::Instant>,
    quota_recovery: bool,
    /// Exact preparation revision remains as inert duplicate provenance.
    admission_identity: Option<Arc<()>>,
    /// Payload-free lower cancellation ownership until an outcome transfers.
    prepared_lower: Option<MessageAdmission>,
    text_bytes: usize,
    phase: Phase,
    outcome: Option<std::result::Result<Delivery, MessageError>>,
    result: Option<ActionResult>,
    failure: Option<MezError>,
}
struct PendingAdmission {
    generation: u64,
    // Registration can clear without a recipient ACK or a new pressure epoch.
    waiting_for_registration: bool,
    // No further timer after this turn already chose how to recover.
    deadline: Option<std::time::Instant>,
}

impl fmt::Debug for MessageCompletionReceipt {
    /// Generic diagnostics reveal ownership and stages without source text.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MessageCompletionReceipt")
            .field("source", &self.source)
            .field("phase", &self.phase)
            .field("failed", &self.failure.is_some())
            .finish()
    }
}

impl RuntimeSessionService {
    pub(crate) fn enable_message_pressure_admission(&mut self) {
        self.agent.completion_settlements.message_pressure_enabled = true;
        self.message_service_mut().enable_dependency_reserve();
    }

    pub(in crate::runtime::agent) fn is_dependency_send(
        &self,
        turn: &AgentTurnRecord,
        action: &AgentAction,
        sender: &AgentId,
    ) -> bool {
        let AgentActionPayload::SendMessage {
            recipient,
            correlation_id,
            payload,
            expect_reply: false,
            ..
        } = &action.payload
        else {
            return false;
        };
        let Ok(mez_agent::messaging::Recipient::Agent(target)) =
            runtime_message_recipient(recipient)
        else {
            return false;
        };
        payload.len() <= 16 * 1024
            && sender.as_str() == turn.agent_id
            && (correlation_id
                .as_deref()
                .is_some_and(|id| self.unblocks_message_wait(sender, &target, id))
                || self.unblocks_joined_question(turn, target.as_str()))
    }

    fn source_unblocks_wait(&self, r: &MessageCompletionReceipt) -> bool {
        self.is_dependency_send(&r.turn, &r.action, r.registration.agent_id())
    }

    /// A turn that already spent its pressure decision in this release
    /// generation may make one bounded recovery choice using reserved headroom.
    fn turn_has_spent_pressure_decision(&self, turn_id: &str) -> bool {
        self.agent.message_pressure_decisions.get(turn_id)
            == Some(&self.message_service().pending_release_generation())
    }

    #[cfg(test)]
    pub(crate) fn current_pressure_decision_spent_for_tests(&self, turn_id: &str) -> bool {
        self.turn_has_spent_pressure_decision(turn_id)
    }

    pub(in crate::runtime) fn message_pressure_enabled(&self) -> bool {
        self.agent.completion_settlements.message_pressure_enabled
    }

    fn native_send_target(
        &self,
        id: &AgentId,
    ) -> Option<(&str, &mez_agent::messaging::MessageNativeIncarnation)> {
        let pane = id.as_str().strip_prefix("agent-")?;
        self.agent_shell_store()
            .get(pane)
            .map(|s| (s.session_id.as_str(), &s.native_message_incarnation))
    }

    /// Enables source deferral only for an internally registered actor root.
    pub(crate) fn enable_stored_message_actions(&mut self) -> Result<()> {
        if self.has_pending_stored_message_actions() {
            return Err(MezError::conflict(
                "original message source owner is still pending",
            ));
        }
        self.agent.completion_settlements.message_storage_enabled = true;
        self.agent.completion_settlements.message_storage_stopping = false;
        Ok(())
    }
    /// Reports whether stored source routing is enabled for this session.
    pub(in crate::runtime::agent) fn stored_message_actions_enabled(&self) -> bool {
        self.agent.completion_settlements.message_storage_enabled
    }
    /// Looks up only the actual source allocation, not matching public IDs.
    fn message_source(
        &self,
        source: &RuntimeMessageActionSource,
    ) -> Result<&MessageCompletionReceipt> {
        self.agent
            .completion_settlements
            .messages
            .get(&(source.turn_id.clone(), source.action_id.clone()))
            .filter(|r| {
                Arc::ptr_eq(&r.source.identity, &source.identity)
                    && self
                        .agent
                        .completion_settlements
                        .groups
                        .get(&r.owner.turn_id)
                        .is_some_and(|group| Arc::ptr_eq(&group.identity, &r.group_identity))
            })
            .map(Box::as_ref)
            .ok_or_else(|| MezError::conflict("original message source unavailable"))
    }
    /// Captures a previously authorized action before any storage-capacity wait.
    /// Approval callers have already validated the original approval digest; this
    /// entry additionally checks its exact retained turn/action reference. Capacity
    /// errors issue no lower reservation and never consume a replacement source.
    pub(in crate::runtime::agent) fn queue_stored_message_action(
        &mut self,
        turn: &AgentTurnRecord,
        result_index: usize,
        action: &AgentAction,
        approval_id: Option<&str>,
    ) -> Result<ActionResult> {
        self.ensure_completion_admission_open()?;
        if self.agent.completion_settlements.message_storage_stopping
            || self.message_restore_pending()
        {
            return Err(MezError::conflict("message source storage is stopping"));
        }
        let execution = self
            .agent_turn_executions()
            .get(&turn.turn_id)
            .ok_or_else(|| MezError::invalid_state("message source execution unavailable"))?;
        let group_id =
            super::super::provider_execution::provider_log_execution_group_id(execution)?;
        let ordinal = execution
            .response
            .action_batch
            .as_ref()
            .and_then(|batch| {
                batch
                    .actions
                    .iter()
                    .position(|candidate| candidate == action)
            })
            .ok_or_else(|| MezError::conflict("message source action changed"))?;
        let slot = execution
            .action_results
            .get(result_index)
            .filter(|slot| {
                slot.action_id == action.id
                    && slot.turn_id == turn.turn_id
                    && slot.agent_id == turn.agent_id
                    && slot.action_type == "send_message"
            })
            .ok_or_else(|| MezError::conflict("message source result slot changed"))?;
        let authorization = if let Some(id) = approval_id {
            if slot.status != ActionStatus::Blocked
                || !self
                    .agent
                    .blocked_agent_approval_refs
                    .get(id)
                    .is_some_and(|owner| {
                        owner.turn_id == turn.turn_id && owner.action_id == action.id
                    })
            {
                return Err(MezError::forbidden("message source approval owner changed"));
            }
            Authorization::Approval(id.to_owned())
        } else {
            if slot.status != ActionStatus::Running {
                return Err(MezError::forbidden(
                    "message source is not policy authorized",
                ));
            }
            Authorization::Policy
        };
        let mut running = ActionResult::running(
            turn,
            action,
            vec!["message waiting for delivery storage".into()],
            Some(serde_json::json!({"delivery_status":"pending","accepted":false}).to_string()),
        );
        running.permission_evaluation = slot.permission_evaluation.clone();
        let key = (turn.turn_id.clone(), action.id.clone());
        if let Some(existing) = self.agent.completion_settlements.messages.get(&key) {
            if existing.action != *action
                || existing.owner.group != group_id
                || existing.authorization != authorization
            {
                return Err(MezError::conflict(
                    "message source original authorization changed",
                ));
            }
            return Ok(running);
        }
        let AgentActionPayload::SendMessage {
            recipient,
            scope,
            content_type,
            payload,
            correlation_id,
            ..
        } = &action.payload
        else {
            return Err(MezError::invalid_args(
                "message source requires send_message",
            ));
        };
        let text_bytes = [
            recipient.len(),
            scope.as_ref().map_or(0, String::len),
            content_type.len(),
            payload.len(),
            correlation_id.as_ref().map_or(0, String::len),
            action.id.len(),
            turn.turn_id.len(),
            turn.agent_id.len(),
            turn.pane_id.len(),
            turn.conversation_id.len(),
            turn.policy_profile.len(),
            turn.model_profile.len(),
            turn.parent_turn_id.as_ref().map_or(0, String::len),
            turn.cooperation_mode.as_ref().map_or(0, String::len),
            approval_id.map_or(0, str::len),
            1024,
        ]
        .into_iter()
        .try_fold(0usize, usize::checked_add)
        .ok_or_else(|| MezError::conflict("message source text budget overflow"))?;
        let sender_id = AgentId::opaque(turn.agent_id.clone())
            .ok_or_else(|| MezError::invalid_state("message source sender ID invalid"))?;
        self.runtime_message_sender_identity(turn)?;
        self.refresh_native_message_bindings()?;
        let recipients = self.message_service().admission_recipients(
            &sender_id,
            &runtime_message_recipient(recipient)?,
            runtime_message_scope(scope.as_deref())?,
        )?;
        let text_bytes = recipients.iter().fold(text_bytes, |n, r| {
            n.saturating_add(192)
                .saturating_add(r.agent_id().as_str().len())
        });
        let text_bytes = recipients
            .iter()
            .filter_map(|r| self.native_send_target(r.agent_id()))
            .fold(text_bytes, |n, (session, _)| {
                n.saturating_add(session.len())
            });
        let dependency = self.is_dependency_send(turn, action, &sender_id);
        let reserved_headroom = dependency || self.turn_has_spent_pressure_decision(&turn.turn_id);
        if !self.message_source_capacity_available(payload.len(), text_bytes, reserved_headroom) {
            let code = "capacity";
            let mut failed = ActionResult::failed(
                turn,
                action,
                ActionStatus::Failed,
                code,
                "message source capacity unavailable",
            )?;
            failed.structured_content_json=Some(serde_json::json!({"recipient":recipient,
                "scope":scope.as_deref().unwrap_or("project"),"message_id":null,"delivery_status":"rejected",
                "accepted":false,"delivery_applied":false,"protocol_error":{"code":code,"message":"message source capacity unavailable"}}).to_string());
            return Ok(failed);
        }
        let native_recipients = recipients
            .iter()
            .map(|r| {
                self.native_send_target(r.agent_id())
                    .map(|(session, epoch)| (session.to_owned(), epoch.clone()))
            })
            .collect();
        let sender_epoch = self
            .agent_shell_store()
            .get(&turn.pane_id)
            .filter(|s| s.session_id == turn.conversation_id)
            .ok_or_else(|| MezError::conflict("message sender conversation unavailable"))?
            .native_message_incarnation
            .clone();
        if sender_id.as_str() == format!("agent-{}", turn.pane_id) {
            // Complete the trusted native pane binding before freezing its
            // registration revision. Ordinary objective publication uses the
            // same reconciliation and must not enrich authority underneath an
            // already-authorized source waiting for storage capacity.
            self.ensure_runtime_message_identity(
                &turn.agent_id,
                None,
                "agent",
                &["agent-harness"],
                current_unix_millis(),
            )?;
        } else if self
            .message_service()
            .capture_sender_registration(&sender_id)
            .is_none()
        {
            // Establish the first native registration before deferral. Existing
            // registrations keep their captured authority; only telemetry is
            // refreshed later at actual selected admission.
            self.runtime_message_sender_identity(turn)?;
        }
        let registration = self
            .message_service()
            .capture_sender_registration(&sender_id)
            .ok_or_else(|| MezError::conflict("message source sender registration unavailable"))?;
        self.reserve_completion_group(&turn.turn_id, &group_id)?;
        let sequence = self.agent.completion_settlements.next_message_source;
        self.agent.completion_settlements.next_message_source = sequence
            .checked_add(1)
            .ok_or_else(|| MezError::conflict("message source generation exhausted"))?;
        let group_identity = Arc::clone(
            &self
                .agent
                .completion_settlements
                .groups
                .get(&turn.turn_id)
                .ok_or_else(|| {
                    MezError::invalid_state("message source original group unavailable")
                })?
                .identity,
        );
        let source = RuntimeMessageActionSource {
            identity: Arc::new(()),
            turn_id: turn.turn_id.clone(),
            action_id: action.id.clone(),
        };
        let owner = ExternalCompletionOwner {
            turn_id: turn.turn_id.clone(),
            agent_id: turn.agent_id.clone(),
            pane_id: turn.pane_id.clone(),
            conversation_id: turn.conversation_id.clone(),
            group: group_id,
            action_id: action.id.clone(),
            action_type: "send_message".into(),
            ordinal,
            attempt: format!("message-source:{}", action.id),
        };
        let parent_anchor = self.capture_request_parent_anchor(turn);
        self.agent.completion_settlements.messages.insert(
            key,
            Box::new(MessageCompletionReceipt {
                source,
                sequence,
                original_order: sequence,
                payload_bytes: payload.len(),
                dependency,
                group_identity,
                owner,
                turn: turn.clone(),
                registration,
                parent_anchor,
                action: action.clone(),
                result_index,
                authorization,
                budget_offer: Some(Arc::new(())),
                budget_claim: RuntimeBudgetEffectClaim::new(),
                budget_retry_at: None,
                recipients,
                native_recipients,
                sender_epoch,
                pressure: None,
                reconcile_at: None,
                quota_recovery: false,
                admission_identity: None,
                prepared_lower: None,
                text_bytes,
                phase: Phase::Queued,
                outcome: None,
                result: None,
                failure: None,
            }),
        );
        Ok(running)
    }

    /// Captures only an actor-selected queued original. No lower reservation
    /// or storage capacity is taken by the accounting reader.
    pub(in crate::runtime::agent) fn stored_message_budget_candidate(
        &self,
        source: &RuntimeMessageActionSource,
    ) -> Option<(&str, &str, std::sync::Weak<()>, &RuntimeBudgetEffectClaim)> {
        let receipt = self.stored_message_budget_binding(source, Phase::Queued)?;
        Some((
            &receipt.source.turn_id,
            &receipt.source.action_id,
            Arc::downgrade(receipt.budget_offer.as_ref()?),
            &receipt.budget_claim,
        ))
    }

    fn stored_message_budget_binding(
        &self,
        source: &RuntimeMessageActionSource,
        phase: Phase,
    ) -> Option<&MessageCompletionReceipt> {
        let receipt = self.message_source(source).ok()?;
        if self.agent.completion_settlements.message_storage_stopping
            || self.message_restore_pending()
            || receipt.phase != phase
            || self.agent_provider_failure_is_refused(&source.turn_id)
            || self.agent_turn_is_human_paused(&source.turn_id)
            || self
                .agent
                .pending_agent_provider_persistence
                .contains(&source.turn_id)
            || self.subagent_descendant_is_fenced(&receipt.turn.agent_id)
            || self
                .agent_shell_store()
                .get(&receipt.turn.pane_id)
                .is_none_or(|shell| shell.session_id != receipt.turn.conversation_id)
            || !self
                .agent_turn_ledger()
                .turn(&source.turn_id)
                .is_some_and(|turn| {
                    matches!(
                        turn.state,
                        AgentTurnState::Running | AgentTurnState::Blocked
                    ) && turn.agent_id == receipt.turn.agent_id
                        && turn.pane_id == receipt.turn.pane_id
                        && turn.conversation_id == receipt.turn.conversation_id
                        && (turn.deadline_at_unix_millis == 0
                            || crate::runtime::current_unix_millis() < turn.deadline_at_unix_millis)
                })
        {
            return None;
        }
        Some(receipt)
    }

    /// Back off only the original unissued source. Other queued sources can
    /// still be selected and the root remains available for unrelated work.
    pub(crate) fn defer_stored_message_budget_claim(
        &mut self,
        source: &RuntimeMessageActionSource,
    ) {
        self.defer_stored_message_budget_claim_at(source, std::time::Instant::now());
    }

    /// Exercise the real admission order with elapsed retry deadlines, without
    /// asserting that queue selection is evidence of a storage write.
    #[cfg(test)]
    pub(crate) fn stored_send_retry_cycle_for_tests(
        &mut self,
        now: std::time::Instant,
    ) -> Option<String> {
        let source = self
            .pending_stored_message_actions_at(now)
            .into_iter()
            .next()?;
        self.defer_stored_message_budget_claim_at(&source, now);
        Some(source.action_id)
    }

    fn defer_stored_message_budget_claim_at(
        &mut self,
        source: &RuntimeMessageActionSource,
        now: std::time::Instant,
    ) {
        if self.agent_turn_is_human_paused(&source.turn_id)
            || !self
                .message_source(source)
                .is_ok_and(|receipt| receipt.phase == Phase::Queued)
        {
            return;
        }
        let state = &mut self.agent.completion_settlements;
        if let Some(receipt) = state
            .messages
            .get_mut(&(source.turn_id.clone(), source.action_id.clone()))
        {
            // A fresh source keeps FIFO priority; each deferred attempt rejoins
            // behind currently queued native and bridge sources. Backoff alone
            // cannot ensure fairness when earlier accounting reads are slow.
            state.message_rotation.yield_destination(
                receipt.dependency,
                receipt.recipients.first().map(|r| r.agent_id().clone()),
            );
            receipt.sequence = state.next_message_source;
            state.next_message_source = state.next_message_source.saturating_add(1);
            receipt.budget_retry_at = Some(now + std::time::Duration::from_secs(1));
        }
    }

    fn stored_message_dispatch_candidate(&self, receipt: &MessageCompletionReceipt) -> bool {
        receipt.phase == Phase::Queued
            && !self.blocked_by_original_send(receipt)
            && !self.agent_turn_is_human_paused(&receipt.owner.turn_id)
            && !self
                .agent
                .pending_agent_provider_persistence
                .contains(&receipt.owner.turn_id)
    }

    pub(crate) fn stored_message_budget_retry_at(&self) -> Option<std::time::Instant> {
        self.agent
            .completion_settlements
            .messages
            .values()
            .filter(|receipt| self.stored_message_dispatch_candidate(receipt))
            .filter_map(|receipt| receipt.budget_retry_at)
            .min()
    }

    /// Lists only original queued sources; actor capacity selection precedes preparation.
    pub(crate) fn pending_stored_message_actions(&self) -> Vec<RuntimeMessageActionSource> {
        self.pending_stored_message_actions_at(std::time::Instant::now())
    }

    fn pending_stored_message_actions_at(
        &self,
        now: std::time::Instant,
    ) -> Vec<RuntimeMessageActionSource> {
        let mut sources = self
            .agent
            .completion_settlements
            .messages
            .values()
            .filter(|r| {
                self.stored_message_dispatch_candidate(r)
                    && r.budget_retry_at.is_none_or(|at| at <= now)
                    && r.pressure.as_ref().is_none_or(|p| {
                        p.generation != self.message_service().pending_release_generation()
                            || (p.waiting_for_registration
                                && self.message_service().pending_native_continuity().is_none())
                            || p.deadline.is_some_and(|at| at <= now)
                            || r.dependency != self.source_unblocks_wait(r)
                            || self.pressure_binding_changed(r)
                    })
            })
            .map(Box::as_ref)
            .collect::<Vec<_>>();
        sources.sort_by_key(|r| r.sequence);
        let state = &self.agent.completion_settlements;
        // A bridge partitions FIFO order. Only rotate among eligible actions
        // on the same side, never across an older bridge or native source.
        let before = state
            .bridge_source
            .as_ref()
            .map_or(sources.len(), |bridge| {
                sources.partition_point(|r| r.sequence < bridge.sequence)
            });
        state
            .message_rotation
            .select(&mut sources[..before], |r| self.source_unblocks_wait(r));
        sources.truncate(MAX_ADMISSION_CANDIDATES);
        sources.into_iter().map(|r| r.source.clone()).collect()
    }

    /// Observes an already retained actual root outcome, never publication success.
    /// The runtime source remains its owner across required projection failure.
    pub(crate) fn stored_message_action_outcome_is_owned(
        &self,
        source: &RuntimeMessageActionSource,
    ) -> bool {
        self.message_source(source)
            .is_ok_and(|r| r.outcome.is_some())
    }

    /// Refuses snapshot replacement while original semantic/result custody remains.
    pub(crate) fn has_pending_stored_message_actions(&self) -> bool {
        self.has_pending_stored_bridge_message()
            || !self
                .agent
                .completion_settlements
                .message_continuations
                .is_empty()
            || self
                .agent
                .completion_settlements
                .messages
                .values()
                .any(|r| r.phase != Phase::Published || r.failure.is_some())
    }

    /// Cancels only unissued semantic sources before forced retirement or shutdown.
    /// Issued originals keep their actual lower/root and late result ownership.
    pub(in crate::runtime) fn cancel_queued_stored_message_actions(
        &mut self,
        turn_id: Option<&str>,
    ) -> Result<()> {
        self.agent
            .completion_settlements
            .message_continuations
            .retain(|id, _| turn_id.is_some_and(|owner| owner != id));
        let sources = self
            .agent
            .completion_settlements
            .messages
            .values()
            .filter(|r| {
                matches!(r.phase, Phase::Queued | Phase::Prepared)
                    && turn_id.is_none_or(|id| r.owner.turn_id == id)
            })
            .map(|r| r.source.clone())
            .collect::<Vec<_>>();
        for source in sources {
            let receipt = self.message_source(&source)?;
            if receipt.phase == Phase::Prepared {
                let admission = RuntimeMessageActionAdmission {
                    source: source.clone(),
                    identity: Arc::clone(receipt.admission_identity.as_ref().ok_or_else(|| {
                        MezError::invalid_state("prepared message identity unavailable")
                    })?),
                    lower: receipt.prepared_lower.clone().ok_or_else(|| {
                        MezError::invalid_state("prepared message cancellation owner unavailable")
                    })?,
                };
                self.cancel_stored_message_preparation(&admission)?;
            }
            self.reject_queued_stored_message_action(
                &source,
                MessageError::invalid_state("original message cancelled before acceptance"),
            )?;
            self.project_stored_message_action(&source)?;
        }
        Ok(())
    }

    /// Stops new source admission and settles only never-issued originals.
    pub(crate) fn stop_stored_message_actions(&mut self) -> Result<()> {
        self.agent.completion_settlements.message_storage_stopping = true;
        // A bridge here owns semantics only, never a lower write or acceptance.
        if self
            .agent
            .completion_settlements
            .bridge_source
            .take()
            .is_some()
        {
            eprintln!("mez: runtime bridge cancelled before acceptance during shutdown");
        }
        self.cancel_queued_stored_message_actions(None)
    }

    /// Native actions and the one optional bridge share a finite source pool.
    pub(in crate::runtime::agent) fn message_source_capacity_available(
        &self,
        payload_bytes: usize,
        text_bytes: usize,
        reserved_headroom: bool,
    ) -> bool {
        let state = &self.agent.completion_settlements;
        let bridge = state.bridge_source.as_ref();
        let used_count = state.messages.len() + usize::from(bridge.is_some());
        let used_payload = state.messages.values().map(|r| r.payload_bytes).fold(
            bridge.map_or(0, |source| source.payload_bytes),
            usize::saturating_add,
        );
        let used_metadata = state
            .messages
            .values()
            .map(|r| r.text_bytes.saturating_sub(r.payload_bytes))
            .fold(
                bridge.map_or(0, |source| {
                    source.text_bytes.saturating_sub(source.payload_bytes)
                }),
                usize::saturating_add,
            );
        // Reserve the same two positions before staging: a reply must be
        // able to reach pressure admission even behind paused bulk work.
        let reserved = if reserved_headroom {
            0
        } else {
            RESERVED_POSITIONS
        };
        let reserved_payload = if reserved_headroom {
            0
        } else {
            RESERVED_PAYLOAD_BYTES
        };
        let reserved_metadata = if reserved_headroom {
            0
        } else {
            RESERVED_METADATA_BYTES
        };
        let metadata_bytes = text_bytes.saturating_sub(payload_bytes);
        used_count < MAX_SOURCES - reserved
            && used_payload.saturating_add(payload_bytes)
                <= MAX_DEFERRED_PAYLOAD_BYTES - reserved_payload
            && used_metadata.saturating_add(metadata_bytes)
                <= MAX_DEFERRED_METADATA_BYTES - reserved_metadata
    }

    /// Keeps original group backing while an action still owns storage/result work.
    pub(in crate::runtime::agent) fn message_completion_pending(&self, turn_id: &str) -> bool {
        self.agent
            .completion_settlements
            .messages
            .values()
            .any(|r| {
                r.owner.turn_id == turn_id && (r.phase != Phase::Published || r.failure.is_some())
            })
    }

    /// A live stored send can still progress without an active provider claim.
    /// Failed receipts retain evidence but do not certify a progress path.
    pub(crate) fn stored_message_action_can_progress(&self, turn_id: &str) -> bool {
        let state = &self.agent.completion_settlements;
        !state.message_storage_stopping
            && state.groups.get(turn_id).is_some_and(|group| {
                !group.paint_revoked
                    && group.primary_failure.is_none()
                    && self.completion_settlement_binding_current(turn_id)
                    && state.messages.values().any(|receipt| {
                        receipt.owner.turn_id == turn_id
                            && receipt.owner.group == group.group
                            && receipt.phase != Phase::Published
                            && receipt.failure.is_none()
                    })
            })
    }

    /// Distinguishes actual issuance from a safely cancellable queued original.
    pub(in crate::runtime::agent) fn message_completion_issued_pending(
        &self,
        turn_id: &str,
    ) -> bool {
        self.agent
            .completion_settlements
            .messages
            .values()
            .any(|r| {
                r.owner.turn_id == turn_id
                    && !matches!(r.phase, Phase::Queued | Phase::Prepared | Phase::Published)
            })
    }
}
