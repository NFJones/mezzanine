//! Durable cursor ownership and retained delivery projections.
//!
//! Live reads retain presence and TTL filtering. Historical reconstruction
//! deliberately preserves acceptance-time evidence without advancing cursors.
//! Interrupted native commits can inspect existing exact offers outside live
//! filtering; that projection creates no authority and requires independent
//! canonical-context evidence before the caller acknowledges an occurrence.

use super::*;

impl MessageService {
    /// Bind a fresh receive-only transport to an independently allocated
    /// delivery address. The socket itself cannot accumulate broadcast mail.
    /// Only the delivery address owns a cursor; it uses ordinary pending slots,
    /// offers, storage ACKs, TTL and retirement. Neither address can send.
    pub fn attach_delivery_transport(
        &mut self,
        socket: &AgentId,
        endpoint: Option<&MessageSenderRegistration>,
        now_ms: u64,
    ) -> Result<(MessageSenderRegistration, DeliveryCursor)> {
        let identity = self
            .registered
            .get(socket)
            .ok_or_else(|| MessageError::forbidden("missing socket registration"))?;
        if identity.pane_id.is_some()
            || identity.window_id.is_some()
            || identity.project_scope.is_some()
            || self.lease_registrations.contains(socket)
            || !self.subscriptions.contains_key(socket)
            || self.registration_floors.get(socket) != Some(&self.next_sequence.saturating_sub(1))
        {
            return Err(MessageError::forbidden(
                "expected fresh unscoped socket registration",
            ));
        }
        let endpoint = if let Some(original) = endpoint {
            if !self.sender_registration_is_current(original)
                || !self.lease_registrations.contains(original.agent_id())
                || self.recipient_is_available(original.agent_id())
                || self.delivery_ack_pending(original.agent_id())
            {
                return Err(MessageError::forbidden("delivery lease unavailable"));
            }
            original.clone()
        } else {
            let address = self.register_agent(
                None,
                None,
                identity.role.clone().unwrap_or_default(),
                identity.capabilities.clone(),
            );
            self.subscribe(&address.agent_id)?;
            self.lease_registrations.insert(address.agent_id.clone());
            self.capture_sender_registration(&address.agent_id)
                .ok_or_else(|| MessageError::invalid_state("missing delivery registration"))?
        };
        let cursor = self
            .subscription(endpoint.agent_id())
            .cloned()
            .ok_or_else(|| MessageError::invalid_state("missing delivery cursor"))?;
        self.update_presence(socket, AgentPresenceStatus::Offline, now_ms)?;
        self.subscriptions.remove(socket);
        self.subscription_order.remove(socket.as_str());
        // Automatic native scans must never manufacture an offer for a
        // detached endpoint. The listener selects this cursor explicitly.
        self.subscription_order.remove(endpoint.agent_id().as_str());
        self.lease_registrations.insert(socket.clone());
        self.update_presence(endpoint.agent_id(), AgentPresenceStatus::Available, now_ms)?;
        Ok((endpoint, cursor))
    }

    /// An already issued ACK must settle before an endpoint can be reassigned
    /// or its durable registration end can be published.
    pub fn delivery_ack_pending(&self, recipient: &AgentId) -> bool {
        self.acknowledgement
            .as_ref()
            .is_some_and(|pending| pending.recipient() == recipient)
    }

    /// Live layout imports cannot replace the ledger underlying an attachment.
    pub fn has_delivery_leases(&self) -> bool {
        !self.lease_registrations.is_empty()
    }

    /// Projects previously offered, uncommitted occurrences for exact-owner
    /// context reconciliation, independent of current TTL and presence. This
    /// neither creates offers nor acknowledges delivery; callers must prove
    /// canonical commit before advancing the subscription. Pending custody is
    /// included even when disposable replay has evicted the occurrence.
    /// Returns Forbidden without a subscription and InvalidState when offer
    /// evidence is unavailable; no acknowledgement state changes on error.
    pub fn offered_uncommitted_deliveries(
        &self,
        recipient: &AgentId,
    ) -> Result<Vec<SequencedEnvelope>> {
        let cursor = self
            .subscriptions
            .get(recipient)
            .ok_or_else(|| MessageError::forbidden("agent has no delivery subscription"))?;
        self.queued_by_sequence
            .range((
                std::ops::Bound::Excluded(cursor.last_sequence),
                std::ops::Bound::Unbounded,
            ))
            .filter(|(_, row)| {
                self.accepted_recipient(row, recipient)
                    && !self.recipient_is_terminal(row, recipient)
                    && !self
                        .ephemeral_retired_obligations
                        .contains(&(recipient.clone(), row.sequence))
            })
            .filter_map(|(_, row)| match super::offers::offered_at(row, recipient) {
                Ok(Some(_)) => Some(row.envelope.resident().map(|envelope| SequencedEnvelope {
                    sequence: row.sequence,
                    envelope,
                })),
                Ok(None) => None,
                Err(error) => Some(Err(error)),
            })
            .collect()
    }

    /// Checks lower ACK admissibility without claiming application commit.
    /// Native adapters still need canonical proof for every offered prefix.
    /// Returns false for an invalid/blocked endpoint or prefix; unavailable
    /// evidence and missing subscriptions retain their typed errors.
    pub fn can_advance_subscription(
        &self,
        recipient: &AgentId,
        sequence: MessageSequence,
    ) -> Result<bool> {
        let cursor = self
            .subscriptions
            .get(recipient)
            .ok_or_else(|| MessageError::forbidden("agent has no delivery subscription"))?;
        if sequence <= cursor.last_sequence {
            return Ok(true);
        }
        match self.validate_delivery_ack(recipient, cursor.last_sequence, sequence) {
            Ok(()) => Ok(true),
            Err(error) if error.kind() == MessageErrorKind::InvalidArgs => Ok(false),
            Err(error) => Err(error),
        }
    }

    /// Subscribes after current history without skipping accepted unread mail.
    pub fn subscribe(&mut self, recipient: &AgentId) -> Result<DeliveryCursor> {
        if let Some(cursor) = self.subscriptions.get(recipient) {
            return Ok(cursor.clone());
        }
        self.registered.get(recipient).ok_or_else(|| {
            MessageError::forbidden("delivery subscription requires registered agent")
        })?;
        let cursor = DeliveryCursor {
            recipient: recipient.clone(),
            last_sequence: self
                .pending
                .values()
                .find(|queued| {
                    self.accepted_recipient(queued, recipient)
                        && !self.recipient_has_committed(queued, recipient)
                })
                .map(|queued| queued.sequence - 1)
                .unwrap_or(self.last_sequence()),
        };
        self.subscription_order
            .insert(recipient.as_str().to_string(), recipient.clone());
        self.subscriptions.insert(recipient.clone(), cursor.clone());
        Ok(cursor)
    }

    /// Subscribes from retained history, preserving any retired-owner floor.
    /// Unlike [`Self::subscribe`], unread messages accepted while idle remain visible.
    pub fn subscribe_from_retained_start(&mut self, recipient: &AgentId) -> Result<DeliveryCursor> {
        if let Some(cursor) = self.subscriptions.get(recipient) {
            return Ok(cursor.clone());
        }
        self.registered.get(recipient).ok_or_else(|| {
            MessageError::forbidden("delivery subscription requires registered agent")
        })?;
        Ok(self.install_retained_start_subscription(recipient))
    }

    /// Installs the initial cursor for an already registered recipient.
    pub(super) fn install_retained_start_subscription(
        &mut self,
        recipient: &AgentId,
    ) -> DeliveryCursor {
        let cursor = DeliveryCursor {
            recipient: recipient.clone(),
            last_sequence: self
                .retired_delivery_floors
                .remove(recipient)
                .map(|floor| floor.last_sequence)
                .unwrap_or(0),
        };
        self.subscription_order
            .insert(recipient.as_str().to_string(), recipient.clone());
        self.subscriptions.insert(recipient.clone(), cursor.clone());
        cursor
    }

    /// Returns the canonical acknowledgement cursor for a subscribed identity.
    pub fn subscription(&self, recipient: &AgentId) -> Option<&DeliveryCursor> {
        self.subscriptions.get(recipient)
    }

    /// Reads a live batch after the cursor without acknowledging it.
    pub fn receive_subscribed(
        &self,
        recipient: &AgentId,
        now_ms: u64,
        limit: usize,
    ) -> Result<DeliveryBatch> {
        let cursor = self
            .subscriptions
            .get(recipient)
            .ok_or_else(|| MessageError::forbidden("agent has no delivery subscription"))?;
        self.receive_after(cursor, now_ms, limit)
    }

    /// Projects retained deliveries through a sequence with live presence/TTL policy.
    /// This recovery view never advances the recipient cursor.
    pub fn receive_through_subscribed(
        &self,
        recipient: &AgentId,
        sequence: MessageSequence,
        now_ms: u64,
    ) -> Result<Vec<SequencedEnvelope>> {
        let cursor = self
            .subscriptions
            .get(recipient)
            .ok_or_else(|| MessageError::forbidden("agent has no delivery subscription"))?;
        let identity = self.registered.get(recipient).ok_or_else(|| {
            MessageError::forbidden("delivery cursor recipient is not registered")
        })?;
        if !self.recipient_is_available(&identity.agent_id) {
            return Ok(Vec::new());
        }
        let start = DeliveryCursor {
            recipient: cursor.recipient.clone(),
            last_sequence: 0,
        };
        let selection = self.receive_after_indexed(
            &start,
            identity,
            now_ms,
            usize::MAX,
            usize::MAX,
            super::receive::ReceiveSelectionFilter {
                through_sequence: Some(sequence),
                include_committed: true,
                native_commits: None,
                hold_expired_offers: false,
            },
        );
        if let Some(error) = selection.unavailable {
            return Err(error);
        }
        Ok(selection
            .batch
            .messages
            .into_iter()
            .filter(|message| message.sequence <= sequence)
            .collect())
    }

    /// Reconstructs already acknowledged retained evidence independent of presence/TTL.
    /// Audience and selector checks remain mandatory, with occurrence deduplication.
    pub fn historical_receive_through_subscribed(
        &self,
        recipient: &AgentId,
        sequence: MessageSequence,
    ) -> Result<Vec<SequencedEnvelope>> {
        if !self.subscriptions.contains_key(recipient) {
            return Err(MessageError::forbidden(
                "agent has no delivery subscription",
            ));
        }
        let identity = self.registered.get(recipient).ok_or_else(|| {
            MessageError::forbidden("delivery cursor recipient is not registered")
        })?;
        let mut sequences = std::collections::BTreeSet::new();
        self.queue
            .iter()
            .filter(|queued| queued.sequence <= sequence)
            .filter(|queued| self.accepted_recipient(queued, recipient))
            .filter(|queued| !self.recipient_is_terminal(queued, recipient))
            .filter(|queued| !self.terminal_protects(queued.sequence, recipient))
            .filter(|queued| {
                !self
                    .ephemeral_retired_obligations
                    .contains(&(recipient.clone(), queued.sequence))
            })
            .filter(|queued| recipient_matches(identity, &queued.envelope.recipient))
            .filter(|queued| audience_matches(identity, &queued.audience))
            .filter(|queued| sequences.insert(queued.sequence))
            .map(|queued| {
                queued
                    .envelope
                    .resident()
                    .map(|envelope| SequencedEnvelope {
                        sequence: queued.sequence,
                        envelope,
                    })
            })
            .collect()
    }
}
