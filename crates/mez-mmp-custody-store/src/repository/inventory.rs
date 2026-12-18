//! Bounded descriptive inventory of the private MMP custody projection.
//!
//! A single SQLite snapshot covers the entire key scan and every acceptance or
//! ACK source read. Results contain only verified storage references, not live
//! registrations, native commits, cursors or a restored mailbox. Strict inventory
//! rejects unfinished stages. A separate restart inspection can quarantine one
//! bounded unfinished stage while validating every other row in that snapshot;
//! neither result authorizes cleanup, identity restoration or delivery.

use mez_agent::messaging::MessageAcceptanceDecodeLimits;

use super::*;

/// Ceiling on retained inventory metadata, independent of streamed payloads.
const MAX_INVENTORY_METADATA: usize = 8 * 1024 * 1024;
/// Per-reference charges include conservative vector capacity and index overhead.
const OCCURRENCE_CHARGE: usize = 256;
const ACK_CHARGE: usize = 256;
const ABORT_CHARGE: usize = 64;

/// One committed original identified by verified storage bytes, not live rights.
pub struct StoredOccurrenceRef {
    /// Original canonical sequence; gaps can be valid cancelled reservations.
    pub sequence: u64,
    /// Full committed source digest, not a process or registration capability.
    pub digest: [u8; 32],
    /// Exact encoded source size; payload remains cold on disk.
    #[cfg_attr(not(any(test, feature = "test-support")), allow(dead_code))]
    pub encoded_bytes: usize,
    /// Original captured recipient count, without resolving current membership.
    pub recipient_count: usize,
    /// A sealed non-native, fully acknowledged original has no retained body.
    pub retired: bool,
}

/// Complete descriptive snapshot; its allocation identity is not authority.
pub struct CustodyInventory {
    /// Store allocation observed inside the snapshot.
    pub store_id: Vec<u8>,
    /// Store generation observed with all inventoried records.
    pub generation: u64,
    /// Highest acceptance or native-registration floor reserved transactionally.
    pub sequence_watermark: u64,
    /// False for v1 migration, whose earlier removed history cannot be proven.
    pub watermark_origin_trusted: bool,
    /// Fully verified original acceptance references in sequence order.
    pub occurrences: Vec<StoredOccurrenceRef>,
    /// Content-addressed ACK keys verified against their exact sources.
    pub acknowledgement_keys: Vec<String>,
    /// Source-bound strict-expiry records, never restored owner capabilities.
    pub expiry_keys: Vec<String>,
    /// Exact source-bound retired native slots, linked to original b1/o1 facts.
    pub retirement_keys: Vec<String>,
    /// Original terminal horizon release references, never sender authority.
    pub release_keys: Vec<String>,
    /// Original canonical-proof-qualified consumed outcome references.
    pub consumption_keys: Vec<String>,
    /// Verified native registration observations, never live endpoint authority.
    pub native_continuity_keys: Vec<String>,
    /// Immutable guarded namespace/epoch provenance, never retirement authority.
    pub native_lifetime_keys: Vec<String>,
    /// Explicit original namespace ends; no source-slot disposition by themselves.
    pub registration_end_keys: Vec<String>,
    /// Fully cleaned abort sequences, never accepted messages.
    pub aborted_sequences: Vec<u64>,
    /// Logical charge already retained by this inventory, shared with its fold.
    pub(super) retained_metadata: usize,
}

/// A quarantined, unresolved occurrence, never an acceptance or cleanup right.
#[cfg_attr(not(test), allow(dead_code))] // Dormant restart repair input.
pub enum PendingCustodyRef {
    /// Private original stage with a verified dense source prefix.
    Unfinished {
        /// Original namespace sequence, without a live allocator right.
        sequence: u64,
        /// Declared encoded source size, not a materialized payload.
        encoded_bytes: usize,
        /// Checksum-validated consecutive source chunks currently present.
        present_chunks: usize,
        /// Chunks needed for the complete declared source.
        total_chunks: usize,
    },
    /// Partially cleaned v2 abort with verified remaining prefix and last batch.
    Aborting {
        /// Original namespace sequence, without a live allocator right.
        sequence: u64,
        /// Encoded source size retained by the abort descriptor.
        encoded_bytes: usize,
        /// Checksum-validated consecutive source chunks currently present.
        present_chunks: usize,
        /// Chunks present when the abort was declared.
        total_chunks: usize,
    },
}

/// Complete descriptive snapshot with one optional quarantined occurrence.
#[cfg_attr(not(test), allow(dead_code))] // Dormant restart repair input.
pub(crate) struct RestartInventory {
    /// All fully verified accepted, acknowledged and finalized-abort references.
    pub inventory: CustodyInventory,
    /// At most one validated unresolved projection, never a live right.
    pub pending: Option<PendingCustodyRef>,
}

/// Internal scan mode and quarantine, retained until the transaction commits.
struct PendingScan<'a> {
    /// Whether the caller requested a quarantined unresolved occurrence.
    enabled: bool,
    /// Sole unresolved projection found so far, if any.
    found: Option<PendingCustodyRef>,
    /// Bounded last-batch digest from the same store snapshot.
    batch: Vec<u8>,
    /// Streaming scans retain no reference index. The caller owns and charges
    /// its bounded private accumulator and all decoder scratch independently.
    visitor: Option<&'a mut InventoryVisitor<'a>>,
}

/// One validated descriptive record, borrowed only during a private scan.
/// A visitor must quarantine its output until the entire scan and transaction
/// succeed. Neither an entry nor the resulting position grants cleanup rights.
pub(super) enum CustodyInventoryEntry<'a> {
    Occurrence(StoredOccurrenceRef),
    Aborted(#[cfg_attr(not(test), allow(dead_code))] u64),
    Journal(CustodyJournalKind, &'a str),
}

/// Exhaustive journal classification shared by collected and streaming scans.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum CustodyJournalKind {
    Acknowledgement,
    Expiry,
    Retirement,
    Release,
    Consumption,
    NativeContinuity,
    NativeLifetime,
    RegistrationEnd,
    NativeInput,
    TerminalHandoff,
}

/// Small descriptive position from a fully validated streaming scan. No empty
/// reference vectors can be mistaken for evidence that the store has no mail.
pub(super) struct CustodyScanPosition {
    pub store_id: Vec<u8>,
    pub generation: u64,
    pub sequence_watermark: u64,
    pub watermark_origin_trusted: bool,
}

type InventoryVisitor<'a> = dyn FnMut(CustodyInventoryEntry<'_>) -> Result<()> + 'a;

/// One canonical occurrence namespace under the ordered store-key scan.
struct Group {
    sequence: u64,
    chunks: usize,
    stage: bool,
    commit: bool,
    retired: bool,
}

/// Recognized private row keys; no text from a row chooses a live recipient.
#[derive(Clone, Copy)]
enum Key<'a> {
    Chunk(u64, usize),
    Stage(u64),
    Commit(u64),
    Retired(u64),
    Acknowledgement(&'a str),
    Expiry(&'a str),
    Retirement(&'a str),
    Release(&'a str),
    Consumption(&'a str),
    NativeContinuity(&'a str),
    NativeLifetime(&'a str),
    RegistrationEnd(&'a str),
    NativeInput(&'a str),
    TerminalHandoff(&'a str),
}

impl MmpCustodyStore {
    /// Validates a bounded complete row inventory in one consistent snapshot.
    ///
    /// `limits` must cover the original admission policy. An uncommitted or
    /// partially cleaned stage is explicitly unavailable, not accepted mail or
    /// permission to delete it. The returned references remain descriptive:
    /// full journal folding, trusted original ownership, quotas and native input
    /// recovery must complete separately before any delivery is published.
    #[cfg(any(test, feature = "test-support"))]
    pub fn inventory_custody(
        &self,
        limits: MessageAcceptanceDecodeLimits,
    ) -> Result<CustodyInventory> {
        let transaction = self
            .connection
            .unchecked_transaction()
            .map_err(database_error)?;
        let inventory = self.inventory_in_snapshot(&transaction, limits)?;
        self.finish_transaction(transaction)?;
        Ok(inventory)
    }

    /// Inspects the complete store and quarantines at most one unresolved
    /// occurrence in the same snapshot. Returns no live or cleanup authority.
    #[cfg(test)]
    pub(crate) fn inspect_restart_inventory(
        &self,
        limits: MessageAcceptanceDecodeLimits,
    ) -> Result<RestartInventory> {
        let transaction = self
            .connection
            .unchecked_transaction()
            .map_err(database_error)?;
        let result = self.restart_inventory_in_snapshot(&transaction, limits)?;
        self.finish_transaction(transaction)?;
        Ok(result)
    }

    /// Validates restart inventory inside the caller's same-store transaction.
    /// Its descriptive result remains private until that transaction commits.
    #[cfg(test)]
    pub(in crate::repository) fn restart_inventory_in_snapshot(
        &self,
        transaction: &rusqlite::Transaction<'_>,
        limits: MessageAcceptanceDecodeLimits,
    ) -> Result<RestartInventory> {
        self.restart_inventory_with_metadata(transaction, limits, 0)
    }

    pub(super) fn restart_inventory_with_metadata(
        &self,
        transaction: &rusqlite::Transaction<'_>,
        limits: MessageAcceptanceDecodeLimits,
        metadata_base: usize,
    ) -> Result<RestartInventory> {
        let mut pending = PendingScan {
            enabled: true,
            found: None,
            batch: Vec::new(),
            visitor: None,
        };
        let inventory = self.scan_inventory(transaction, limits, &mut pending, metadata_base)?;
        Ok(RestartInventory {
            inventory,
            pending: pending.found,
        })
    }

    /// Scans and verifies the caller's exact same-store transaction snapshot.
    /// Its private result must not escape before that transaction commits.
    #[cfg(any(test, feature = "test-support"))]
    pub(in crate::repository) fn inventory_in_snapshot(
        &self,
        transaction: &rusqlite::Transaction<'_>,
        limits: MessageAcceptanceDecodeLimits,
    ) -> Result<CustodyInventory> {
        self.inventory_in_snapshot_with_metadata(transaction, limits, 0)
    }

    /// Reserves caller-owned recovery input and decode scratch under the same
    /// metadata ceiling before the inventory retains its first reference.
    pub(super) fn inventory_in_snapshot_with_metadata(
        &self,
        transaction: &rusqlite::Transaction<'_>,
        limits: MessageAcceptanceDecodeLimits,
        metadata_base: usize,
    ) -> Result<CustodyInventory> {
        let mut pending = PendingScan {
            enabled: false,
            found: None,
            batch: Vec::new(),
            visitor: None,
        };
        self.scan_inventory(transaction, limits, &mut pending, metadata_base)
    }

    /// Validates all settled rows without building source or journal indexes.
    /// The baseline must already charge the caller's bounded accumulator, row
    /// framing and decoder scratch. Visitors must have no external effects;
    /// their partial observations remain quarantined until this complete scan
    /// and its caller-owned same-store transaction both succeed. Unresolved
    /// stages, unknown rows and every existing integrity refusal stay errors.
    pub(super) fn visit_inventory_in_snapshot<'a>(
        &self,
        transaction: &rusqlite::Transaction<'_>,
        limits: MessageAcceptanceDecodeLimits,
        metadata_base: usize,
        visitor: &'a mut InventoryVisitor<'a>,
    ) -> Result<CustodyScanPosition> {
        let mut pending = PendingScan {
            enabled: false,
            found: None,
            batch: Vec::new(),
            visitor: Some(visitor),
        };
        let inventory = self.scan_inventory(transaction, limits, &mut pending, metadata_base)?;
        Ok(CustodyScanPosition {
            store_id: inventory.store_id,
            generation: inventory.generation,
            sequence_watermark: inventory.sequence_watermark,
            watermark_origin_trusted: inventory.watermark_origin_trusted,
        })
    }

    /// Performs the shared bounded scan under the caller's exact transaction.
    fn scan_inventory(
        &self,
        transaction: &rusqlite::Transaction<'_>,
        limits: MessageAcceptanceDecodeLimits,
        pending: &mut PendingScan<'_>,
        metadata_base: usize,
    ) -> Result<CustodyInventory> {
        let mut metadata = 0usize;
        charge(&mut metadata, metadata_base)?;
        if !std::ptr::eq(&self.connection, &**transaction) {
            return Err(invalid("snapshot belongs to another store"));
        }
        let state = self.checked_state(transaction)?;
        let generation =
            u64::try_from(state.generation).map_err(|_| invalid("invalid generation"))?;
        let store_id = self.store_id.clone();
        pending.batch = state.batch;
        // Even the generic store can add at most MAX_BATCH_RECORDS in one
        // generation. Updates and deletions cannot increase this lower bound.
        let row_count: i64 = transaction
            .query_row("SELECT COUNT(*) FROM records", [], |row| row.get(0))
            .map_err(database_error)?;
        let row_count = usize::try_from(row_count).map_err(|_| invalid("invalid row count"))?;
        let minimum_generation = u64::try_from(row_count.div_ceil(MAX_BATCH_RECORDS))
            .map_err(|_| invalid("row count overflow"))?;
        if row_count > self.limits.records || generation < minimum_generation {
            return Err(invalid("generation cannot account for stored rows"));
        }
        let mut inventory = CustodyInventory {
            store_id,
            generation,
            sequence_watermark: state.watermark,
            watermark_origin_trusted: state.watermark_origin_trusted,
            occurrences: Vec::new(),
            acknowledgement_keys: Vec::new(),
            expiry_keys: Vec::new(),
            retirement_keys: Vec::new(),
            release_keys: Vec::new(),
            consumption_keys: Vec::new(),
            native_continuity_keys: Vec::new(),
            native_lifetime_keys: Vec::new(),
            registration_end_keys: Vec::new(),
            aborted_sequences: Vec::new(),
            retained_metadata: 0,
        };
        let mut group: Option<Group> = None;
        let mut seen_rows = 0usize;
        {
            let mut statement = transaction.prepare(
                "SELECT CASE WHEN length(CAST(key AS BLOB))<=256 THEN key ELSE NULL END FROM records ORDER BY key COLLATE BINARY"
            ).map_err(database_error)?;
            let mut rows = statement.query([]).map_err(database_error)?;
            while let Some(row) = rows.next().map_err(database_error)? {
                seen_rows = seen_rows
                    .checked_add(1)
                    .ok_or_else(|| invalid("row count overflow"))?;
                if seen_rows > self.limits.records {
                    return Err(invalid("row count exceeds policy"));
                }
                let key: Option<String> = row.get(0).map_err(database_error)?;
                let key = key.ok_or_else(|| invalid("row key exceeds policy"))?;
                match parse_key(&key)? {
                    Key::Release(key) => {
                        if let Some(previous) = group.take() {
                            self.finish_inventory_group(
                                transaction,
                                previous,
                                limits,
                                &mut metadata,
                                &mut inventory,
                                pending,
                            )?;
                        }
                        self.read_stored_release_in_snapshot(transaction, key, limits)?;
                        if pending.visitor.is_none() {
                            charge(&mut metadata, ACK_CHARGE)?;
                            inventory
                                .release_keys
                                .try_reserve(1)
                                .map_err(|_| invalid("release inventory capacity"))?;
                            inventory.release_keys.push(key.to_owned());
                        }
                    }
                    Key::Consumption(key) => {
                        if let Some(previous) = group.take() {
                            self.finish_inventory_group(
                                transaction,
                                previous,
                                limits,
                                &mut metadata,
                                &mut inventory,
                                pending,
                            )?;
                        }
                        self.read_stored_consumption_in_snapshot(transaction, key, limits)?;
                        if pending.visitor.is_none() {
                            charge(&mut metadata, ACK_CHARGE)?;
                            inventory
                                .consumption_keys
                                .try_reserve(1)
                                .map_err(|_| invalid("release inventory capacity"))?;
                            inventory.consumption_keys.push(key.to_owned());
                        }
                    }
                    Key::Expiry(key) => {
                        if let Some(previous) = group.take() {
                            self.finish_inventory_group(
                                transaction,
                                previous,
                                limits,
                                &mut metadata,
                                &mut inventory,
                                pending,
                            )?;
                        }
                        self.read_stored_expiry_in_snapshot(transaction, key, limits)?;
                        if pending.visitor.is_none() {
                            charge(&mut metadata, ACK_CHARGE)?;
                            inventory
                                .expiry_keys
                                .try_reserve(1)
                                .map_err(|_| invalid("expiry inventory capacity"))?;
                            inventory.expiry_keys.push(key.to_owned());
                        }
                    }
                    Key::NativeInput(key) => {
                        if let Some(previous) = group.take() {
                            self.finish_inventory_group(
                                transaction,
                                previous,
                                limits,
                                &mut metadata,
                                &mut inventory,
                                pending,
                            )?;
                        }
                        let journal = self
                            .read_native_input_in_snapshot(transaction, key, limits)?
                            .ok_or_else(|| invalid("native input journal is missing"))?;
                        if self.retired_source_has_terminals(
                            transaction,
                            journal.original_sequence(),
                        )? {
                            return Err(invalid("retired terminal source has native input"));
                        }
                        let other = if let Some(rest) = key.strip_prefix("p1:") {
                            format!("c1:{rest}")
                        } else {
                            format!("p1:{}", &key[3..])
                        };
                        if self.read(&other)?.is_some() {
                            return Err(invalid("native input has two journal phases"));
                        }
                        if pending.visitor.is_none() {
                            charge(&mut metadata, ACK_CHARGE)?;
                        }
                    }
                    Key::TerminalHandoff(key) => {
                        if let Some(previous) = group.take() {
                            self.finish_inventory_group(
                                transaction,
                                previous,
                                limits,
                                &mut metadata,
                                &mut inventory,
                                pending,
                            )?;
                        }
                        let journal = self
                            .read_handoff_in_snapshot(transaction, key, limits)?
                            .ok_or_else(|| invalid("terminal handoff journal is missing"))?;
                        if self.retired_source_has_terminals(
                            transaction,
                            journal.original_sequence(),
                        )? {
                            return Err(invalid("retired terminal source has native handoff"));
                        }
                        let other = if let Some(rest) = key.strip_prefix("u1:") {
                            format!("h1:{rest}")
                        } else {
                            format!("u1:{}", &key[3..])
                        };
                        if self.read(&other)?.is_some() {
                            return Err(invalid("terminal handoff has two journal phases"));
                        }
                        if pending.visitor.is_none() {
                            charge(&mut metadata, ACK_CHARGE)?;
                        }
                    }
                    Key::Retirement(key) => {
                        if let Some(previous) = group.take() {
                            self.finish_inventory_group(
                                transaction,
                                previous,
                                limits,
                                &mut metadata,
                                &mut inventory,
                                pending,
                            )?;
                        }
                        self.read_stored_retirement_in_snapshot(transaction, key, limits)?;
                        if pending.visitor.is_none() {
                            charge(&mut metadata, ACK_CHARGE)?;
                            inventory
                                .retirement_keys
                                .try_reserve(1)
                                .map_err(|_| invalid("retirement inventory allocation failed"))?;
                            inventory.retirement_keys.push(key.to_string());
                        }
                    }
                    Key::RegistrationEnd(key) => {
                        if let Some(previous) = group.take() {
                            self.finish_inventory_group(
                                transaction,
                                previous,
                                limits,
                                &mut metadata,
                                &mut inventory,
                                pending,
                            )?;
                        }
                        self.read_registration_end_in_snapshot(transaction, key)?
                            .ok_or_else(|| invalid("registration end record is missing"))?;
                        if pending.visitor.is_none() {
                            charge(&mut metadata, ACK_CHARGE)?;
                            inventory
                                .registration_end_keys
                                .try_reserve(1)
                                .map_err(|_| {
                                    invalid("registration end inventory allocation failed")
                                })?;
                            inventory.registration_end_keys.push(key.to_string());
                        }
                    }
                    Key::NativeLifetime(key) => {
                        if let Some(previous) = group.take() {
                            self.finish_inventory_group(
                                transaction,
                                previous,
                                limits,
                                &mut metadata,
                                &mut inventory,
                                pending,
                            )?;
                        }
                        self.read_native_lifetime_in_snapshot(transaction, key)?
                            .ok_or_else(|| invalid("native lifetime record is missing"))?;
                        if pending.visitor.is_none() {
                            charge(&mut metadata, ACK_CHARGE)?;
                            inventory.native_lifetime_keys.try_reserve(1).map_err(|_| {
                                invalid("native lifetime inventory allocation failed")
                            })?;
                            inventory.native_lifetime_keys.push(key.to_string());
                        }
                    }
                    Key::NativeContinuity(key) => {
                        if let Some(previous) = group.take() {
                            self.finish_inventory_group(
                                transaction,
                                previous,
                                limits,
                                &mut metadata,
                                &mut inventory,
                                pending,
                            )?;
                        }
                        self.read_native_continuity_in_snapshot(transaction, key)?
                            .ok_or_else(|| invalid("native continuity record is missing"))?;
                        if pending.visitor.is_none() {
                            charge(&mut metadata, ACK_CHARGE)?;
                            inventory
                                .native_continuity_keys
                                .try_reserve(1)
                                .map_err(|_| invalid("native inventory allocation failed"))?;
                            inventory.native_continuity_keys.push(key.to_string());
                        }
                    }
                    Key::Acknowledgement(key) => {
                        if let Some(previous) = group.take() {
                            self.finish_inventory_group(
                                transaction,
                                previous,
                                limits,
                                &mut metadata,
                                &mut inventory,
                                pending,
                            )?;
                        }
                        // Validate every ACK and all exact source/binding evidence
                        // before retaining a compact key, not the ACK's payloads.
                        let _ =
                            self.read_stored_acknowledgement_in_snapshot(transaction, key, limits)?;
                        if pending.visitor.is_none() {
                            charge(&mut metadata, ACK_CHARGE)?;
                            inventory
                                .acknowledgement_keys
                                .try_reserve(1)
                                .map_err(|_| invalid("inventory allocation failed"))?;
                            let mut owned = String::new();
                            owned
                                .try_reserve_exact(key.len())
                                .map_err(|_| invalid("inventory allocation failed"))?;
                            owned.push_str(key);
                            inventory.acknowledgement_keys.push(owned);
                        }
                    }
                    item => {
                        let sequence = match item {
                            Key::Chunk(sequence, _)
                            | Key::Stage(sequence)
                            | Key::Commit(sequence)
                            | Key::Retired(sequence) => sequence,
                            Key::Acknowledgement(_)
                            | Key::Expiry(_)
                            | Key::Retirement(_)
                            | Key::Release(_)
                            | Key::Consumption(_)
                            | Key::NativeContinuity(_)
                            | Key::NativeLifetime(_)
                            | Key::RegistrationEnd(_)
                            | Key::NativeInput(_)
                            | Key::TerminalHandoff(_) => {
                                return Err(invalid("unexpected acknowledgment key"));
                            }
                        };
                        if group
                            .as_ref()
                            .is_some_and(|current| current.sequence != sequence)
                        {
                            let previous = group
                                .take()
                                .ok_or_else(|| invalid("occurrence group disappeared"))?;
                            self.finish_inventory_group(
                                transaction,
                                previous,
                                limits,
                                &mut metadata,
                                &mut inventory,
                                pending,
                            )?;
                        }
                        let current = group.get_or_insert(Group {
                            sequence,
                            chunks: 0,
                            stage: false,
                            commit: false,
                            retired: false,
                        });
                        match item {
                            Key::Chunk(_, index)
                                if !current.retired
                                    && !current.stage
                                    && !current.commit
                                    && index == current.chunks =>
                            {
                                current.chunks = current
                                    .chunks
                                    .checked_add(1)
                                    .ok_or_else(|| invalid("chunk count overflow"))?
                            }
                            Key::Commit(_)
                                if !current.retired && !current.commit && !current.stage =>
                            {
                                current.commit = true
                            }
                            Key::Stage(_) if !current.retired && !current.stage => {
                                current.stage = true
                            }
                            Key::Retired(_)
                                if !current.retired
                                    && !current.stage
                                    && !current.commit
                                    && current.chunks == 0 =>
                            {
                                current.retired = true
                            }
                            _ => return Err(invalid("occurrence row ordering is invalid")),
                        }
                    }
                }
                if let Some(visitor) = &mut pending.visitor
                    && let Some(kind) = journal_kind(parse_key(&key)?)
                {
                    visitor(CustodyInventoryEntry::Journal(kind, &key))?;
                }
            }
        }
        if seen_rows != row_count {
            return Err(invalid("row count changed inside snapshot"));
        }
        if let Some(previous) = group {
            self.finish_inventory_group(
                transaction,
                previous,
                limits,
                &mut metadata,
                &mut inventory,
                pending,
            )?;
        }
        inventory.retained_metadata = metadata;
        Ok(inventory)
    }

    /// Checks one complete occurrence or a fully cleaned abort in the snapshot.
    fn finish_inventory_group(
        &self,
        transaction: &rusqlite::Transaction<'_>,
        group: Group,
        limits: MessageAcceptanceDecodeLimits,
        metadata: &mut usize,
        inventory: &mut CustodyInventory,
        pending: &mut PendingScan<'_>,
    ) -> Result<()> {
        if group.sequence > inventory.sequence_watermark {
            return Err(invalid("occurrence exceeds sequence watermark"));
        }
        if !group.stage && !group.retired {
            return Err(invalid("occurrence stage is missing"));
        }
        if group.commit || group.retired {
            let (source, digest, encoded_bytes) =
                self.read_accepted_metadata_in_snapshot(transaction, group.sequence, limits)?;
            if (!group.retired && group.chunks != encoded_bytes.div_ceil(64 * 1024))
                || (group.retired && (group.chunks != 0 || group.stage || group.commit))
            {
                return Err(invalid("occurrence chunks are incomplete or extra"));
            }
            let occurrence = StoredOccurrenceRef {
                sequence: group.sequence,
                digest,
                encoded_bytes,
                recipient_count: source.recipient_bindings().len(),
                retired: group.retired,
            };
            // No source decoder allocation overlaps a visitor's next read.
            drop(source);
            if let Some(visitor) = &mut pending.visitor {
                visitor(CustodyInventoryEntry::Occurrence(occurrence))?;
            } else {
                charge(metadata, OCCURRENCE_CHARGE)?;
                inventory
                    .occurrences
                    .try_reserve(1)
                    .map_err(|_| invalid("inventory allocation failed"))?;
                inventory.occurrences.push(occurrence);
            }
        } else {
            let stage_key = format!("a1:{:016x}:stage", group.sequence);
            let stage = read_record(transaction, &stage_key)?
                .ok_or_else(|| invalid("occurrence stage is missing"))?;
            if group.chunks == 0 && stage.starts_with(b"MMPABT02") {
                super::acceptance::validate_finalized_abort(
                    &stage,
                    group.sequence,
                    inventory.generation,
                    self.limits.logical_bytes,
                )?;
                if let Some(visitor) = &mut pending.visitor {
                    visitor(CustodyInventoryEntry::Aborted(group.sequence))?;
                } else {
                    charge(metadata, ABORT_CHARGE)?;
                    inventory
                        .aborted_sequences
                        .try_reserve(1)
                        .map_err(|_| invalid("inventory allocation failed"))?;
                    inventory.aborted_sequences.push(group.sequence);
                }
            } else {
                if !pending.enabled || pending.found.is_some() {
                    return Err(invalid("uncommitted occurrence requires reconciliation"));
                }
                let unresolved = if stage.starts_with(b"MMPABT02") {
                    let (encoded_bytes, total_chunks) = super::acceptance::inspect_partial_abort(
                        self,
                        transaction,
                        group.sequence,
                        inventory.generation,
                        &pending.batch,
                        group.chunks,
                        &stage,
                    )?;
                    PendingCustodyRef::Aborting {
                        sequence: group.sequence,
                        encoded_bytes,
                        present_chunks: group.chunks,
                        total_chunks,
                    }
                } else {
                    let source =
                        self.inspect_unfinished_in_snapshot(transaction, group.sequence)?;
                    if source.store_id != inventory.store_id
                        || source.generation != inventory.generation
                        || source.present_chunks != group.chunks
                    {
                        return Err(invalid("unfinished occurrence changed inside snapshot"));
                    }
                    PendingCustodyRef::Unfinished {
                        sequence: source.sequence,
                        encoded_bytes: source.encoded_bytes,
                        present_chunks: source.present_chunks,
                        total_chunks: source.total_chunks,
                    }
                };
                charge(metadata, OCCURRENCE_CHARGE)?;
                pending.found = Some(unresolved);
            }
        }
        Ok(())
    }
}

/// Classifies only an already parsed key; new key kinds must be handled here.
fn journal_kind(key: Key<'_>) -> Option<CustodyJournalKind> {
    use CustodyJournalKind as J;
    Some(match key {
        Key::Acknowledgement(_) => J::Acknowledgement,
        Key::Expiry(_) => J::Expiry,
        Key::Retirement(_) => J::Retirement,
        Key::Release(_) => J::Release,
        Key::Consumption(_) => J::Consumption,
        Key::NativeContinuity(_) => J::NativeContinuity,
        Key::NativeLifetime(_) => J::NativeLifetime,
        Key::RegistrationEnd(_) => J::RegistrationEnd,
        Key::NativeInput(_) => J::NativeInput,
        Key::TerminalHandoff(_) => J::TerminalHandoff,
        Key::Chunk(_, _) | Key::Stage(_) | Key::Commit(_) | Key::Retired(_) => return None,
    })
}

/// Parses only exact lowercase canonical internal keys and bounded indexes.
fn parse_key(key: &str) -> Result<Key<'_>> {
    if let Some(rest) = key.strip_prefix("a1:") {
        let (sequence, part) = rest
            .split_once(':')
            .ok_or_else(|| invalid("occurrence key is invalid"))?;
        let sequence = hexadecimal(sequence, 16)?;
        if sequence == 0 {
            return Err(invalid("occurrence sequence is zero"));
        }
        return match part {
            "stage" => Ok(Key::Stage(sequence)),
            "commit" => Ok(Key::Commit(sequence)),
            "retired" => Ok(Key::Retired(sequence)),
            _ => {
                let index = part
                    .strip_prefix("chunk:")
                    .ok_or_else(|| invalid("occurrence key is unknown"))?;
                let index = usize::try_from(hexadecimal(index, 8)?)
                    .map_err(|_| invalid("chunk index is invalid"))?;
                Ok(Key::Chunk(sequence, index))
            }
        };
    }
    if let Some(digest) = key.strip_prefix("d1:")
        && digest.len() == 64
        && digest
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    {
        return Ok(Key::Retirement(key));
    }
    if let Some(digest) = key.strip_prefix("r1:")
        && digest.len() == 64
        && digest
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    {
        return Ok(Key::Release(key));
    }
    if let Some(digest) = key.strip_prefix("t1:")
        && digest.len() == 64
        && digest
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    {
        return Ok(Key::Expiry(key));
    }
    if let Some(digest) = key.strip_prefix("k1:")
        && digest.len() == 64
        && digest
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    {
        return Ok(Key::Acknowledgement(key));
    }
    if let Some(digest) = key.strip_prefix("p1:").or_else(|| key.strip_prefix("c1:"))
        && digest.len() == 64
        && digest
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    {
        return Ok(Key::NativeInput(key));
    }
    if let Some(digest) = key.strip_prefix("u1:").or_else(|| key.strip_prefix("h1:"))
        && digest.len() == 64
        && digest
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    {
        return Ok(Key::TerminalHandoff(key));
    }
    if let Some(digest) = key.strip_prefix("s1:")
        && digest.len() == 64
        && digest
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    {
        return Ok(Key::Consumption(key));
    }
    if let Some(namespace) = key.strip_prefix("o1:")
        && namespace.len() == 32
        && namespace
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    {
        return Ok(Key::RegistrationEnd(key));
    }
    if let Some(digest) = key.strip_prefix("b1:")
        && digest.len() == 64
        && digest
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    {
        return Ok(Key::NativeLifetime(key));
    }
    if let Some(digest) = key.strip_prefix("n1:")
        && digest.len() == 64
        && digest
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    {
        return Ok(Key::NativeContinuity(key));
    }
    Err(invalid("unknown record key"))
}

/// Parses fixed-width canonical lowercase hexadecimal without intermediate data.
fn hexadecimal(value: &str, length: usize) -> Result<u64> {
    if value.len() != length
        || !value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    {
        return Err(invalid("hexadecimal key is invalid"));
    }
    u64::from_str_radix(value, 16).map_err(|_| invalid("hexadecimal key overflow"))
}

/// Charges retained references before growing any inventory container.
pub(super) fn charge(total: &mut usize, amount: usize) -> Result<()> {
    *total = total
        .checked_add(amount)
        .filter(|total| *total <= MAX_INVENTORY_METADATA)
        .ok_or_else(|| invalid("inventory metadata capacity"))?;
    Ok(())
}

/// Gives a bounded diagnostic without echoing stored values.
fn invalid(detail: &str) -> MezError {
    MezError::invalid_state(format!("MMP custody inventory {detail}"))
}

#[cfg(test)]
mod tests;
