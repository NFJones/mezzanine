//! Acceptance-time recipient registration validation and bounded metadata.
//!
//! Registration floors distinguish every interval that could own an occurrence.
//! Equal floors imply no accepted mail intervened. Persisted selector membership
//! is never used to invent a recipient set for older snapshots.

use super::*;

/// Hard aggregate bound on retained acceptance recipient records.
const MAX_RECIPIENT_BINDINGS: usize = 4096;
/// Conservative logical metadata bound, independently of payload retention.
const MAX_RECIPIENT_BINDING_BYTES: usize = 1024 * 1024;
/// Per-record charge covers ID, binding, offer, commit, terminal/sender state and
/// container overhead. This reservation happens before acceptance.
const RECIPIENT_BINDING_OVERHEAD: usize = 192;

/// Computes a conservative checked logical charge for immutable recipient IDs.
fn binding_bytes<'a>(ids: impl Iterator<Item = &'a str>) -> usize {
    ids.fold(0usize, |bytes, id| {
        bytes
            .saturating_add(RECIPIENT_BINDING_OVERHEAD)
            .saturating_add(id.len())
    })
}

impl MessageService {
    /// Monotonic same-ledger release signal. A changed value only permits a
    /// fresh capacity check, never acceptance or a recipient substitution.
    pub fn pending_release_generation(&self) -> u64 {
        self.pending_release_generation
    }

    /// A settled rewrite can release physical space long after the logical ACK.
    /// Only the registered root may signal it. This grants no admission rights.
    pub fn note_storage_reclamation(&mut self, scope: &MessageStorageScope) -> Result<()> {
        self.require_storage_scope(Some(scope))?;
        self.pending_release_generation = self.pending_release_generation.saturating_add(1);
        Ok(())
    }

    /// Capture bounded, opaque selection evidence before parking a native
    /// action. The actual reservation still resolves policy independently.
    pub fn admission_recipients(
        &self,
        sender: &AgentId,
        recipient: &Recipient,
        scope: MessageScope,
    ) -> Result<Vec<MessageSenderRegistration>> {
        let identity = self
            .registered
            .get(sender)
            .filter(|_| !self.lease_registrations.contains(sender))
            .ok_or_else(|| MessageError::forbidden("unregistered agent connection"))?;
        let audience = resolve_message_audience(identity, scope)?;
        self.selected_recipient_bindings(recipient, &audience)?
            .into_iter()
            .map(|(id, _)| {
                self.capture_sender_registration(&id)
                    .ok_or_else(|| MessageError::invalid_state("missing recipient registration"))
            })
            .collect()
    }

    /// Refuse changed fanout, including re-registration at an equal sequence
    /// floor. False is temporary pending pressure, not an issued reservation.
    pub fn pending_admission_ready(
        &self,
        envelope: &Envelope,
        scope: MessageScope,
        original: &[MessageSenderRegistration],
        dependency: bool,
    ) -> Result<bool> {
        let audience = resolve_message_audience(&envelope.sender, scope)?;
        let bindings = self.capture_recipient_bindings(envelope, &audience)?;
        if bindings.is_empty()
            || bindings.len() != original.len()
            || bindings.iter().zip(original).any(|((id, _), token)| {
                id != token.agent_id() || !self.sender_registration_is_current(token)
            })
        {
            return Err(MessageError::new(
                MessageErrorKind::NotFound,
                MMP_UNDELIVERABLE_MESSAGE,
            ));
        }
        // A release can never enlarge a hard ceiling. Leave these cases to
        // ordinary admission for their precise, non-retryable refusal.
        let limits = self.custody_limits();
        let size = envelope.payload.len();
        let bulk_reserve = if self.reserve_dependency_capacity && !dependency {
            64.min(limits.recipient_obligations / 4)
        } else {
            0
        };
        if size > limits.payload_bytes
            || bindings.len() > limits.recipient_obligations - bulk_reserve
            || self
                .storage_custody
                .as_ref()
                .map_or(size > self.retention_bytes, |policy| {
                    size > policy.limits.per_recipient_payload_bytes
                })
        {
            return Ok(true);
        }
        match self.reserve_pending_delivery(&bindings, size, dependency) {
            Ok(()) => Ok(true),
            Err(error) if error.kind() == MessageErrorKind::Capacity => Ok(false),
            Err(error) => Err(error),
        }
    }

    /// Uses larger retained-slot ceilings only under an original-root policy;
    /// combined metadata reservations still bound header and binding totals.
    fn recipient_binding_limits(&self) -> (usize, usize) {
        self.storage_custody.as_ref().map_or(
            (MAX_RECIPIENT_BINDINGS, MAX_RECIPIENT_BINDING_BYTES),
            |policy| {
                (
                    policy.limits.recipient_obligations,
                    policy.limits.metadata_bytes,
                )
            },
        )
    }

    /// Resolves eligible registrations once, rejecting oversized fanout before
    /// cloning beyond the finite count/byte reservation. Sorting keeps captured
    /// snapshot bytes stable independently of registration hash-map order.
    pub(super) fn capture_recipient_bindings(
        &self,
        envelope: &Envelope,
        audience: &ResolvedMessageAudience,
    ) -> Result<Vec<(AgentId, MessageSequence)>> {
        self.selected_recipient_bindings(&envelope.recipient, audience)
    }

    fn selected_recipient_bindings(
        &self,
        recipient: &Recipient,
        audience: &ResolvedMessageAudience,
    ) -> Result<Vec<(AgentId, MessageSequence)>> {
        let mut bindings = Vec::new();
        let mut bytes = 0usize;
        for identity in self.registered.values().filter(|identity| {
            self.recipient_is_available(&identity.agent_id)
                && recipient_matches(identity, recipient)
                && audience_matches(identity, audience)
        }) {
            bytes =
                bytes.saturating_add(binding_bytes(std::iter::once(identity.agent_id.as_str())));
            if bindings.len() == self.recipient_binding_limits().0
                || bytes > self.recipient_binding_limits().1
            {
                return Err(MessageError::new(
                    MessageErrorKind::Capacity,
                    "MMP recipient metadata capacity; message not accepted",
                ));
            }
            // Every registered identity is inserted with its registration floor;
            // metadata reconciliation never replaces that interval.
            bindings.push((
                identity.agent_id.clone(),
                self.registration_floors[&identity.agent_id],
            ));
        }
        bindings.sort_by(|a, b| a.0.as_str().cmp(b.0.as_str()));
        Ok(bindings)
    }

    /// Reserves frozen slots against pending sources before disposable replay
    /// is dropped by a successful unpublished reservation. No pending work evicts.
    pub(super) fn reserve_pending_recipient_bindings(
        &self,
        incoming: &[(AgentId, MessageSequence)],
    ) -> Result<()> {
        let mut count = incoming.len();
        let mut bytes = binding_bytes(incoming.iter().map(|(id, _)| id.as_str()));
        for row in self.pending.values() {
            count = count.saturating_add(row.recipient_bindings.len());
            bytes = bytes.saturating_add(binding_bytes(
                row.recipient_bindings.iter().map(|(id, _)| id.as_str()),
            ));
        }
        if count > self.recipient_binding_limits().0 || bytes > self.recipient_binding_limits().1 {
            return Err(MessageError::new(
                MessageErrorKind::Capacity,
                "MMP recipient metadata capacity; message not accepted",
            ));
        }
        Ok(())
    }

    /// Reserves all recipient metadata before sequence allocation or mutation.
    /// Fully settled history that this enqueue already evicts does not
    /// consume the candidate budget. Pending references are always charged.
    pub(super) fn reserve_recipient_bindings(
        &self,
        incoming: &[(AgentId, MessageSequence)],
        payload_bytes: usize,
    ) -> Result<()> {
        let mut retained_count = self.queue.len().saturating_add(1);
        let mut retained_bytes = self.queued_bytes.saturating_add(payload_bytes);
        let mut retained = self.queue.iter();
        while retained_count > self.retention_messages || retained_bytes > self.retention_bytes {
            let Some(evicted) = retained.next() else {
                break;
            };
            retained_count -= 1;
            retained_bytes = retained_bytes.saturating_sub(evicted.envelope.payload_bytes);
        }
        let mut count = incoming.len();
        let mut bytes = binding_bytes(incoming.iter().map(|(id, _)| id.as_str()));
        let mut seen = HashSet::new();
        for queued in retained.chain(self.pending.values()) {
            if !seen.insert(queued.sequence) {
                continue;
            }
            count = count.saturating_add(queued.recipient_bindings.len());
            bytes = bytes.saturating_add(binding_bytes(
                queued.recipient_bindings.iter().map(|(id, _)| id.as_str()),
            ));
        }
        if count > self.recipient_binding_limits().0 || bytes > self.recipient_binding_limits().1 {
            return Err(MessageError::new(
                MessageErrorKind::Capacity,
                "MMP recipient metadata capacity; message not accepted",
            ));
        }
        Ok(())
    }
}

/// Validates private registration intervals and occurrence-bound recipient sets.
/// Legacy snapshots without mail remain usable; retained legacy mail lacks the
/// evidence needed for live redelivery and is explicitly refused, not inferred.
pub(super) fn validate_recipient_bindings(
    snapshot: &MessageServiceSnapshot,
    registered: &HashMap<&str, &MessageIdentitySnapshot>,
) -> Result<()> {
    if snapshot.schema_version < 5 {
        if snapshot.registration_floors.is_some()
            || snapshot
                .retained_messages
                .iter()
                .any(|row| row.recipient_bindings.is_some())
        {
            return Err(MessageError::invalid_args(
                "MMP recipient bindings require schema version 5",
            ));
        }
        if snapshot.schema_version >= 2 && !snapshot.retained_messages.is_empty() {
            return Err(MessageError::invalid_state(
                "legacy MMP acceptance-time recipients are unknown; retained mail cannot be safely rebound",
            ));
        }
        return Ok(());
    }
    let floors = snapshot.registration_floors.as_ref().ok_or_else(|| {
        MessageError::invalid_args("snapshot MMP registration floors are required")
    })?;
    let mut by_id = HashMap::new();
    for binding in floors {
        parse_opaque_id(&binding.recipient, "MMP recipient registration")?;
        if !registered.contains_key(binding.recipient.as_str())
            || binding.registered_after_sequence >= snapshot.next_sequence
            || by_id
                .insert(
                    binding.recipient.as_str(),
                    binding.registered_after_sequence,
                )
                .is_some()
        {
            return Err(MessageError::invalid_args(
                "snapshot MMP registration intervals are invalid",
            ));
        }
    }
    if by_id.len() != registered.len() {
        return Err(MessageError::invalid_args(
            "snapshot MMP registration intervals are incomplete",
        ));
    }
    let mut binding_count = 0usize;
    let mut total_bytes = 0usize;
    let accepted_counts = snapshot
        .accepted_messages
        .iter()
        .map(|accepted| {
            (
                accepted.envelope.id.as_str(),
                accepted.delivery.queued_recipients,
            )
        })
        .collect::<HashMap<_, _>>();
    for row in snapshot.canonical_messages() {
        let bindings = row.recipient_bindings.as_ref().ok_or_else(|| {
            MessageError::invalid_args("snapshot MMP accepted recipients are required")
        })?;
        let mut ids = HashSet::new();
        binding_count = binding_count.saturating_add(bindings.len());
        total_bytes = total_bytes.saturating_add(binding_bytes(
            bindings.iter().map(|binding| binding.recipient.as_str()),
        ));
        if binding_count > MAX_RECIPIENT_BINDINGS || total_bytes > MAX_RECIPIENT_BINDING_BYTES {
            return Err(MessageError::invalid_args(
                "snapshot MMP recipient metadata exceeds capacity",
            ));
        }
        if bindings.is_empty() {
            return Err(MessageError::invalid_args(
                "snapshot MMP accepted recipients must be nonempty",
            ));
        }
        for binding in bindings {
            parse_opaque_id(&binding.recipient, "MMP accepted recipient")?;
            if binding.registered_after_sequence >= row.sequence
                || !ids.insert(&binding.recipient)
                || by_id
                    .get(binding.recipient.as_str())
                    .is_some_and(|floor| *floor < binding.registered_after_sequence)
            {
                return Err(MessageError::invalid_args(
                    "snapshot MMP accepted recipient interval is invalid",
                ));
            }
        }
        if accepted_counts.get(row.envelope.id.as_str()) != Some(&bindings.len()) {
            return Err(MessageError::invalid_args(
                "snapshot MMP accepted recipient count disagrees",
            ));
        }
    }
    Ok(())
}
