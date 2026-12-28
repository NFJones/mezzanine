//! Snapshot projection and validated restoration of the single message owner.
//!
//! Reconstruction retains resolved audiences, accepted-message identity and
//! sparse delivery floors; queue indexes remain projections of retained mail.
//! Schema4 records exact fresh raw sender objective versions without rewriting
//! envelopes or receipts. Legacy reusable floor semantics remain independent.
//! Schema5 freezes exact recipient registration intervals as well. Restoration
//! reserves all retained recipient IDs independently of sender floors, including
//! selector-based fanout targets. Legacy retained mail with unknown recipients
//! is refused explicitly; snapshot capture is not acceptance-atomic durability.
//! Schema6 preserves selected-recipient offers for cumulative ACK validation.
//! Schema5 restores proven bindings without inventing unknown offers; a fresh
//! sequenced selection is required before advancing an uncommitted cursor.
//! Schema7 stores each replay/custody source once and preserves exact recipient
//! commits independently of retired cursors. Legacy mail supplies only provable
//! retained custody; unknown evicted source is never reconstructed.
//! Schema8 preserves pre-reserved terminal dispositions and exact sender
//! intervals. Legacy unknown sender intervals never acquire handoff authority.
//! Schema9 separates exact immutable sender provenance from current discovery
//! and active delivery floors. Legacy exact reused floors normalize by omission;
//! unproven historical metadata is never reconstructed.

use super::snapshot_validation::validate_message_service_snapshot;
use super::*;

impl MessageService {
    /// Captures complete local message protocol state without storage I/O.
    /// Returns `InvalidState` when any retained payload is unavailable; no
    /// partial snapshot or substitute empty payload escapes on failure.
    fn queued_snapshot(&self, queued: &QueuedEnvelope) -> Result<MessageQueuedEnvelopeSnapshot> {
        let mut snapshot = queued_envelope_snapshot(queued)?;
        let terminal = queued.terminal.lock().ok();
        let retired = queued
            .recipient_bindings
            .iter()
            .enumerate()
            .filter(|(index, (id, _))| {
                self.ephemeral_retired_obligations
                    .contains(&(id.clone(), queued.sequence))
                    && terminal
                        .as_ref()
                        .is_some_and(|terminal| terminal.get(*index).is_some_and(Option::is_none))
            })
            .map(|(_, (id, _))| id.as_str().to_string())
            .collect::<Vec<_>>();
        if !retired.is_empty() {
            snapshot.ephemeral_retired_recipients = Some(retired);
        }
        Ok(snapshot)
    }

    pub fn snapshot_state(&self) -> Result<MessageServiceSnapshot> {
        if self.has_unpublished_terminal() {
            return Err(MessageError::invalid_state(
                "MMP original expiry must settle before snapshot",
            ));
        }
        if self
            .queued_by_sequence
            .values()
            .any(|row| row.native_bindings.is_some() || row.custody_clock.is_some())
        {
            return Err(MessageError::invalid_state(
                "MMP native custody requires the versioned store-bound snapshot recovery path",
            ));
        }
        let mut registered_agents = self
            .registered
            .values()
            .filter(|identity| !self.lease_registrations.contains(&identity.agent_id))
            .map(identity_snapshot)
            .collect::<Vec<_>>();
        registered_agents.sort_by(|left, right| left.agent_id.cmp(&right.agent_id));
        let presence = self
            .presence()
            .iter()
            .filter(|p| !self.lease_registrations.contains(&p.identity.agent_id))
            .map(presence_snapshot)
            .collect::<Vec<_>>();
        let mut subscriptions = self
            .subscriptions
            .values()
            .filter(|cursor| !self.lease_registrations.contains(&cursor.recipient))
            .map(cursor_snapshot)
            .collect::<Vec<_>>();
        subscriptions.sort_by(|left, right| left.recipient.cmp(&right.recipient));
        let mut retired_delivery_floors = self
            .retired_delivery_floors
            .values()
            .filter(|floor| !self.registered.contains_key(&floor.identity.agent_id))
            .map(|floor| MessageRetiredDeliveryFloorSnapshot {
                identity: identity_snapshot(&floor.identity),
                last_sequence: floor.last_sequence,
                fresh_sender_versions: floor
                    .fresh_sender_versions
                    .as_ref()
                    .map(|versions| versions.iter().map(identity_snapshot).collect()),
            })
            .collect::<Vec<_>>();
        retired_delivery_floors
            .sort_by(|left, right| left.identity.agent_id.cmp(&right.identity.agent_id));
        let retained_messages = self
            .queue
            .iter()
            .map(|queued| self.queued_snapshot(queued))
            .collect::<Result<Vec<_>>>()?;
        let mut accepted_messages = self
            .accepted_messages
            .values()
            .map(accepted_message_snapshot)
            .collect::<Result<Vec<_>>>()?;
        accepted_messages.sort_by(|left, right| left.envelope.id.cmp(&right.envelope.id));

        Ok(MessageServiceSnapshot {
            storage_snapshot: None,
            protocol: MMP_PROTOCOL.to_string(),
            schema_version: 11,
            sender_provenance: Some(super::sender_provenance::capture(self)),
            next_sequence: self.next_sequence,
            retention_messages: self.retention_messages,
            retention_bytes: self.retention_bytes,
            registered_agents,
            registration_floors: Some({
                let mut floors = self
                    .registration_floors
                    .iter()
                    .filter(|(id, _)| !self.lease_registrations.contains(*id))
                    .map(|(id, floor)| MessageRecipientBindingSnapshot {
                        recipient: id.to_string(),
                        registered_after_sequence: *floor,
                    })
                    .collect::<Vec<_>>();
                floors.sort_by(|a, b| a.recipient.cmp(&b.recipient));
                floors
            }),
            presence,
            subscriptions,
            retired_delivery_floors,
            retained_messages,
            custody_messages: Some({
                let replay = self
                    .queue
                    .iter()
                    .map(|row| row.sequence)
                    .collect::<HashSet<_>>();
                let mut rows = self
                    .pending
                    .values()
                    .filter(|row| !replay.contains(&row.sequence))
                    .map(|row| self.queued_snapshot(row))
                    .collect::<Result<Vec<_>>>()?;
                rows.sort_by_key(|row| row.sequence);
                rows
            }),
            accepted_messages,
        })
    }

    /// Rebuilds validated local message state under production custody ceilings.
    /// Narrowed destinations must use `from_snapshot_state_with_pending_limits`:
    /// snapshots contain delivery facts, never authority to select a policy.
    pub fn from_snapshot_state(snapshot: &MessageServiceSnapshot) -> Result<Self> {
        Self::from_snapshot_state_with_pending_limits(snapshot, PendingDeliveryLimits::default())
    }

    /// Restores generic non-custodial snapshot history for an ephemeral runtime.
    /// Unacknowledged recipient obligations are not recreated, because a process
    /// without the original acceptance ledger cannot deliver them safely. The
    /// snapshot stays truthful: recipient slots remain unacknowledged and the
    /// original offered/retained records can round-trip validation unchanged.
    pub fn from_snapshot_state_for_ephemeral_restore(
        snapshot: &MessageServiceSnapshot,
    ) -> Result<Self> {
        Self::from_snapshot_state_inner(snapshot, PendingDeliveryLimits::default(), false)
    }

    /// Restores delivery facts under explicitly supplied destination budgets.
    /// Invalid policy or over-cap custody (including legacy reconstruction)
    /// returns `InvalidArgs`; no accepted source is evicted to satisfy a limit.
    /// Other integrity/legacy-unknown failures retain their existing error kind.
    /// Policy is not serialized and cannot be enlarged by a snapshot field.
    pub fn from_snapshot_state_with_pending_limits(
        snapshot: &MessageServiceSnapshot,
        pending_limits: PendingDeliveryLimits,
    ) -> Result<Self> {
        Self::from_snapshot_state_inner(snapshot, pending_limits, true)
    }

    fn from_snapshot_state_inner(
        snapshot: &MessageServiceSnapshot,
        pending_limits: PendingDeliveryLimits,
        restore_pending_obligations: bool,
    ) -> Result<Self> {
        let pending_limits = pending_limits.validate()?;
        validate_message_service_snapshot(snapshot, pending_limits)?;
        let registration_floors = snapshot
            .registration_floors
            .as_deref()
            .unwrap_or(&[])
            .iter()
            .map(|binding| {
                Ok((
                    parse_opaque_id(&binding.recipient, "MMP recipient registration")?,
                    binding.registered_after_sequence,
                ))
            })
            .collect::<Result<HashMap<_, _>>>()?;
        let mut registered = HashMap::new();
        for identity in &snapshot.registered_agents {
            let identity = sender_identity_from_snapshot(identity, snapshot.schema_version)?;
            registered.insert(identity.agent_id.clone(), identity);
        }
        let mut presence = HashMap::new();
        for record in &snapshot.presence {
            let identity =
                sender_identity_from_snapshot(&record.identity, snapshot.schema_version)?;
            let status = parse_presence_status(&record.status)?;
            presence.insert(
                identity.agent_id.clone(),
                PresenceRecord {
                    identity,
                    status,
                    updated_at_ms: record.updated_at_ms,
                },
            );
        }
        let mut subscriptions = HashMap::new();
        let mut subscription_order = std::collections::BTreeMap::new();
        for cursor in &snapshot.subscriptions {
            let cursor = DeliveryCursor {
                recipient: parse_opaque_id(&cursor.recipient, "MMP delivery cursor recipient")?,
                last_sequence: cursor.last_sequence,
            };
            subscription_order.insert(
                cursor.recipient.as_str().to_string(),
                cursor.recipient.clone(),
            );
            subscriptions.insert(cursor.recipient.clone(), cursor);
        }
        let mut retired_delivery_floors = HashMap::new();
        for floor in &snapshot.retired_delivery_floors {
            if super::sender_provenance::redundant_legacy_floor(snapshot, floor) {
                continue;
            }
            let identity = sender_identity_from_snapshot(&floor.identity, snapshot.schema_version)?;
            let fresh_sender_versions = floor
                .fresh_sender_versions
                .as_ref()
                .map(|versions| {
                    versions
                        .iter()
                        .map(|version| {
                            sender_identity_from_snapshot(version, snapshot.schema_version)
                        })
                        .collect::<Result<Vec<_>>>()
                })
                .transpose()?;
            retired_delivery_floors.insert(
                identity.agent_id.clone(),
                RetiredDeliveryFloor {
                    identity,
                    last_sequence: floor.last_sequence,
                    fresh_sender_versions,
                },
            );
        }
        let mut queue = VecDeque::new();
        let mut pending = std::collections::BTreeMap::new();
        let mut ephemeral_retired_obligations = std::collections::HashSet::new();
        let mut retained_sources = HashMap::new();
        let mut queued_bytes = 0usize;
        let replay_sequences = snapshot
            .retained_messages
            .iter()
            .map(|row| row.sequence)
            .collect::<HashSet<_>>();
        for retained in snapshot.canonical_messages() {
            if snapshot.schema_version == 1 {
                continue;
            }
            let envelope = Arc::new(envelope_from_snapshot(
                &retained.envelope,
                snapshot.schema_version,
            )?);
            if replay_sequences.contains(&retained.sequence) {
                queued_bytes = queued_bytes.saturating_add(envelope.payload.len());
            }
            let acknowledged = retained
                .recipient_bindings
                .as_deref()
                .unwrap_or(&[])
                .iter()
                .map(|binding| {
                    if snapshot.schema_version >= 7 {
                        retained
                            .acknowledged_recipients
                            .as_deref()
                            .unwrap_or(&[])
                            .contains(&binding.recipient)
                    } else {
                        // Legacy offers plus a still-exact subscription prove an ACK;
                        // absent/retired cursor evidence remains conservatively pending.
                        registration_floors.iter().any(|(id, floor)| {
                            id.as_str() == binding.recipient
                                && *floor == binding.registered_after_sequence
                        }) && subscriptions.iter().any(|(id, cursor)| {
                            id.as_str() == binding.recipient
                                && cursor.last_sequence >= retained.sequence
                        }) && retained
                            .offered_recipients
                            .as_deref()
                            .unwrap_or(&[])
                            .iter()
                            .any(|offer| offer.recipient == binding.recipient)
                    }
                })
                .collect::<Vec<_>>();
            let terminal = if snapshot.schema_version >= 8 {
                retained.terminal_recipients.clone().unwrap_or_default()
            } else {
                vec![None; acknowledged.len()]
            };
            let retired_snapshot = if snapshot.schema_version >= 11 {
                retained
                    .ephemeral_retired_recipients
                    .as_deref()
                    .unwrap_or(&[])
            } else {
                &[]
            };
            let has_uncommitted = acknowledged
                .iter()
                .zip(&terminal)
                .any(|(ack, terminal)| !ack && !terminal.is_some_and(|terminal| terminal.released));
            let sender_registered_after_sequence = if snapshot.schema_version >= 8 {
                retained.sender_registered_after_sequence
            } else {
                // Only an interval still covering this occurrence proves the
                // original sender; retired/replaced legacy owners stay unknown.
                registration_floors
                    .iter()
                    .find(|(id, floor)| {
                        id.as_str() == retained.envelope.sender.agent_id
                            && **floor < retained.sequence
                    })
                    .map(|(_, floor)| *floor)
            };
            let queued = Arc::new(QueuedEnvelope {
                custody_clock: None,
                registration_bindings: None,
                native_bindings: None,
                native_input_protection: super::native_input::protection_slots(
                    retained.recipient_bindings.as_deref().unwrap_or(&[]).len(),
                ),
                sequence: retained.sequence,
                envelope: RetainedEnvelope::new(envelope),
                audience: audience_from_snapshot(retained.audience.as_ref())?,
                recipient_bindings: retained
                    .recipient_bindings
                    .as_deref()
                    .unwrap_or(&[])
                    .iter()
                    .map(|binding| {
                        Ok((
                            parse_opaque_id(&binding.recipient, "MMP accepted recipient")?,
                            binding.registered_after_sequence,
                        ))
                    })
                    .collect::<Result<Vec<_>>>()?,
                accepted_at_ms: retained.accepted_at_ms,
                offered_at_ms: std::sync::Mutex::new(super::offers::offers_from_snapshot(retained)),
                acknowledged: std::sync::Mutex::new(acknowledged),
                terminal: std::sync::Mutex::new(terminal),
                sender_registered_after_sequence,
                horizon_observed_at_ms: std::sync::Mutex::new(None),
                ack_expiry_observed_at_ms: std::sync::Mutex::new(
                    retained.ack_expiry_observed_at_ms,
                ),
            });
            retained_sources.insert(queued.envelope.id.clone(), queued.clone());
            if has_uncommitted {
                pending.insert(queued.sequence, queued.clone());
            }
            if !restore_pending_obligations || !retired_snapshot.is_empty() {
                let acknowledged = queued.acknowledged.lock().map_err(|_| {
                    MessageError::invalid_state("MMP commit evidence is unavailable")
                })?;
                let terminal = queued.terminal.lock().map_err(|_| {
                    MessageError::invalid_state("MMP terminal evidence is unavailable")
                })?;
                for ((recipient, _), (acknowledged, terminal)) in queued
                    .recipient_bindings
                    .iter()
                    .zip(acknowledged.iter().zip(terminal.iter()))
                {
                    let explicitly_retired =
                        retired_snapshot.iter().any(|id| id == recipient.as_str());
                    if explicitly_retired
                        || (!restore_pending_obligations && !*acknowledged && terminal.is_none())
                    {
                        ephemeral_retired_obligations.insert((recipient.clone(), queued.sequence));
                    }
                }
            }
            if replay_sequences.contains(&queued.sequence) {
                queue.push_back(queued);
            }
        }
        let mut accepted_messages = HashMap::new();
        for accepted in &snapshot.accepted_messages {
            if snapshot.schema_version == 1 {
                continue;
            }
            // Cross-record validation above proves a unique exact source.
            // Never reconstruct an independent receipt payload as a fallback.
            let source = retained_sources
                .get(&accepted.envelope.id)
                .cloned()
                .ok_or_else(|| {
                    MessageError::invalid_args("snapshot MMP accepted source is unavailable")
                })?;
            let delivery = Delivery {
                accepted: accepted.delivery.accepted,
                message_id: accepted.delivery.message_id.clone(),
                sequence: accepted.delivery.sequence,
                queued_recipients: accepted.delivery.queued_recipients,
                status: parse_delivery_status(&accepted.delivery.status)?,
            };
            accepted_messages.insert(
                source.envelope.id.clone(),
                AcceptedMessage {
                    storage_scope: None,
                    source,
                    delivery,
                },
            );
        }

        // Retained senders and direct recipients still own canonical evidence.
        // Recipient-only raw identities deliberately leave no authored floor;
        // reserve their IDs from bounded mail, without reviving registrations
        // or keeping independent tombstones after that mail has evicted.
        let recipient_ids = queue
            .iter()
            .chain(pending.values())
            .filter_map(|queued| match &queued.envelope.recipient {
                Recipient::Agent(agent_id) => Some(agent_id),
                _ => None,
            });
        let bound_recipient_ids = queue
            .iter()
            .chain(pending.values())
            .flat_map(|queued| queued.recipient_bindings.iter().map(|(id, _)| id));
        let ids = IdFactory::after_existing_ids(
            registered
                .keys()
                .chain(retired_delivery_floors.keys())
                .chain(bound_recipient_ids)
                .chain(recipient_ids),
        );
        let registration_tokens = registered
            .keys()
            .map(|id| (id.clone(), Arc::new(RegistrationIdentity::default())))
            .collect();
        let mut service = Self {
            admission: None,
            acknowledgement: None,
            terminal_commit: None,
            ids,
            registered,
            registration_floors: if snapshot.schema_version >= 5 {
                registration_floors
            } else {
                snapshot
                    .registered_agents
                    .iter()
                    .map(|identity| {
                        Ok((
                            parse_opaque_id(&identity.agent_id, "MMP registration")?,
                            snapshot.next_sequence - 1,
                        ))
                    })
                    .collect::<Result<HashMap<_, _>>>()?
            },
            presence,
            subscriptions,
            retired_delivery_floors,
            accepted_messages,
            queue,
            pending,
            ephemeral_retired_obligations,
            pending_release_generation: 0,
            reserve_dependency_capacity: false,
            pending_limits,
            storage_custody: None,
            queued_by_sequence: Default::default(),
            queued_by_recipient: HashMap::new(),
            subscription_order,
            fanout_after_recipient: None,
            fanout_diagnostics: MessageFanoutDiagnostics::default(),
            acceptance_runtime: Arc::new(()),
            registration_tokens,
            lease_registrations: HashSet::new(),
            native_bindings: Default::default(),
            acceptance_history_through: snapshot.next_sequence - 1,
            acceptance_reply_watch: HashMap::new(),
            native_recovery_available: false,
            next_sequence: snapshot.next_sequence,
            retention_messages: snapshot.retention_messages,
            retention_bytes: snapshot.retention_bytes,
            queued_bytes,
        };
        service.rebuild_queue_indexes();
        service.prune_accepted_messages_to_retained_queue();
        service.prune_retired_delivery_floors();
        if snapshot.schema_version < 7 {
            // Legacy snapshots cannot bypass new custody bounds. Reconstruct
            // only provable retained source; pre-upgrade evicted mail is unknown.
            let reconstructed = service.snapshot_state()?;
            super::pending::validate_pending_snapshot(&reconstructed, pending_limits)?;
            super::auxiliary::validate_auxiliary_snapshot(&reconstructed, pending_limits)?;
        }
        Ok(service)
    }
}
