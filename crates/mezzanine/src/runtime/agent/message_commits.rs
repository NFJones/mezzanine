//! Native canonical receive proof independent of live turn-context lifetime.
//!
//! Only the post-context native receipt factory seals commit proof. Restored
//! presentation projections cannot assert it. Ordered cursor reconciliation
//! consults only that bounded same-runtime proof, never presentation text or
//! historical context labels.
//! A cumulative native ACK cannot claim an offered but uncommitted prefix.
//! Terminal maintenance preserves proven commits while an earlier prefix waits;
//! exact recipient retirement commits only the proven occurrences atomically.
//! None of these operations admits tasks, schedules providers or retries work.

use super::{AgentId, Result, RuntimeSessionService};
use crate::error::MezError;
use mez_agent::messaging::SequencedEnvelope;
use std::collections::BTreeSet;

impl RuntimeSessionService {
    /// Tests exact native commit evidence. A sealed live receipt remains proof
    /// after Stop, failed-backing moves or context cleanup. Snapshot projections
    /// and historical context labels are never independent commit authority.
    pub(crate) fn runtime_native_message_commit_is_proven(
        &self,
        recipient: &AgentId,
        message: &SequencedEnvelope,
    ) -> bool {
        let identity = Self::received_peer_message_presentation_id(
            recipient,
            message.sequence,
            &message.envelope,
        );
        if self
            .agent
            .received_peer_message_presentations
            .get(&identity)
            .is_some_and(|receipt| {
                receipt.native_commit_proven
                    && receipt.recipient_agent_id == *recipient
                    && receipt.sequence == message.sequence
            })
        {
            return true;
        }
        false
    }

    /// Selects current native recipients from existing task/commit owners, not
    /// mutable discovery labels or a new mailbox. Restored display rows alone
    /// never add a native commit owner.
    fn runtime_native_commit_recipients(&self) -> BTreeSet<String> {
        self.agent
            .received_peer_message_presentations
            .values()
            .filter(|receipt| receipt.native_commit_proven)
            .map(|receipt| receipt.recipient_agent_id.to_string())
            .collect()
    }

    /// Lists exact offered native commits that still await their transport
    /// cursor. The lower service validates the live registration incarnation;
    /// this bounded set protects real canonical input from terminal expiry.
    pub(super) fn proven_runtime_message_commits(&self) -> Result<Vec<(AgentId, u64)>> {
        let mut result = Vec::new();
        for recipient in self.runtime_native_commit_recipients() {
            let Some(recipient) = AgentId::opaque(recipient) else {
                continue;
            };
            if self
                .control
                .message_service()
                .subscription(&recipient)
                .is_none()
            {
                continue;
            }
            for message in self
                .control
                .message_service()
                .offered_uncommitted_deliveries(&recipient)?
            {
                if self.runtime_native_message_commit_is_proven(&recipient, &message) {
                    result.push((recipient.clone(), message.sequence));
                }
            }
        }
        Ok(result)
    }

    /// Advances only a prefix whose own offered occurrences have canonical
    /// native proof. An earlier uncommitted offer leaves the cursor unchanged;
    /// a later live occurrence cannot silently ACK it. Foreign/forged endpoints
    /// and unavailable lower evidence still fail through lower validation.
    pub(crate) fn advance_runtime_message_subscription(
        &mut self,
        recipient: &AgentId,
        sequence: u64,
    ) -> Result<bool> {
        if self.native_input_storage_required() {
            return Ok(false);
        }
        let offered = self
            .control
            .message_service()
            .offered_uncommitted_deliveries(recipient)?;
        if offered
            .iter()
            .filter(|message| message.sequence <= sequence)
            .any(|message| !self.runtime_native_message_commit_is_proven(recipient, message))
        {
            return Ok(false);
        }
        if !self
            .control
            .message_service()
            .can_advance_subscription(recipient, sequence)?
        {
            return Ok(false);
        }
        self.control
            .message_service_mut()
            .advance_subscription(recipient, sequence)?;
        Ok(true)
    }

    /// Finishes interrupted commits in occurrence order without recreating
    /// input or granting admission. Expiry/orphan scheduling classification is
    /// owned by the caller before this changes transport evidence.
    pub(super) fn reconcile_committed_runtime_peer_messages(&mut self) -> Result<()> {
        for recipient in self.runtime_native_commit_recipients() {
            let Some(recipient) = AgentId::opaque(recipient) else {
                continue;
            };
            if self
                .control
                .message_service()
                .subscription(&recipient)
                .is_none()
            {
                continue;
            }
            for message in self
                .control
                .message_service()
                .offered_uncommitted_deliveries(&recipient)?
            {
                if !self.runtime_native_message_commit_is_proven(&recipient, &message) {
                    break;
                }
                if !self.advance_runtime_message_subscription(&recipient, message.sequence)? {
                    break;
                }
            }
        }
        Ok(())
    }

    /// A ready canonical prefix needs one transport pass, while a stable
    /// blocked prefix must not keep a permanent timer or replay committed mail.
    pub(super) fn has_reconcilable_runtime_message_commits(&self) -> Result<bool> {
        if self.native_input_storage_required() {
            return Ok(false);
        }
        for recipient in self.runtime_native_commit_recipients() {
            let Some(recipient) = AgentId::opaque(recipient) else {
                continue;
            };
            if self
                .control
                .message_service()
                .subscription(&recipient)
                .is_none()
            {
                continue;
            }
            if let Some(first) = self
                .control
                .message_service()
                .offered_uncommitted_deliveries(&recipient)?
                .first()
                && self.runtime_native_message_commit_is_proven(&recipient, first)
                && self
                    .control
                    .message_service()
                    .can_advance_subscription(&recipient, first.sequence)?
            {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Reports the actor-owned live restore barrier. Existing original proof and
    /// result owners continue to settle; fresh native registrations and inputs
    /// cannot acquire a replacement occurrence during the drain.
    pub(crate) fn message_restore_pending(&self) -> bool {
        self.agent.message_restore_pending
    }

    /// Changes only the live admission fence, never the actual message ledger,
    /// original root, raw socket leases or canonical proof ownership.
    pub(crate) fn set_message_restore_pending(&mut self, pending: bool) {
        self.agent.message_restore_pending = pending;
    }

    /// Refuses replacement while any original acceptance, ACK or native metadata
    /// still owes settlement. A cancelled observer or missing current receipt is
    /// insufficient evidence; this preflight changes no identity or pane state.
    pub(crate) fn ensure_runtime_message_transfers_settled_for_restore(&self) -> Result<()> {
        if self.has_pending_native_input() || self.has_pending_terminal_handoff() {
            return Err(MezError::conflict(
                "original canonical message custody pending",
            ));
        }
        if self.has_pending_stored_message_actions() {
            return Err(MezError::conflict(
                "original message action storage/result custody pending",
            ));
        }
        self.ensure_no_prepared_tracked_message_for_restore()?;
        let messages = self.control.message_service();
        if messages.has_unpublished_acceptance()
            || messages.has_unpublished_acknowledgement()
            || messages.has_unpublished_terminal()
            || messages.has_pending_registration_end()?
        {
            Err(MezError::conflict(
                "original MMP storage work must settle before restore",
            ))
        } else {
            Ok(())
        }
    }

    /// Ends original native receive/transfer owners before replacing runtime
    /// state. No live private proof or outbound action owner may alias a restored
    /// occurrence with the same public IDs. Snapshot display rows are rebuilt
    /// separately and never restore these capabilities.
    pub(crate) fn retire_runtime_message_transfers_for_restore(&mut self) -> Result<()> {
        self.ensure_runtime_message_transfers_settled_for_restore()?;
        let recipients = self
            .runtime_native_commit_recipients()
            .into_iter()
            .chain(self.session.windows().iter().flat_map(|window| {
                window
                    .panes()
                    .iter()
                    .map(|pane| format!("agent-{}", pane.id))
            }))
            .chain(
                self.agent_turn_ledger()
                    .turns()
                    .iter()
                    .map(|turn| turn.agent_id.clone()),
            )
            .collect::<BTreeSet<_>>();
        for recipient in recipients {
            let Some(recipient) = AgentId::opaque(recipient) else {
                continue;
            };
            self.retire_runtime_message_identity_after_native_commits(&recipient)?;
        }
        self.agent.received_peer_message_presentations.clear();
        self.agent.outbound_delivery_owners.clear();
        self.retire_request_waits_for_restore()?;
        Ok(())
    }

    /// Ends the resident inbox of an overlay-refused conversation after an
    /// independent replacement commits. The replacement remains discoverable
    /// with a fresh subscription; its cursor is not an ACK for the old inbox.
    /// Storage-backed inboxes use their native incarnation binding instead.
    pub(crate) fn retire_refused_resident_peer_inbox(
        &mut self,
        pane_id: &str,
        conversation_id: &str,
        incarnation: &mez_agent::messaging::MessageNativeIncarnation,
        preserve_published_objective: bool,
    ) -> Result<()> {
        if self.message_service().payload_observer().is_some() {
            return Ok(());
        }
        let Some(refusal) = self.agent.peer_message_overlay_refusals.get(pane_id) else {
            return Ok(());
        };
        if refusal.conversation != conversation_id || &refusal.incarnation != incarnation {
            return Ok(());
        }
        let Some(recipient) = AgentId::opaque(format!("agent-{pane_id}")) else {
            return Ok(());
        };
        let now_ms = crate::runtime::current_unix_millis();
        if !refusal.sequences.iter().any(|sequence| {
            self.message_service()
                .recipient_has_unread_delivery(&recipient, *sequence, now_ms)
                && !self
                    .agent
                    .received_peer_message_presentations
                    .values()
                    .any(|receipt| {
                        receipt.recipient_agent_id == recipient
                            && receipt.sequence == *sequence
                            && receipt.native_commit_proven
                    })
        }) {
            return Ok(());
        }
        let Some(identity) = self.message_service().registered_identity(&recipient) else {
            return Ok(());
        };
        if identity.pane_id.as_ref().map(|id| id.as_str()) != Some(pane_id)
            || identity
                .capabilities
                .iter()
                .any(|cap| cap == "external-harness")
        {
            return Ok(());
        }
        // Application handoffs survive this transport-only rotation. The
        // conversation cleanup and receive reducer retain their exact owners.
        let old_cursor = self
            .message_service()
            .subscription(&recipient)
            .map(|cursor| cursor.last_sequence);
        let committed = self.native_commits_for_transport_retirement(&recipient)?;
        #[cfg(test)]
        if std::mem::take(&mut self.agent.fail_next_resident_peer_inbox_rollover) {
            return Err(MezError::invalid_state(
                "injected resident inbox rollover refusal",
            ));
        }
        self.message_service_mut()
            .roll_resident_identity_with_committed_occurrences(
                &recipient,
                &committed,
                now_ms,
                preserve_published_objective,
            )?;
        for receipt in self
            .agent
            .received_peer_message_presentations
            .values_mut()
            .filter(|receipt| {
                receipt.recipient_agent_id == recipient
                    && receipt.durable_input.is_none()
                    && receipt.retired_resident_ack.is_none()
            })
        {
            receipt.retired_resident_ack = Some(
                old_cursor.is_some_and(|cursor| cursor >= receipt.sequence)
                    || committed.contains(&receipt.sequence),
            );
        }
        self.agent.peer_message_overlay_refusals.remove(pane_id);
        self.prune_request_wait_owners();
        Ok(())
    }

    /// Refuses one qualified rollover before transport mutation.
    #[cfg(test)]
    pub(crate) fn fail_next_resident_peer_inbox_rollover_for_tests(&mut self) {
        self.agent.fail_next_resident_peer_inbox_rollover = true;
    }

    /// Observes the retained application handoff and any frozen transport result.
    #[cfg(test)]
    pub(crate) fn resident_peer_handoff_for_tests(
        &self,
        recipient: &AgentId,
        sequence: u64,
    ) -> Option<Option<bool>> {
        self.agent
            .received_peer_message_presentations
            .values()
            .find(|receipt| {
                receipt.recipient_agent_id == *recipient
                    && receipt.sequence == sequence
                    && receipt.memory_handoff.is_some()
            })
            .map(|receipt| receipt.retired_resident_ack)
    }

    /// Ends a native recipient only after committing its exact proven offers.
    /// No cumulative cursor can invent commits for other unsatisfied rows.
    /// All lower validation precedes retirement; receipt cleanup follows it.
    pub(crate) fn retire_runtime_message_identity_after_native_commits(
        &mut self,
        recipient: &AgentId,
    ) -> Result<bool> {
        let (retired, _) = self.retire_runtime_message_transport_after_native_commits(recipient)?;
        self.agent
            .received_peer_message_presentations
            .retain(|_, receipt| receipt.recipient_agent_id != *recipient);
        self.prune_request_wait_owners();
        Ok(retired)
    }

    /// Settles proven transport commits without removing application receipts.
    fn retire_runtime_message_transport_after_native_commits(
        &mut self,
        recipient: &AgentId,
    ) -> Result<(bool, Vec<u64>)> {
        let committed = self.native_commits_for_transport_retirement(recipient)?;
        let retired = self
            .control
            .message_service_mut()
            .retire_agent_identity_with_committed_occurrences(recipient, &committed)?;
        Ok((retired, committed))
    }

    /// Collects only exact offered occurrences that have canonical proof.
    fn native_commits_for_transport_retirement(&self, recipient: &AgentId) -> Result<Vec<u64>> {
        let mut committed = Vec::new();
        if self
            .control
            .message_service()
            .subscription(recipient)
            .is_some()
        {
            for message in self
                .control
                .message_service()
                .offered_uncommitted_deliveries(recipient)?
            {
                if self.runtime_native_message_commit_is_proven(recipient, &message) {
                    committed.push(message.sequence);
                }
            }
        }
        Ok(committed)
    }
}
