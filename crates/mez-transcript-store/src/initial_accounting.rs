//! Immutable inherited raw accounting and its initial append publication.
//!
//! New child sequences do not create new occurrences. This payload travels with
//! the original exact append receipt; its namespace, complete row placement and
//! descriptive costs commit atomically before initial readiness. The immutable
//! marker distinguishes that proposal from equal bytes with different origins.
//! Later cache revisions remain descriptive and never grant replay authority.
//! Version two also owns the stable snapshot preceding the copied raw tail;
//! it contains no instructions and later physical carriers supersede it.

use super::{AgentTranscriptStore, TranscriptRowOrigins, TranscriptRowRecords};
use crate::{Result, TranscriptStoreError};
use mez_agent::{
    ContextBlockOccurrenceId, TranscriptEntry, TranscriptRole, transcript::TranscriptContextRecord,
};
use rusqlite::{OptionalExtension, params};
use serde::{Deserialize, Serialize};

/// Exact versioned accounting source owned by one initial child append.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InitialTranscriptRowAccounting {
    version: u32,
    namespace: ContextBlockOccurrenceId,
    origins: TranscriptRowOrigins,
    records: TranscriptRowRecords,
    /// Version-two baseline before child row one; None preserves genuine v1.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    stable: Option<Vec<mez_agent::StableContextBlockRecord>>,
}

impl InitialTranscriptRowAccounting {
    /// Allocates the future-row namespace once at the logical batch producer.
    /// Immutable clones/retries retain it; inherited rows keep their old IDs.
    pub fn new(origins: TranscriptRowOrigins, records: TranscriptRowRecords) -> Self {
        Self {
            version: 1,
            namespace: ContextBlockOccurrenceId::allocate(),
            origins,
            records,
            stable: None,
        }
    }

    /// Couples an original preceding-tail snapshot to this exact proposal.
    /// Empty snapshots retire claims; None means no inherited baseline exists.
    pub fn with_stable_records(
        mut self,
        stable: Option<Vec<mez_agent::StableContextBlockRecord>>,
    ) -> Result<Self> {
        self.version = if stable.is_some() { 2 } else { 1 };
        self.stable = stable;
        self.validate_format()?;
        Ok(self)
    }

    /// Borrows only descriptive original records, never instruction bytes.
    pub fn stable_records(&self) -> Option<&[mez_agent::StableContextBlockRecord]> {
        self.stable.as_deref()
    }

    /// Borrows original placements indexed by the child's actual row positions.
    pub fn origins(&self) -> &TranscriptRowOrigins {
        &self.origins
    }

    /// Borrows descriptive cost proposals; actual rendering validates reuse.
    pub fn records(&self) -> &TranscriptRowRecords {
        &self.records
    }

    /// Retains costs for the actual child rendering without allocating another
    /// proposal/namespace. Changed pane framing revises estimates, never IDs.
    pub fn with_rendered_records(
        mut self,
        records: Vec<(u64, mez_agent::ContextBlockRecord)>,
    ) -> Result<Self> {
        self.records.extend(records);
        self.validate_format()?;
        Ok(self)
    }

    /// Validates framing independently of current replay membership or rows.
    fn validate_format(&self) -> Result<()> {
        if !matches!(
            (self.version, self.stable.is_some()),
            (1, false) | (2, true)
        ) || self.origins.keys().any(|sequence| *sequence == 0)
        {
            return Err(TranscriptStoreError::invalid_state(
                "unsupported initial row accounting",
            ));
        }
        if let Some(stable) = &self.stable {
            // Match the existing typed snapshot's bounded metadata contract.
            if stable.len() > 1024 {
                return Err(TranscriptStoreError::invalid_state(
                    "oversized initial stable snapshot",
                ));
            }
            let mut slots = std::collections::BTreeSet::new();
            let mut occurrences = std::collections::BTreeSet::new();
            for slot in stable {
                slot.validate_format()?;
                if slot.slot_id().len() > 4096
                    || !slots.insert(slot.slot_id())
                    || !occurrences.insert(slot.occurrence_id())
                {
                    return Err(TranscriptStoreError::invalid_state(
                        "invalid initial stable snapshot",
                    ));
                }
            }
        }
        for (sequence, record) in &self.records {
            record.validate_format()?;
            if self.origins.get(sequence) != Some(&record.occurrence_id()) {
                return Err(TranscriptStoreError::conflict(
                    "initial row cost occurrence mismatch",
                ));
            }
        }
        Ok(())
    }

    /// Requires complete structural placement and the original authored IDs.
    /// Neither record costs nor matching text can replace row/receipt identity.
    pub fn validate(&self, rows: &[TranscriptEntry]) -> Result<()> {
        self.validate_format()?;
        if self.origins.len() != rows.len() || rows.first().is_some_and(|row| row.sequence != 1) {
            return Err(TranscriptStoreError::invalid_args(
                "initial row accounting requires complete initial rows",
            ));
        }
        for row in rows {
            let origin = self.origins.get(&row.sequence).ok_or_else(|| {
                TranscriptStoreError::invalid_state("initial transcript row origin is missing")
            })?;
            if row.role == TranscriptRole::System
                && let Some(record) =
                    TranscriptContextRecord::from_transcript_content(&row.content)?
                && record.record().occurrence_id() != *origin
            {
                return Err(TranscriptStoreError::conflict(
                    "initial authored row occurrence changed",
                ));
            }
        }
        Ok(())
    }
}

impl AgentTranscriptStore {
    /// Checks nonrepairable initial conflicts before any admission journal or
    /// global archive replay. Matching marker bytes do not justify replacing
    /// already-published placement. Missing costs and an incomplete required
    /// marker remain recoverable by their exact original receipt. Returns true
    /// only when that immutable proposal is already published. No schema,
    /// metadata marker, placement or cost writes occur in this preflight.
    pub(super) fn preflight_initial_row_accounting_locked(
        &self,
        conversation: &str,
        expected: Option<&InitialTranscriptRowAccounting>,
    ) -> Result<bool> {
        let current = self.initial_row_accounting_locked(conversation)?;
        if current
            .as_ref()
            .is_some_and(|current| Some(current) != expected)
        {
            return Err(TranscriptStoreError::conflict(
                "initial transcript row owner differs from existing authority",
            ));
        }
        let Some(expected) = expected else {
            return Ok(false);
        };
        if !self
            .root
            .join(conversation)
            .join("row-origins.sqlite3")
            .exists()
        {
            return Ok(false);
        }
        let connection = self.open_row_origins_locked(conversation)?;
        let version: u32 = connection.query_row("PRAGMA user_version", [], |row| row.get(0))?;
        let (costs, inheritance): (bool, bool) = connection.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='row_costs'),
                    EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='initial_inheritance')",
            [], |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        if (version == 1 && costs) || (version < 3 && inheritance) || (version >= 2 && !costs) {
            return Err(TranscriptStoreError::invalid_state(
                "initial row accounting schema conflicts with its version",
            ));
        }
        drop(connection.prepare("SELECT sequence, origin FROM origins LIMIT 0")?);
        if current.is_some() {
            let mut select =
                connection.prepare_cached("SELECT origin FROM origins WHERE sequence=?1")?;
            for (sequence, origin) in &expected.origins {
                let actual: Option<String> = select
                    .query_row([sequence.to_string()], |row| row.get(0))
                    .optional()?;
                if actual != Some(String::from(*origin)) {
                    return Err(TranscriptStoreError::conflict(
                        "committed initial row placement changed",
                    ));
                }
            }
        }
        if version >= 2 {
            drop(connection.prepare("SELECT origin, record FROM row_costs LIMIT 0")?);
            drop(connection);
            // Known formats validate without migration or publication. An absent
            // cache entry is repairable; malformed/foreign/future entries are not.
            self.transcript_row_records_locked(conversation, &expected.origins)?;
        }
        Ok(current.is_some())
    }

    /// Reads an existing immutable marker without creating/migrating anything
    /// during admission preflight. Older projection formats have no such owner.
    pub(super) fn initial_row_accounting_locked(
        &self,
        conversation: &str,
    ) -> Result<Option<InitialTranscriptRowAccounting>> {
        if !self
            .root
            .join(conversation)
            .join("row-origins.sqlite3")
            .exists()
        {
            return Ok(None);
        }
        let connection = self.open_row_origins_locked(conversation)?;
        let version: u32 = connection.query_row("PRAGMA user_version", [], |row| row.get(0))?;
        if version < 3 {
            return Ok(None);
        }
        if version >= 4 {
            let required: bool = connection.query_row(
                "SELECT initial_required FROM row_digest_meta WHERE singleton=1",
                [],
                |row| row.get(0),
            )?;
            if !required {
                return Ok(None);
            }
        }
        let encoded: Option<String> = connection
            .query_row(
                "SELECT payload FROM initial_inheritance WHERE singleton=1",
                [],
                |row| row.get(0),
            )
            .optional()?;
        if encoded.is_none() {
            return Err(TranscriptStoreError::invalid_state(
                "required initial row accounting marker is missing",
            ));
        }
        encoded
            .map(|encoded| {
                let payload: InitialTranscriptRowAccounting = serde_json::from_str(&encoded)
                    .map_err(|_| {
                        TranscriptStoreError::invalid_state("invalid initial row accounting marker")
                    })?;
                payload.validate_format()?;
                Ok(payload)
            })
            .transpose()
    }

    /// Installs only the exact receipt-owned initial proposal. Mapping, future
    /// namespace, missing initial costs and immutable marker share one SQLite
    /// transaction. Retrying never overwrites a valid later rendering cache.
    pub(super) fn publish_initial_row_accounting_locked(
        &self,
        conversation: &str,
        rows: &[TranscriptEntry],
        payload: &InitialTranscriptRowAccounting,
    ) -> Result<()> {
        self.publish_initial_accounting_locked(conversation, rows, payload, None)
    }

    /// Publishes a child's actual initial rows, original accounting and
    /// full row/execution images in one SQL transaction. The caller has synced
    /// these exact rows under its initial receipt or saved-fork generation and
    /// conversation lease. It never acknowledges the parent's ordinary append.
    pub(super) fn publish_initial_copy_accounting_locked(
        &self,
        batch: &super::TranscriptAppendBatch,
    ) -> Result<()> {
        let payload = batch.initial_row_accounting().ok_or_else(|| {
            TranscriptStoreError::invalid_state("initial copy row accounting is missing")
        })?;
        self.publish_initial_accounting_locked(
            batch.conversation_id(),
            batch.entries(),
            payload,
            Some(batch),
        )
    }

    /// Direct legacy copy proposals retain their original absence of index
    /// proof. Actual initial receipts supply exact row images, including raw
    /// children before their first head. Lookup never backfills old images.
    fn publish_initial_accounting_locked(
        &self,
        conversation: &str,
        rows: &[TranscriptEntry],
        payload: &InitialTranscriptRowAccounting,
        receipt: Option<&super::TranscriptAppendBatch>,
    ) -> Result<()> {
        payload.validate(rows)?;
        let existing = self.initial_row_accounting_locked(conversation)?;
        if existing.as_ref().is_some_and(|current| current != payload) {
            return Err(TranscriptStoreError::conflict(
                "initial transcript row owner changed",
            ));
        }
        if existing.is_some()
            && self.transcript_row_origins_locked(conversation, rows)? != payload.origins
        {
            return Err(TranscriptStoreError::conflict(
                "committed initial row placement changed",
            ));
        }
        // Accounting-only migration establishes the cost table before schema3.
        let costs = self.transcript_row_records_locked(conversation, &payload.origins)?;
        let mut connection = self.open_row_origins_locked(conversation)?;
        let transaction = connection.transaction()?;
        let version: u32 = transaction.query_row("PRAGMA user_version", [], |row| row.get(0))?;
        if version < 3 {
            if version == 1 {
                transaction.execute(
                    "CREATE TABLE row_costs (origin TEXT PRIMARY KEY, record TEXT NOT NULL)",
                    [],
                )?;
            }
            transaction.execute_batch(
                "CREATE TABLE initial_inheritance (singleton INTEGER PRIMARY KEY CHECK(singleton=1), payload TEXT NOT NULL);
                 PRAGMA user_version=3;",
            )?;
        }
        if existing.is_none() {
            transaction.execute("DELETE FROM origins", [])?;
            super::row_origins::forget_row_digests(&transaction, None)?;
            for (sequence, origin) in &payload.origins {
                transaction.execute(
                    "INSERT INTO origins VALUES (?1, ?2)",
                    params![sequence.to_string(), String::from(*origin)],
                )?;
            }
            transaction.execute(
                "UPDATE origin_meta SET namespace=?1 WHERE singleton=1",
                [String::from(payload.namespace)],
            )?;
            let encoded = serde_json::to_string(payload).map_err(|_| {
                TranscriptStoreError::invalid_state("initial row accounting encode failed")
            })?;
            transaction.execute("INSERT INTO initial_inheritance VALUES (1, ?1)", [encoded])?;
            if version >= 4 {
                transaction.execute(
                    "UPDATE row_digest_meta SET initial_required=1 WHERE singleton=1",
                    [],
                )?;
            }
        }
        for (sequence, record) in &payload.records {
            if !costs.contains_key(sequence) {
                let encoded = serde_json::to_string(record).map_err(|_| {
                    TranscriptStoreError::invalid_state("initial row cost encode failed")
                })?;
                transaction.execute(
                    "INSERT INTO row_costs VALUES (?1, ?2) ON CONFLICT(origin) DO NOTHING",
                    params![String::from(record.occurrence_id()), encoded],
                )?;
            }
        }
        if let Some(batch) = receipt {
            self.publish_row_digests_in_transaction(&transaction, batch)?;
        }
        transaction.commit()?;
        self.require_row_origins_locked(conversation)
    }

    /// Requires the original complete identity marker and durable accounting
    /// before initial receipt retirement. Costs may have a newer valid rendering
    /// revision; their original occurrence must still be present and formatted.
    pub(super) fn verify_initial_row_accounting_locked(
        &self,
        conversation: &str,
        rows: &[TranscriptEntry],
        payload: &InitialTranscriptRowAccounting,
    ) -> Result<()> {
        if self.initial_row_accounting_locked(conversation)?.as_ref() != Some(payload)
            || !self.row_origins_required_locked(conversation)?
            || self.transcript_row_origins_locked(conversation, rows)? != payload.origins
        {
            return Err(TranscriptStoreError::invalid_state(
                "initial row accounting is not fully committed",
            ));
        }
        let records = self.transcript_row_records_locked(conversation, &payload.origins)?;
        if payload
            .records
            .keys()
            .any(|sequence| !records.contains_key(sequence))
        {
            return Err(TranscriptStoreError::invalid_state(
                "initial row costs are not fully committed",
            ));
        }
        Ok(())
    }
}
