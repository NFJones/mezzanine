//! Cold reconstruction of the canonical custody owner through a trusted port.
//!
//! The product qualifies the original store and its complete transaction history;
//! this module owns allocation reservations, cold canonical rows and projections.
//! Each decoder runs only after reserving a single payload quantum. Its body is
//! moved into metadata and dropped before reading another original. Explicit
//! source-bound ACKs survive independently of cursors. No raw registration,
//! native epoch or transient offer acquires authority from source/snapshot data.
//! Actual session continuity and root-worker publication remain product gates.

use std::sync::atomic::Ordering;

use super::*;

mod settlement;

/// Shared worst-case metadata scratch for one source, ACK input and chunk reader.
pub const MESSAGE_STORAGE_RECOVERY_SCRATCH_METADATA: usize = 2 * 1024 * 1024;

/// Original occurrence facts supplied only by the qualified storage-history port.
pub struct MessageStorageRecoveredRecord {
    /// Strictly increasing original sequence, never newly allocated here.
    pub sequence: MessageSequence,
    /// Verified full immutable source digest under this original root.
    pub source_sha256: [u8; 32],
    /// Original expired receipt proved by the trusted checkpoint/history reader.
    pub expired_receipt: bool,
    /// Original durable expiry exclusion clock, without restarting the TTL.
    pub expiry_observed_at_ms: Option<u64>,
    /// Exact stored recipient indices, reasons and first observations. These are
    /// unreleased sender outcomes, never ACKs, cursors or native authority.
    pub terminal_observations: Vec<(u32, DeliveryTerminalReason, u64)>,
    /// Exact terminal slots with actual qualified horizon-release evidence.
    pub terminal_releases: Vec<u32>,
    /// Exact terminal slots with actual canonical sender-consumption evidence.
    /// These release only their original outcomes and convey no horizon clock.
    pub terminal_consumptions: Vec<u32>,
    /// Maximum qualified original horizon observation, not a new wall clock.
    pub horizon_observed_at_ms: Option<u64>,
}

/// Trusted product recovery boundary; never implemented by a generic decoder.
pub trait MessageStorageRecoveryStore {
    /// Qualifies the entire original history in one owned snapshot, installs its
    /// originals, then returns the persistent allocator floor. Any failure must
    /// withhold the whole candidate. No received bytes grant this port authority.
    fn recover(&mut self, target: &mut MessageStorageRecovery) -> Result<MessageSequence>;
}

/// Unpublished lower owner borrowed only by its original recovery port.
pub struct MessageStorageRecovery {
    service: MessageService,
    last_sequence: MessageSequence,
    /// Any refused row permanently prevents publication of this candidate.
    failed: bool,
    /// Bounded incremental counters avoid rebuilding a temporary recipient map.
    pending_bytes: usize,
    obligations: usize,
    per_recipient: HashMap<(AgentId, MessageSequence), (usize, usize)>,
    counter_metadata: usize,
    /// Built under the exclusive worker loan, transferred after the scan.
    recovered_ids: Vec<[u8; 32]>,
    /// Fixed scratch stays charged through the full trusted-port invocation.
    _scratch: MessageStorageSnapshotLease,
    /// One payload quantum covers inventory, ACK validation and row decoding.
    _payload: super::payload_budget::PayloadReservation,
}

impl MessageService {
    /// Reconstructs original cold custody under an explicit trusted destination.
    /// The synchronous port must run on the product's owned storage worker.
    /// Returns no service on corrupt/incomplete/over-budget history. All restored
    /// endpoint identities remain unavailable until separately qualified; this
    /// does not revive raw reconnect, native context or live acceptance events.
    pub fn recover_storage_custody(
        scope: &MessageStorageScope,
        limits: MessageStorageLimits,
        retention_messages: usize,
        retention_bytes: usize,
        store: &mut impl MessageStorageRecoveryStore,
    ) -> Result<Self> {
        let mut target =
            Self::reserve_storage_recovery(scope, limits, retention_messages, retention_bytes)?;
        let next_sequence = store.recover(&mut target)?;
        target.finish_recovery(next_sequence)
    }

    /// Reserve the same scratch, policy and single payload quantum for a
    /// fenced, unpublished restart preflight. Dropping it publishes no rows.
    pub fn reserve_storage_recovery(
        scope: &MessageStorageScope,
        limits: MessageStorageLimits,
        retention_messages: usize,
        retention_bytes: usize,
    ) -> Result<MessageStorageRecovery> {
        let mut service = Self::with_limits(retention_messages, retention_bytes);
        service.enable_storage_custody(scope, limits)?;
        let policy = service.storage_custody.as_ref().ok_or_else(unavailable)?;
        let scratch =
            service.reserve_storage_worker_metadata(storage_policy::WORKER_METADATA_QUANTUM)?;
        let payload = policy
            .cache
            .reserve(0, policy.limits.cache_payload_bytes, 0)?;
        Ok(MessageStorageRecovery {
            service,
            last_sequence: 0,
            failed: false,
            pending_bytes: 0,
            obligations: 0,
            per_recipient: HashMap::new(),
            counter_metadata: 0,
            recovered_ids: Vec::new(),
            _scratch: scratch,
            _payload: payload,
        })
    }
}

impl MessageStorageRecovery {
    fn finish_recovery(self, next_sequence: MessageSequence) -> Result<MessageService> {
        let target = self;
        if target.failed || next_sequence == 0 || next_sequence <= target.last_sequence {
            return Err(unavailable());
        }
        let MessageStorageRecovery {
            mut service,
            mut recovered_ids,
            _scratch,
            _payload,
            ..
        } = target;
        service.next_sequence = next_sequence;
        service.acceptance_history_through = next_sequence - 1;
        service.ids =
            IdFactory::after_existing_ids(service.queued_by_sequence.values().flat_map(|row| {
                std::iter::once(&row.envelope.sender.agent_id)
                    .chain(row.recipient_bindings.iter().map(|(id, _)| id))
                    .chain(match &row.envelope.recipient {
                        Recipient::Agent(id) => Some(id),
                        _ => None,
                    })
            }));
        service.rebuild_queue_indexes();
        service.prune_accepted_messages_to_retained_queue();
        // Legacy stores could reuse an ID after settlement. Keep the exclusion
        // once without merging their distinct sequences, recipients or ACKs.
        recovered_ids.sort_unstable();
        recovered_ids.dedup();
        recovered_ids.shrink_to_fit();
        let policy = service.storage_custody.as_mut().ok_or_else(unavailable)?;
        let ceiling = policy.limits.metadata_bytes;
        policy.recovered_ids = recovered_ids;
        if service
            .storage_usage()?
            .ok_or_else(unavailable)?
            .metadata_bytes
            > ceiling
        {
            return Err(capacity());
        }
        drop(_payload);
        drop(_scratch);
        service.native_recovery_available = true;
        Ok(service)
    }
}

impl MessageStorageRecovery {
    /// Qualifies existing raw namespace ends after installing one actual source.
    /// This callback runs only inside the trusted original-history port. It
    /// preserves already committed cutoffs instead of renewing them at startup;
    /// legacy attribution stays unknown. Any conflicting observation poisons
    /// the whole unpublished candidate, even if a port ignores this error.
    pub fn restore_raw_registration_ends(
        &mut self,
        sequence: u64,
        mut read: impl FnMut([u8; 16]) -> Result<Option<MessageRegistrationEndSnapshot>>,
    ) -> Result<()> {
        if self.failed {
            return Err(unavailable());
        }
        let result = (|| {
            if sequence > self.last_sequence {
                return Err(unavailable());
            }
            let Some(row) = self.service.queued_by_sequence.get(&sequence) else {
                return Ok(());
            };
            let (Some(registrations), Some(native)) =
                (&row.registration_bindings, &row.native_bindings)
            else {
                return Ok(());
            };
            if registrations.recipients.len() != row.recipient_bindings.len()
                || native.recipients.len() != row.recipient_bindings.len()
            {
                return Err(unavailable());
            }
            for (index, ((agent, floor), binding)) in row
                .recipient_bindings
                .iter()
                .zip(&registrations.recipients)
                .enumerate()
            {
                if native.recipients[index].is_some() {
                    continue;
                }
                let Some(end) = read(binding.namespace)? else {
                    continue;
                };
                end.validate()?;
                if end.agent_id != agent.as_str()
                    || end.registration_namespace != binding.namespace
                    || end.registered_after_sequence != *floor
                    || row.sequence <= *floor
                    || row.sequence > end.ended_after_sequence
                    || binding.ended.get_or_init(|| end.ended_after_sequence)
                        != &end.ended_after_sequence
                {
                    return Err(unavailable());
                }
            }
            Ok(())
        })();
        self.failed |= result.is_err();
        result
    }

    /// Charges retained checkpoint/inventory/fold evidence against the candidate's
    /// own budget while it is borrowed by the product. Scratch is already held.
    pub fn hold_metadata(&self, bytes: usize) -> Result<MessageStorageSnapshotLease> {
        let policy = self
            .service
            .storage_custody
            .as_ref()
            .ok_or_else(unavailable)?;
        checkpoint::reserve_checkpoint(
            policy.checkpoint_bytes.clone(),
            bytes,
            self.service
                .storage_metadata_base_usage()?
                .saturating_add(self.counter_metadata),
            policy.limits.metadata_bytes,
        )
    }

    /// Returns currently charged metadata and its trusted destination ceiling.
    /// The product includes both in its own inventory preflight before decoding.
    pub fn metadata_budget(&self) -> Result<(usize, usize)> {
        let policy = self
            .service
            .storage_custody
            .as_ref()
            .ok_or_else(unavailable)?;
        Ok((
            self.service
                .storage_metadata_base_usage()?
                .saturating_add(policy.checkpoint_bytes.load(Ordering::Acquire))
                .saturating_add(self.counter_metadata),
            policy.limits.metadata_bytes,
        ))
    }

    /// Preserve the ID even when the source has no replay row. A verified
    /// historical occurrence cannot authorize a new live sender's retry.
    fn fence_recovered_id(&mut self, id: &str, slots: usize) -> Result<()> {
        // A legacy writer could drop settled replay before the physical
        // rewrite. Remove only that optional projection, never unread mail.
        if let Some(previous) = self.service.accepted_messages.remove(id) {
            let sequence = previous.source.sequence;
            if self.service.pending.contains_key(&sequence) {
                return Err(unavailable());
            }
            if let Some(index) = self
                .service
                .queue
                .iter()
                .position(|row| row.sequence == sequence)
            {
                let row = self.service.queue.remove(index).ok_or_else(unavailable)?;
                self.service.queued_bytes = self
                    .service
                    .queued_bytes
                    .checked_sub(row.envelope.payload_bytes)
                    .ok_or_else(unavailable)?;
                self.service.remove_queue_indexes(&row);
            }
        }
        // At most 10,000 physical records. Retain only their fixed keys in
        // the worker quantum beyond the decoder, never a second receipt map.
        const MAX_KEYS: usize = 10_000;
        const _: () = assert!(
            MAX_KEYS * 32 + MESSAGE_STORAGE_RECOVERY_SCRATCH_METADATA
                <= storage_policy::WORKER_METADATA_QUANTUM
        );
        if self.recovered_ids.len() >= MAX_KEYS {
            return Err(capacity());
        }
        self.recovered_ids
            .try_reserve_exact(1)
            .map_err(|_| capacity())?;
        self.recovered_ids.push(admission::receipt_key(id));
        // Count each verified occurrence, not just distinct IDs. A bodyless
        // original still has its exact ACK or terminal history in the fold.
        let policy = self
            .service
            .storage_custody
            .as_mut()
            .ok_or_else(unavailable)?;
        policy.history_charge = policy
            .history_charge
            .saturating_add(storage_policy::history_charge(slots));
        Ok(())
    }

    /// Exposes reservation counts for the actual decoder without exposing mail.
    pub fn payload_observer(&self) -> Result<MessagePayloadObserver> {
        self.service.payload_observer().ok_or_else(unavailable)
    }

    /// Returns decoder ceilings covered by this candidate's actual payload and
    /// scratch reservations. The trusted port must use these limits for every
    /// inventory, ACK-source and original decode, including reads before rows
    /// are installed. Saved data cannot enlarge a narrowed cache quantum.
    pub fn decode_limits(&self) -> Result<MessageAcceptanceDecodeLimits> {
        let policy = self
            .service
            .storage_custody
            .as_ref()
            .ok_or_else(unavailable)?;
        Ok(MessageAcceptanceDecodeLimits {
            payload_bytes: policy.limits.cache_payload_bytes,
            auxiliary_bytes: 512 * 1024,
            recipient_count: 4096,
            recipient_bytes: 1024 * 1024,
        })
    }

    /// Reads one completely verified original only after reserving its payload.
    /// Positive decisions are exact original slot/offer-clock pairs, never a
    /// cumulative cursor. Duplicate slots, stale sequences or policy exhaustion
    /// withhold the whole recovery; the caller must not swallow these failures.
    ///
    /// Retired non-native originals use `restore_retired_acknowledged` instead;
    /// their bodyless descriptors must never be converted into live mail.
    pub fn restore_original(
        &mut self,
        record: MessageStorageRecoveredRecord,
        acknowledgements: impl IntoIterator<Item = (u32, u64)>,
        read: impl FnOnce(MessageAcceptanceDecodeLimits) -> Result<MessageAcceptanceSource>,
    ) -> Result<()> {
        if self.failed {
            return Err(unavailable());
        }
        let result = self.restore_original_inner(record, acknowledgements, read);
        self.failed |= result.is_err();
        result
    }

    /// Observes one physically retired, fully acknowledged non-native original
    /// through the trusted store port. No payload, replay row, idempotency entry,
    /// native endpoint or recipient obligation is recreated. Missing, duplicate,
    /// expired or out-of-range ACKs permanently refuse the whole candidate.
    /// The port must independently qualify physical retirement provenance.
    pub fn restore_retired_acknowledged(
        &mut self,
        sequence: MessageSequence,
        acknowledgements: impl IntoIterator<Item = (u32, u64)>,
        read: impl FnOnce(MessageAcceptanceDecodeLimits) -> Result<MessageAcceptanceMetadata>,
    ) -> Result<()> {
        self.restore_retired_acknowledged_inner(sequence, acknowledgements, read, false, None)
    }

    /// Observes native-attributed retired history without restoring a native
    /// binding or any mail. The trusted original-store port MUST independently
    /// verify physical retirement AND every native recipient's exact committed
    /// canonical-input journal, with no pending or terminal handoff. Metadata and
    /// positive ACKs alone cannot establish that product-side proof. The ordinary
    /// non-native port above deliberately continues refusing native attribution.
    pub fn restore_retired_acknowledged_native(
        &mut self,
        sequence: MessageSequence,
        acknowledgements: impl IntoIterator<Item = (u32, u64)>,
        read: impl FnOnce(MessageAcceptanceDecodeLimits) -> Result<MessageAcceptanceMetadata>,
    ) -> Result<()> {
        self.restore_retired_acknowledged_inner(sequence, acknowledgements, read, true, None)
    }

    /// Observes physically retired NON-native terminal history only after the
    /// trusted port independently qualifies every original terminal/release
    /// journal and the physical retirement record. All slots must be ACKed or
    /// exactly released terminals. No mail, endpoint or offer is reconstructed.
    pub fn restore_retired_terminal(
        &mut self,
        record: MessageStorageRecoveredRecord,
        acknowledgements: impl IntoIterator<Item = (u32, u64)>,
        read: impl FnOnce(MessageAcceptanceDecodeLimits) -> Result<MessageAcceptanceMetadata>,
    ) -> Result<()> {
        self.restore_retired_acknowledged_inner(
            record.sequence,
            acknowledgements,
            read,
            false,
            Some(&record),
        )
    }

    /// Version four requires only horizon-released terminal slots. The trusted
    /// store also checks absence of canonical input and handoff journals.
    pub fn restore_retired_native_terminal(
        &mut self,
        record: MessageStorageRecoveredRecord,
        read: impl FnOnce(MessageAcceptanceDecodeLimits) -> Result<MessageAcceptanceMetadata>,
    ) -> Result<()> {
        self.restore_retired_acknowledged_inner(
            record.sequence,
            std::iter::empty(),
            read,
            true,
            Some(&record),
        )
    }

    fn restore_retired_acknowledged_inner(
        &mut self,
        sequence: MessageSequence,
        acknowledgements: impl IntoIterator<Item = (u32, u64)>,
        read: impl FnOnce(MessageAcceptanceDecodeLimits) -> Result<MessageAcceptanceMetadata>,
        native: bool,
        terminal_record: Option<&MessageStorageRecoveredRecord>,
    ) -> Result<()> {
        if self.failed {
            return Err(unavailable());
        }
        let result = (|| {
            if sequence <= self.last_sequence {
                return Err(unavailable());
            }
            let limits = self.decode_limits()?;
            let source = read(limits)?;
            let count = source.recipient_bindings().len();
            if source.sequence() != sequence
                || count == 0
                || count > limits.recipient_count
                || source.envelope().payload.bytes() > limits.payload_bytes
                || !source.has_native_binding_record()
                || (native
                    != (source.native_sender().is_some()
                        || (0..count).any(|index| source.native_recipient(index).is_some())))
            {
                return Err(unavailable());
            }
            if let Some(record) = terminal_record {
                if native && !record.terminal_consumptions.is_empty() {
                    return Err(unavailable());
                }
                let slots = settlement::validate(
                    record,
                    count,
                    source.accepted_at_ms(),
                    source.envelope().ttl_ms,
                    acknowledgements,
                )?;
                if record.terminal_observations.is_empty() || slots.pending() {
                    return Err(unavailable());
                }
            } else {
                let mut seen = vec![false; count];
                for (index, clock) in acknowledgements {
                    let slot = seen.get_mut(index as usize).ok_or_else(unavailable)?;
                    if *slot
                        || source
                            .envelope()
                            .ttl_ms
                            .is_some_and(|ttl| source.accepted_at_ms().saturating_add(ttl) < clock)
                    {
                        return Err(unavailable());
                    }
                    *slot = true;
                }
                if seen.iter().any(|slot| !slot) {
                    return Err(unavailable());
                }
            }
            if let Some(domain) = source.custody_clock_domain() {
                let policy = self
                    .service
                    .storage_custody
                    .as_mut()
                    .ok_or_else(unavailable)?;
                if policy.decoded_clock.is_some_and(|old| old != domain) {
                    return Err(unavailable());
                }
                policy.decoded_clock = Some(domain);
            }
            self.fence_recovered_id(&source.envelope().id, count)?;
            self.last_sequence = sequence;
            Ok(())
        })();
        self.failed |= result.is_err();
        result
    }

    /// Builds one private row while preserving sticky whole-candidate refusal.
    fn restore_original_inner(
        &mut self,
        record: MessageStorageRecoveredRecord,
        acknowledgements: impl IntoIterator<Item = (u32, u64)>,
        read: impl FnOnce(MessageAcceptanceDecodeLimits) -> Result<MessageAcceptanceSource>,
    ) -> Result<()> {
        if record.sequence <= self.last_sequence {
            return Err(unavailable());
        }
        let policy = self
            .service
            .storage_custody
            .as_ref()
            .ok_or_else(unavailable)?;
        let limits = self.decode_limits()?;
        let source = read(limits)?;
        if source.sequence() != record.sequence {
            return Err(unavailable());
        }
        let count = source.recipient_bindings().len();
        if count == 0
            || count > limits.recipient_count
            || source.envelope().payload.len() > limits.payload_bytes
            || record.expiry_observed_at_ms.is_some_and(|clock| {
                source
                    .envelope()
                    .ttl_ms
                    .is_none_or(|ttl| source.accepted_at_ms().saturating_add(ttl) >= clock)
            })
        {
            return Err(unavailable());
        }
        let slots = settlement::validate(
            &record,
            count,
            source.accepted_at_ms(),
            source.envelope().ttl_ms,
            acknowledgements,
        )?;
        let pending = slots.pending();
        let settlement::Slots {
            offered,
            acknowledged,
            terminal,
        } = slots;
        let domain = source.custody_clock_domain();
        let scope = policy.scope.clone();
        self.fence_recovered_id(&source.envelope().id, count)?;
        if let Some(domain) = domain {
            let policy = self
                .service
                .storage_custody
                .as_mut()
                .ok_or_else(unavailable)?;
            if policy
                .decoded_clock
                .is_some_and(|previous| previous != domain)
            {
                return Err(MessageError::invalid_state(
                    "MMP original elapsed domains conflict",
                ));
            }
            policy.decoded_clock = Some(domain);
        }
        let mut row = source.into_cold_occurrence(
            &scope,
            record.source_sha256,
            offered,
            acknowledged,
            terminal,
            record.expiry_observed_at_ms,
        )?;
        row.horizon_observed_at_ms = std::sync::Mutex::new(record.horizon_observed_at_ms);
        let row = Arc::new(row);
        let additional = self.reserve_row(&row, pending)?;
        self.service.record_storage_source_lifetime(&row)?;
        if pending {
            self.per_recipient
                .try_reserve(row.recipient_bindings.len())
                .map_err(|_| capacity())?;
            for binding in &row.recipient_bindings {
                let value = self.per_recipient.entry(binding.clone()).or_default();
                value.0 += 1;
                value.1 += row.envelope.payload_bytes;
            }
            self.pending_bytes += row.envelope.payload_bytes;
            self.obligations += count;
            self.counter_metadata += additional;
        }
        let delivery = Delivery {
            accepted: true,
            message_id: row.envelope.id.clone(),
            sequence: row.sequence,
            queued_recipients: count,
            status: if record.expired_receipt {
                DeliveryStatus::Expired
            } else {
                DeliveryStatus::Accepted
            },
        };
        self.service.install_accepted_row(row.clone());
        if !pending {
            self.service.pending.remove(&row.sequence);
        }
        self.service.accepted_messages.insert(
            row.envelope.id.clone(),
            AcceptedMessage {
                storage_scope: Some(scope),
                source: row,
                delivery,
            },
        );
        self.last_sequence = record.sequence;
        Ok(())
    }
    /// Checks all destination counters and charges incremental key allocations
    /// before cloning recipient IDs or installing any canonical row/index.
    fn reserve_row(&self, row: &QueuedEnvelope, pending: bool) -> Result<usize> {
        let policy = self
            .service
            .storage_custody
            .as_ref()
            .ok_or_else(unavailable)?;
        let mut additional = 0usize;
        if pending {
            if self.service.pending.len() >= policy.limits.messages
                || self
                    .pending_bytes
                    .saturating_add(row.envelope.payload_bytes)
                    > policy.limits.payload_bytes
                || self
                    .obligations
                    .saturating_add(row.recipient_bindings.len())
                    > policy.limits.recipient_obligations
            {
                return Err(capacity());
            }
            for binding in &row.recipient_bindings {
                let (count, bytes) = self.per_recipient.get(binding).copied().unwrap_or_default();
                if count >= policy.limits.per_recipient
                    || bytes.saturating_add(row.envelope.payload_bytes)
                        > policy.limits.per_recipient_payload_bytes
                {
                    return Err(capacity());
                }
                if count == 0 {
                    additional = additional
                        .saturating_add(256)
                        .saturating_add(binding.0.as_str().len().saturating_mul(4));
                }
            }
        }
        let (used, ceiling) = self.metadata_budget()?;
        // The base already counts current registry entries; reserve one new
        // actual source node before publishing this reconstruction candidate.
        policy.source_lifetimes.preflight()?;
        if used
            .saturating_add(additional)
            .saturating_add(storage_policy::source_metadata_bytes(row))
            .saturating_add(super::source_lifetimes::SOURCE_LIFETIME_METADATA)
            > ceiling
            || self.service.accepted_messages.len() >= policy.limits.messages
        {
            return Err(capacity());
        }
        Ok(additional)
    }
}

/// Reports resource exhaustion without including original private content.
fn capacity() -> MessageError {
    MessageError::new(MessageErrorKind::Capacity, "MMP recovery custody capacity")
}

/// Bounded content-free error; partial candidates never leave the constructor.
fn unavailable() -> MessageError {
    MessageError::invalid_state("MMP original storage recovery evidence is unavailable")
}

#[cfg(test)]
mod tests;
