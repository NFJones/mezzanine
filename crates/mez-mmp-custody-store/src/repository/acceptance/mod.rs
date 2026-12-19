//! Streaming immutable acceptance records through bounded SQLite transactions.
//!
//! One original plan binds the existing private store allocation, sequence and
//! starting generation. The caller retains this payload-free plan through worker
//! loss and must settle it before issuing any later work to the same store.
//! Stage/chunk rows are private, unpublished custody; only the final marker means
//! the complete original committed. Reconciliation checks actual bytes and the
//! generation/row prefix before writing, so missing committed rows are corruption
//! rather than permission to reconstruct mail. This is a storage port, not a
//! mailbox or a runtime ingress/restart implementation.

use std::io::{self, Read, Write};

use mez_agent::messaging::{
    MessageAcceptanceDecodeLimits, MessageAcceptanceMetadata, MessageAcceptanceSource,
    MessageAcceptanceStore, MessageAcceptanceStoreError, MessageAcceptanceWrite, MessageError,
    decode_message_acceptance, decode_message_acceptance_metadata,
};
use serde::{Deserialize, Serialize};

use super::*;

/// Observes actual completed source allocations and the limits supplied before
/// decoding. This test-only seam owns no bytes and changes no storage behavior.
#[cfg(any(test, feature = "test-support"))]
#[derive(Default)]
pub(super) struct SourceDecodeProbe {
    /// Largest payload limit passed to the full-body decoder before reading bytes.
    pub(super) maximum_limit: std::cell::Cell<usize>,
    /// Largest completed decoded body, even if later whole-recovery checks fail.
    pub(super) maximum_payload: std::cell::Cell<usize>,
    /// Largest payload validated through the allocation-free descriptor path.
    pub(super) maximum_streamed_payload: std::cell::Cell<usize>,
    /// Independent payload validation bound supplied to the descriptor reader.
    pub(super) maximum_streamed_limit: std::cell::Cell<usize>,
}

mod recovery;
mod restart;

/// Examines a partial abort in an existing verified store snapshot.
pub(super) fn inspect_partial_abort(
    store: &MmpCustodyStore,
    transaction: &rusqlite::Transaction<'_>,
    sequence: u64,
    generation: u64,
    batch: &[u8],
    present_chunks: usize,
    stage: &[u8],
) -> Result<(usize, usize)> {
    recovery::inspect_partial_abort(
        store,
        transaction,
        sequence,
        generation,
        batch,
        present_chunks,
        stage,
    )
}

/// Recognizes and checks only a fully cleaned abort disposition.
pub(super) fn validate_finalized_abort(
    bytes: &[u8],
    sequence: u64,
    generation: u64,
    logical_bytes: usize,
) -> Result<()> {
    recovery::validate_finalized_abort(bytes, sequence, generation, logical_bytes)
}

/// Keeps encoded buffers and individual transactions below the generic batch cap.
const CHUNK_BYTES: usize = 64 * 1024;
/// Row framing version independent of SQLite schema2 and admission input schemas1/2.
const RECORD_VERSION: u32 = 1;

/// Payload-free original destination and serial position retained by the owner.
#[derive(Clone, Debug)]
pub struct AcceptancePlan {
    /// Persistent allocation identity, never inferred from equal session text.
    store_id: Vec<u8>,
    /// Generation before the first private stage record can be written.
    generation: u64,
    /// Original reserved canonical occurrence, never a regenerated message ID.
    sequence: u64,
    /// Actual empty original v2 allocation observed in the same SQLite snapshot.
    empty_original: bool,
}

impl AcceptancePlan {
    /// Compares trusted positions without treating an equal sequence as identity.
    pub fn same_position(&self, other: &Self) -> bool {
        self.store_id == other.store_id && self.generation == other.generation
    }

    /// Qualifies only an originally empty allocation for fresh spill setup.
    /// Existing/migrated history requires the separate trusted restore protocol.
    pub fn is_empty_original(&self) -> bool {
        self.generation == 0 && self.empty_original
    }

    /// Returns the original reserved occurrence without granting acceptance.
    pub fn sequence(&self) -> u64 {
        self.sequence
    }

    /// Constructs a private position only after the owned transaction validates
    /// an exact guarded ACK settlement; the original occurrence stays unchanged.
    pub(super) fn at_generation(&self, generation: u64) -> Self {
        Self {
            store_id: self.store_id.clone(),
            generation,
            sequence: self.sequence,
            empty_original: false,
        }
    }

    /// Returns the original private store generation for transactional fencing.
    pub fn generation(&self) -> u64 {
        self.generation
    }

    /// Checks cached allocation identity without I/O; equal labels are insufficient.
    pub fn matches_store(&self, store: &MmpCustodyStore) -> bool {
        self.store_id == store.store_id
    }

    /// Converts only an idle settled root position to the next ACK transaction.
    /// Unsettled jobs must retain their original plan instead of calling this.
    pub fn for_acknowledgement(&self) -> super::acknowledgement::AcknowledgementPlan {
        super::acknowledgement::AcknowledgementPlan::from_position(
            self.store_id.clone(),
            self.generation,
        )
    }

    /// Converts only an idle settled root position into an original expiry plan.
    pub fn for_terminal(&self) -> super::terminal_custody::TerminalPlan {
        super::terminal_custody::TerminalPlan::from_position(self.store_id.clone(), self.generation)
    }

    /// Binds an idle root's already-observed store position to its next occurrence.
    /// The root may call this only before issuance, with no unsettled store work.
    pub fn for_sequence(&self, sequence: u64) -> Self {
        Self {
            store_id: self.store_id.clone(),
            generation: self.generation,
            sequence,
            empty_original: self.empty_original,
        }
    }
}

/// Complete immutable content identity stored both before and after chunk writes.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Header {
    /// Rejects reinterpretation as another private chunk format.
    record_version: u32,
    /// Frozen lower occurrence identity.
    sequence: u64,
    /// Complete encoded input size, including escaped metadata and payload.
    encoded_bytes: usize,
    /// Exact number of bounded chunks in canonical order.
    chunks: usize,
    /// SHA256 over the full original serialized admission record.
    digest: [u8; 32],
}

/// One bounded cursor over chunks in the caller's open SQLite read snapshot.
/// The cursor never returns a complete-record buffer or a verification fact.
struct AcceptedChunks<'a> {
    store: &'a MmpCustodyStore,
    prefix: String,
    next: usize,
    chunks: usize,
    chunk: Vec<u8>,
    offset: usize,
    remaining: usize,
    hash: Sha256,
}

impl Read for AcceptedChunks<'_> {
    /// Loads and checks at most one original chunk before supplying bytes.
    fn read(&mut self, output: &mut [u8]) -> io::Result<usize> {
        if output.is_empty() || self.remaining == 0 {
            return Ok(0);
        }
        if self.offset == self.chunk.len() {
            if self.next >= self.chunks {
                return Err(io::Error::other("MMP acceptance source chunk missing"));
            }
            self.chunk = self
                .store
                .read(&chunk_key(&self.prefix, self.next))
                .map_err(io::Error::other)?
                .ok_or_else(|| io::Error::other("MMP acceptance source chunk missing"))?;
            if self.chunk.len() != self.remaining.min(CHUNK_BYTES) {
                return Err(io::Error::other("MMP acceptance chunk framing changed"));
            }
            self.next += 1;
            self.offset = 0;
        }
        let count = output.len().min(self.chunk.len() - self.offset);
        let bytes = &self.chunk[self.offset..self.offset + count];
        output[..count].copy_from_slice(bytes);
        self.hash.update(bytes);
        self.offset += count;
        self.remaining -= count;
        Ok(count)
    }
}

/// Trusted synchronous port borrowing the one serialized existing store.
pub struct PlannedAcceptanceStore<'a> {
    /// Concrete private connection; no path comes from envelope data.
    store: &'a mut MmpCustodyStore,
    /// Original actor/root-retained plan, unchanged after ambiguous completion.
    plan: &'a AcceptancePlan,
    /// Diagnostic only. Never a substitute for verifying the original postimage.
    quota_refused: bool,
}

impl MmpCustodyStore {
    /// Checks an original plan against a single trusted store snapshot. This is
    /// descriptive only: the caller must hold and revalidate the actual root
    /// ownership across the check and cannot treat an arbitrary error as proof.
    pub(super) fn acceptance_never_written(&self, plan: &AcceptancePlan) -> Result<bool> {
        if plan.store_id != self.store_id || plan.sequence == 0 {
            return Err(MezError::conflict("MMP original acceptance plan changed"));
        }
        let transaction = self
            .connection
            .unchecked_transaction()
            .map_err(database_error)?;
        let result =
            self.acceptance_never_written_in_snapshot(&transaction, plan, plan.generation)?;
        self.finish_transaction(transaction)?;
        Ok(result)
    }

    /// Checks the same original against the caller's pinned SQLite transaction.
    /// The explicit generation fences intervening writes before and after a
    /// separately authorized ACK; an untrusted migrated watermark is refused.
    pub(super) fn acceptance_never_written_in_snapshot(
        &self,
        transaction: &rusqlite::Transaction<'_>,
        plan: &AcceptancePlan,
        generation: u64,
    ) -> Result<bool> {
        if plan.store_id != self.store_id
            || plan.sequence == 0
            || !std::ptr::eq(&self.connection, &**transaction)
        {
            return Err(MezError::conflict("MMP original acceptance plan changed"));
        }
        let state = self.checked_state(transaction)?;
        let prefix = format!("a1:{:016x}:", plan.sequence);
        let count: i64 = transaction
            .query_row(
                "SELECT COUNT(*) FROM records WHERE substr(key,1,length(?1))=?1",
                [&prefix],
                |row| row.get(0),
            )
            .map_err(database_error)?;
        Ok(count == 0
            && u64::try_from(state.generation).ok() == Some(generation)
            && state.watermark_origin_trusted
            && state.watermark < plan.sequence)
    }

    /// Decodes one quarantined original only after its complete source verifies.
    ///
    /// The supplied limits must cover the policy under which this store accepted
    /// the original. Neither a verified record nor matching labels restore any
    /// registration, native input, acknowledgment or delivery authority.
    pub fn read_accepted_source(
        &self,
        sequence: u64,
        limits: MessageAcceptanceDecodeLimits,
    ) -> Result<(MessageAcceptanceSource, [u8; 32], usize)> {
        let transaction = self
            .connection
            .unchecked_transaction()
            .map_err(database_error)?;
        let result = self.read_accepted_source_in_snapshot(&transaction, sequence, limits)?;
        self.finish_transaction(transaction)?;
        Ok(result)
    }

    /// Decodes an original inside the caller's existing same-store snapshot.
    /// The caller must keep the result private until its entire read transaction
    /// and every cross-record validation have succeeded.
    pub(super) fn read_accepted_source_in_snapshot(
        &self,
        transaction: &rusqlite::Transaction<'_>,
        sequence: u64,
        limits: MessageAcceptanceDecodeLimits,
    ) -> Result<(MessageAcceptanceSource, [u8; 32], usize)> {
        #[cfg(any(test, feature = "test-support"))]
        self.source_decode_probe.maximum_limit.set(
            self.source_decode_probe
                .maximum_limit
                .get()
                .max(limits.payload_bytes),
        );
        self.verified_accepted_in_snapshot(transaction, sequence, |reader| {
            let source = decode_message_acceptance(reader, limits).map_err(|error| {
                MezError::invalid_state(format!("MMP acceptance decode failed: {error}"))
            })?;
            self.validate_decoded_source(transaction, sequence, &source)?;

            #[cfg(any(test, feature = "test-support"))]
            self.source_decode_probe.maximum_payload.set(
                self.source_decode_probe
                    .maximum_payload
                    .get()
                    .max(source.envelope().payload.len()),
            );
            Ok(source)
        })
    }

    /// Streams and hashes the original payload without retaining it. Inventory
    /// and proof validation need immutable fields, not a mailbox body or cache
    /// allocation. The enclosing chunk reader still verifies the full original
    /// checksum, marker and exact byte count before returning this descriptor.
    pub(super) fn read_accepted_metadata_in_snapshot(
        &self,
        transaction: &rusqlite::Transaction<'_>,
        sequence: u64,
        limits: MessageAcceptanceDecodeLimits,
    ) -> Result<(MessageAcceptanceMetadata, [u8; 32], usize)> {
        if let Some(retired) =
            self.read_retired_metadata_in_snapshot(transaction, sequence, limits)?
        {
            return Ok(retired);
        }
        #[cfg(any(test, feature = "test-support"))]
        self.source_decode_probe.maximum_streamed_limit.set(
            self.source_decode_probe
                .maximum_streamed_limit
                .get()
                .max(limits.payload_bytes),
        );
        self.verified_accepted_in_snapshot(transaction, sequence, |reader| {
            let source = decode_message_acceptance_metadata(reader, limits).map_err(|error| {
                MezError::invalid_state(format!("MMP acceptance metadata decode failed: {error}"))
            })?;
            self.validate_decoded_source(transaction, sequence, &source)?;
            #[cfg(any(test, feature = "test-support"))]
            self.source_decode_probe.maximum_streamed_payload.set(
                self.source_decode_probe
                    .maximum_streamed_payload
                    .get()
                    .max(source.envelope().payload.bytes()),
            );
            Ok(source)
        })
    }

    /// Applies exactly the same source/clock lineage checks to either body type.
    pub(super) fn validate_decoded_source<P>(
        &self,
        transaction: &rusqlite::Transaction<'_>,
        sequence: u64,
        source: &MessageAcceptanceSource<P>,
    ) -> Result<()> {
        if source.custody_clock_domain()
            != self
                .clock_anchor
                .as_ref()
                .map(|_| self.store_id.as_slice().try_into())
                .transpose()
                .map_err(|_| {
                    MezError::invalid_state("MMP elapsed allocation framing unavailable")
                })?
        {
            return Err(MezError::invalid_state(
                "MMP source elapsed domain differs from original store",
            ));
        }

        if let Some(clock) = self.checked_state(transaction)?.clock
            && (source.accepted_at_ms() == 0 || source.accepted_at_ms() > clock.progress)
        {
            return Err(MezError::invalid_state(
                "MMP source time exceeds committed elapsed progress",
            ));
        }
        if source.sequence() != sequence {
            return Err(MezError::invalid_state(
                "MMP acceptance record sequence disagrees with its committed marker",
            ));
        }
        Ok(())
    }

    /// Verifies an accepted original inside the caller's existing snapshot.
    /// Marker labels alone are insufficient: every bounded chunk, its framing
    /// and complete SHA256 must still agree. Unknown formats fail closed.
    pub(super) fn validate_accepted_occurrence_in_snapshot(
        &self,
        transaction: &rusqlite::Transaction<'_>,
        sequence: u64,
    ) -> Result<[u8; 32]> {
        if let Some((_, digest, _)) = self.read_retired_metadata_in_snapshot(
            transaction,
            sequence,
            MessageAcceptanceDecodeLimits {
                payload_bytes: 1024 * 1024,
                auxiliary_bytes: 512 * 1024,
                recipient_count: 4096,
                recipient_bytes: 1024 * 1024,
            },
        )? {
            return Ok(digest);
        }
        self.verified_accepted_in_snapshot(transaction, sequence, |reader| {
            io::copy(reader, &mut io::sink()).map_err(|error| {
                MezError::invalid_state(format!("MMP acceptance stream failed: {error}"))
            })?;
            Ok(())
        })
        .map(|(_, digest, _)| digest)
    }

    /// Streams one committed immutable acceptance under one SQLite read snapshot.
    ///
    /// The private marker, original stage, each bounded chunk and the full digest
    /// are checked against the same database snapshot. The sink may receive an
    /// incomplete prefix before an error; its caller must quarantine that output
    /// and discard it unless this method returns the verified digest and byte
    /// count. This is source material for a future restore fold, not a mailbox,
    /// acceptance, recipient registration or application-commit authority.
    /// Reads and sink writes are synchronous and belong on the storage worker.
    #[cfg(any(test, feature = "test-support"))]
    pub fn stream_accepted_occurrence(
        &self,
        sequence: u64,
        sink: &mut impl Write,
    ) -> Result<([u8; 32], usize)> {
        let (_, digest, bytes) = self.with_verified_accepted_occurrence(sequence, |reader| {
            io::copy(reader, sink).map_err(|error| {
                MezError::invalid_state(format!("MMP acceptance stream failed: {error}"))
            })?;
            Ok(())
        })?;
        Ok((digest, bytes))
    }

    /// Runs a bounded decoder over one committed source in a consistent snapshot.
    ///
    /// The decoder must consume the entire stream and must not publish side
    /// effects while it runs. Its private result is returned only after the
    /// marker, all chunks and the final digest verify. Decoder errors, early
    /// return and source corruption discard the result and grant no authority.
    /// The decoder and database reads are synchronous storage-worker work.
    #[cfg(any(test, feature = "test-support"))]
    pub(crate) fn with_verified_accepted_occurrence<T>(
        &self,
        sequence: u64,
        decode: impl FnOnce(&mut dyn Read) -> Result<T>,
    ) -> Result<(T, [u8; 32], usize)> {
        let transaction = self
            .connection
            .unchecked_transaction()
            .map_err(database_error)?;
        let result = self.verified_accepted_in_snapshot(&transaction, sequence, decode)?;
        self.finish_transaction(transaction)?;
        Ok(result)
    }

    /// Validates one source against the caller's already-open store snapshot.
    /// The caller retains and commits the transaction before publishing results.
    fn verified_accepted_in_snapshot<T>(
        &self,
        transaction: &rusqlite::Transaction<'_>,
        sequence: u64,
        decode: impl FnOnce(&mut dyn Read) -> Result<T>,
    ) -> Result<(T, [u8; 32], usize)> {
        if !std::ptr::eq(&self.connection, &**transaction) {
            return Err(MezError::invalid_state(
                "MMP acceptance snapshot belongs to another store",
            ));
        }
        let state = self.checked_state(transaction)?;
        if sequence == 0 || sequence > state.watermark {
            return Err(MezError::invalid_state(
                "MMP acceptance exceeds sequence watermark",
            ));
        }
        let prefix = format!("a1:{sequence:016x}:");
        let marker = self
            .read(&format!("{prefix}commit"))?
            .ok_or_else(|| MezError::invalid_state("MMP original acceptance is unavailable"))?;
        let header: Header = serde_json::from_slice(&marker).map_err(encoding_error)?;
        if header.record_version != RECORD_VERSION
            || header.sequence != sequence
            || header.encoded_bytes == 0
            || header.encoded_bytes > self.limits.logical_bytes
            || header.chunks != header.encoded_bytes.div_ceil(CHUNK_BYTES)
            || self.read(&format!("{prefix}stage"))?.as_deref() != Some(marker.as_slice())
        {
            return Err(MezError::invalid_state(
                "MMP original acceptance framing changed",
            ));
        }
        let mut reader = AcceptedChunks {
            store: self,
            prefix,
            next: 0,
            chunks: header.chunks,
            chunk: Vec::new(),
            offset: 0,
            remaining: header.encoded_bytes,
            hash: Sha256::new(),
        };
        let decoded = decode(&mut reader)?;
        if reader.remaining != 0 || reader.next != header.chunks {
            return Err(MezError::invalid_state(
                "MMP acceptance decoder did not consume the complete source",
            ));
        }
        if <[u8; 32]>::from(reader.hash.finalize()) != header.digest {
            return Err(MezError::invalid_state(
                "MMP original acceptance digest changed",
            ));
        }
        Ok((decoded, header.digest, header.encoded_bytes))
    }

    /// Captures a plan before issuance, on the owned I/O worker. The runtime root
    /// must retain it before handing out an attempt and reuse it after worker loss.
    pub fn acceptance_plan(&self, sequence: u64) -> Result<AcceptancePlan> {
        let transaction = self
            .connection
            .unchecked_transaction()
            .map_err(database_error)?;
        let state = self.checked_state(&transaction)?;
        let empty_original = state.generation == 0
            && state.watermark == 0
            && state.watermark_origin_trusted
            && !transaction
                .query_row("SELECT EXISTS(SELECT 1 FROM records)", [], |row| {
                    row.get::<_, bool>(0)
                })
                .map_err(database_error)?;
        self.finish_transaction(transaction)?;
        Ok(AcceptancePlan {
            store_id: self.store_id.clone(),
            generation: u64::try_from(state.generation)
                .map_err(|_| MezError::invalid_state("invalid MMP acceptance generation"))?,
            sequence,
            empty_original,
        })
    }

    /// Revalidates the complete original and trusted store state in one pinned
    /// snapshot before an acceptance port can return a positive result.
    fn verify_committed_plan(
        &self,
        plan: &AcceptancePlan,
        header: &Header,
        header_bytes: &[u8],
    ) -> Result<()> {
        let transaction = self
            .connection
            .unchecked_transaction()
            .map_err(database_error)?;
        let state = self.checked_state(&transaction)?;
        validate_totals(&transaction, self.limits)?;
        if plan.sequence == 0
            || plan.sequence > state.watermark
            || highest_occurrence_namespace(&transaction)? > state.watermark
        {
            return Err(MezError::invalid_state(
                "MMP acceptance exceeds sequence watermark",
            ));
        }
        let prefix = format!("a1:{:016x}:", plan.sequence);
        let stage_key = format!("{prefix}stage");
        let marker_key = format!("{prefix}commit");
        let marker_batch = batch_digest(&[CustodyWrite {
            key: &marker_key,
            previous: None,
            value: Some(header_bytes),
        }])?;
        let expected = plan
            .generation
            .checked_add(header.chunks as u64)
            .and_then(|generation| generation.checked_add(2))
            .ok_or_else(|| MezError::invalid_state("MMP acceptance generation overflow"))?;
        let rows: i64 = transaction
            .query_row(
                "SELECT COUNT(*) FROM records WHERE substr(key,1,length(?1))=?1",
                [&prefix],
                |row| row.get(0),
            )
            .map_err(database_error)?;
        if state.generation as u64 != expected
            || state.batch != marker_batch
            || checked_count(rows)? != header.chunks + 2
            || read_record(&transaction, &stage_key)?.as_deref() != Some(header_bytes)
            || read_record(&transaction, &marker_key)?.as_deref() != Some(header_bytes)
            || self.validate_accepted_occurrence_in_snapshot(&transaction, plan.sequence)?
                != header.digest
        {
            return Err(MezError::invalid_state("MMP committed acceptance changed"));
        }
        self.finish_transaction(transaction)?;
        Ok(())
    }

    /// Borrows a port for one original plan; actual allocation and sequence checks
    /// precede every write. Reopening a same-label replacement is not authority.
    pub fn acceptance_port<'a>(
        &'a mut self,
        plan: &'a AcceptancePlan,
    ) -> PlannedAcceptanceStore<'a> {
        PlannedAcceptanceStore {
            store: self,
            plan,
            quota_refused: false,
        }
    }
}

impl MessageAcceptanceStore for PlannedAcceptanceStore<'_> {
    /// Returns success only after exact full-record marker commit/reconciliation.
    /// All failures remain Unknown: a diagnostic alone never proves noncommit.
    fn commit(
        &mut self,
        record: &MessageAcceptanceWrite,
    ) -> std::result::Result<(), MessageAcceptanceStoreError> {
        self.quota_refused = false;
        self.commit_record(record).map_err(|error| {
            MessageAcceptanceStoreError::Unknown(if self.quota_refused || error.is_capacity() {
                MessageError::new(
                    mez_agent::messaging::MessageErrorKind::Capacity,
                    error.to_string(),
                )
            } else {
                MessageError::invalid_state(error.to_string())
            })
        })
    }
}

impl MmpCustodyStore {
    /// Keep room inside the existing limits for delivery or terminal settlement.
    /// p1 -> c1 and u1 -> h1 replace rather than accumulate. Charge both paths,
    /// an ACK, terminal observation, release/consumption and registration end.
    /// 32 KiB native input + 4 KiB handoff + 4 KiB registration leave 8 KiB
    /// for fixed records, per-entry shares of batched records and row framing.
    /// This is admission policy, not preallocation or a filesystem guarantee.
    pub(super) fn settlement_fits(
        &self,
        slots: usize,
        projected_rows: usize,
        projected_bytes: usize,
        new_rows: usize,
        new_bytes: usize,
    ) -> Result<bool> {
        let limits = self.limits;
        let rows = slots.saturating_mul(6);
        let bytes = slots.saturating_mul(48 * 1024);
        if projected_rows.saturating_add(rows) > limits.records
            || projected_bytes
                .saturating_add(elapsed_clock::ENCODED_BYTES + ROW_METADATA_BYTES)
                .saturating_add(bytes)
                > limits.logical_bytes
        {
            return Ok(false);
        }
        // Count allocated pages only once: deleted rows can leave reusable
        // pages inside a file already at max_page_count. Allow overflow-page
        // framing, table/index growth and splits beyond the encoded bodies.
        let used: i64 = self
            .connection
            .query_row(
                "SELECT page_count - freelist_count FROM pragma_page_count, pragma_freelist_count",
                [],
                |row| row.get(0),
            )
            .map_err(database_error)?;
        let pages =
            checked_count(used)? + (new_bytes + bytes).div_ceil(4092) + 3 * (new_rows + rows) + 8;
        Ok(pages <= limits.database_pages)
    }
}

impl PlannedAcceptanceStore<'_> {
    /// Preflights the full finite projection, then streams and commits its marker.
    fn commit_record(&mut self, record: &MessageAcceptanceWrite) -> Result<()> {
        if record.custody_clock_domain()
            != self
                .store
                .clock_anchor
                .as_ref()
                .map(|_| self.store.store_id.as_slice().try_into())
                .transpose()
                .map_err(|_| {
                    MezError::invalid_state("MMP elapsed allocation framing unavailable")
                })?
        {
            return Err(MezError::invalid_state(
                "MMP acceptance elapsed clock differs from original store",
            ));
        }
        if self.plan.store_id != self.store.store_id || self.plan.sequence != record.sequence() {
            return Err(MezError::conflict(
                "MMP acceptance destination or occurrence changed",
            ));
        }
        let prefix = format!("a1:{:016x}:", self.plan.sequence);
        let stage_key = format!("{prefix}stage");
        let commit_key = format!("{prefix}commit");
        let (generation, count, own_bytes, all_count, all_bytes): (i64, i64, i64, i64, i64) = self.store.connection.query_row(
            "SELECT generation, (SELECT COUNT(*) FROM records WHERE substr(key,1,length(?1))=?1), (SELECT COALESCE(SUM(length(CAST(key AS BLOB))+length(value)+length(digest)+64),0) FROM records WHERE substr(key,1,length(?1))=?1), (SELECT COUNT(*) FROM records), (SELECT COALESCE(SUM(length(CAST(key AS BLOB))+length(value)+length(digest)+64),0) FROM records) FROM state WHERE singleton=1",
            [&prefix], |row| Ok((row.get(0)?,row.get(1)?,row.get(2)?,row.get(3)?,row.get(4)?)),
        ).map_err(database_error)?;
        let generation = u64::try_from(generation)
            .map_err(|_| MezError::invalid_state("invalid MMP acceptance generation"))?;
        let count = checked_count(count)?;
        let own_bytes = checked_count(own_bytes)?;
        let all_count = checked_count(all_count)?;
        let all_bytes = checked_count(all_bytes)?;
        // Every original row is one transaction. Before any other work may run,
        // an absent row or an unrelated write necessarily violates this equality.
        let expected = self
            .plan
            .generation
            .checked_add(count as u64)
            .ok_or_else(|| MezError::invalid_state("MMP acceptance generation overflow"))?;
        let Some((header, header_bytes)) = record_header(record, self.store.limits.logical_bytes)?
        else {
            self.quota_refused = count == 0 && generation == expected;
            return Err(MezError::invalid_state(
                "MMP acceptance encoding exceeds store policy",
            ));
        };
        if self
            .plan
            .generation
            .checked_add((2 * header.chunks + 2) as u64)
            .is_none_or(|last| last > i64::MAX as u64)
        {
            return Err(MezError::invalid_state(
                "MMP acceptance generation capacity",
            ));
        }
        if generation != expected || count > header.chunks + 2 {
            return Err(MezError::invalid_state(
                "MMP acceptance storage prefix changed",
            ));
        }
        let required_bytes = header.encoded_bytes
            + (stage_key.len() + commit_key.len() + 2 * header_bytes.len())
            + 2 * (32 + ROW_METADATA_BYTES)
            + (0..header.chunks)
                .map(|index| chunk_key(&prefix, index).len() + 32 + ROW_METADATA_BYTES)
                .sum::<usize>();
        let required_rows = header.chunks + 2;
        let projected_rows = all_count - count + required_rows;
        let projected_bytes = all_bytes - own_bytes + required_bytes;
        // Only fresh clocked originals compete for new settlement capacity.
        // Neither a staged prefix nor a committed occurrence may be refused
        // as unwritten because a later projection no longer fits.
        if projected_rows > self.store.limits.records
            || projected_bytes > self.store.limits.logical_bytes
            || (count == 0
                && record.custody_clock_domain().is_some()
                && !self.store.settlement_fits(
                    record.settlement_slots(),
                    projected_rows,
                    projected_bytes,
                    required_rows,
                    required_bytes,
                )?)
        {
            self.quota_refused = count == 0;
            return Err(MezError::invalid_state(
                "MMP acceptance full-record storage capacity",
            ));
        }
        let committed = self.store.read(&commit_key)?;
        if committed
            .as_ref()
            .is_some_and(|bytes| bytes != &header_bytes)
        {
            return Err(MezError::conflict(
                "MMP acceptance committed identity mismatch",
            ));
        }
        let staged = self.store.read(&stage_key)?;
        if staged.as_ref().is_some_and(|bytes| bytes != &header_bytes)
            || (staged.is_none() && count != 0)
        {
            return Err(MezError::invalid_state(
                "MMP acceptance staged identity missing or changed",
            ));
        }
        // Validate a dense immutable prefix before filling any absent suffix.
        // Missing committed chunks never become permission to rebuild custody.
        let existing_chunks =
            count.saturating_sub(usize::from(staged.is_some()) + usize::from(committed.is_some()));
        if committed.is_some() && existing_chunks != header.chunks {
            return Err(MezError::invalid_state(
                "MMP acceptance committed chunks missing",
            ));
        }
        for index in 0..existing_chunks {
            if self.store.read(&chunk_key(&prefix, index))?.is_none() {
                return Err(MezError::invalid_state(
                    "MMP acceptance chunk prefix has a hole",
                ));
            }
        }
        let mut next_generation = generation;
        if staged.is_none() {
            append(self.store, &mut next_generation, &stage_key, &header_bytes)?;
        }
        let mut writer = ChunkWriter {
            store: self.store,
            prefix: &prefix,
            generation: next_generation,
            existing_chunks,
            committed: committed.is_some(),
            index: 0,
            buffer: Vec::with_capacity(CHUNK_BYTES),
            hash: Sha256::new(),
            bytes: 0,
            failure: None,
        };
        if let Err(error) = serde_json::to_writer(&mut writer, record) {
            return Err(writer
                .failure
                .take()
                .unwrap_or_else(|| encoding_error(error)));
        }
        writer.finish_chunk()?;
        if writer.bytes != header.encoded_bytes
            || writer.index != header.chunks
            || <[u8; 32]>::from(writer.hash.clone().finalize()) != header.digest
        {
            return Err(MezError::invalid_state(
                "MMP acceptance encoded original changed",
            ));
        }
        next_generation = writer.generation;
        if committed.is_none() {
            append(
                writer.store,
                &mut next_generation,
                &commit_key,
                &header_bytes,
            )?;
        }
        drop(writer);
        self.store
            .verify_committed_plan(self.plan, &header, &header_bytes)?;
        Ok(())
    }
}

/// Computes framing without a complete copy. Only the counter's own byte
/// ceiling returns None; arbitrary serialization errors remain unclassified.
fn record_header(
    record: &MessageAcceptanceWrite,
    maximum: usize,
) -> Result<Option<(Header, Vec<u8>)>> {
    let mut counter = Counter {
        bytes: 0,
        maximum,
        exceeded: false,
        hash: Sha256::new(),
    };
    if let Err(error) = serde_json::to_writer(&mut counter, record) {
        if counter.exceeded {
            return Ok(None);
        }
        return Err(encoding_error(error));
    }
    let header = Header {
        record_version: RECORD_VERSION,
        sequence: record.sequence(),
        encoded_bytes: counter.bytes,
        chunks: counter.bytes.div_ceil(CHUNK_BYTES),
        digest: counter.hash.finalize().into(),
    };
    let bytes = serde_json::to_vec(&header).map_err(encoding_error)?;
    // The abort descriptor must fit the original header cell at the same length.
    if bytes.len() < recovery::ABORT_BYTES {
        return Err(MezError::invalid_state(
            "MMP acceptance control framing capacity",
        ));
    }
    Ok(Some((header, bytes)))
}

/// Counts/hashes the original without allocating an encoded copy before preflight.
struct Counter {
    /// Checked total serialized bytes, including escaping.
    bytes: usize,
    /// Trusted total store limit, never enlarged to fit a record.
    maximum: usize,
    /// Set only when this writer itself rejects a byte charge.
    exceeded: bool,
    /// Incremental full-record checksum.
    hash: Sha256,
}
impl Write for Counter {
    /// Consumes only a bounded logical stream; oversized input stops immediately.
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let next = self
            .bytes
            .checked_add(bytes.len())
            .filter(|next| *next <= self.maximum)
            .ok_or_else(|| {
                self.exceeded = true;
                io::Error::other("MMP acceptance encoding exceeds store policy")
            })?;
        self.bytes = next;
        self.hash.update(bytes);
        Ok(bytes.len())
    }
    /// Performs no I/O and retains no additional buffers.
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Streaming second pass retaining one chunk plus a bounded verified read buffer.
struct ChunkWriter<'a> {
    /// Existing serialized store, never a second delivery owner.
    store: &'a mut MmpCustodyStore,
    /// Fixed internal sequence namespace, not user-controlled path text.
    prefix: &'a str,
    /// Next expected generation for exact fresh suffix appends.
    generation: u64,
    /// Number of verified dense original chunks already present.
    existing_chunks: usize,
    /// Committed originals can only be validated, never reconstructed.
    committed: bool,
    /// Next chunk's monotonic index.
    index: usize,
    /// Bounded64KiB encoded data buffer.
    buffer: Vec<u8>,
    /// Full immutable content checksum across arbitrary serializer write sizes.
    hash: Sha256,
    /// Complete encoded count for second-pass consistency.
    bytes: usize,
    /// Original typed store failure hidden by serde's io::Error boundary.
    failure: Option<MezError>,
}
impl ChunkWriter<'_> {
    /// Reconciles one immutable chunk or appends one bounded fresh transaction.
    fn finish_chunk(&mut self) -> Result<()> {
        if self.buffer.is_empty() {
            return Ok(());
        }
        let key = chunk_key(self.prefix, self.index);
        match self.store.read(&key)? {
            Some(bytes) if bytes == self.buffer => (),
            Some(_) => return Err(MezError::conflict("MMP acceptance chunk content changed")),
            None if self.committed || self.index < self.existing_chunks => {
                return Err(MezError::invalid_state(
                    "MMP acceptance original chunk missing",
                ));
            }
            None => append(self.store, &mut self.generation, &key, &self.buffer)?,
        }
        self.index += 1;
        self.buffer.clear();
        Ok(())
    }
}
impl Write for ChunkWriter<'_> {
    /// Splits even a single large serializer call without allocating its length.
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let mut remaining = bytes;
        while !remaining.is_empty() {
            let take = remaining.len().min(CHUNK_BYTES - self.buffer.len());
            self.buffer.extend_from_slice(&remaining[..take]);
            self.hash.update(&remaining[..take]);
            self.bytes += take;
            remaining = &remaining[take..];
            if self.buffer.len() == CHUNK_BYTES
                && let Err(error) = self.finish_chunk()
            {
                let message = error.to_string();
                self.failure.get_or_insert(error);
                return Err(io::Error::other(message));
            }
        }
        Ok(bytes.len())
    }
    /// Flushes a partial final chunk; does not publish the occurrence marker.
    fn flush(&mut self) -> io::Result<()> {
        if let Err(error) = self.finish_chunk() {
            let message = error.to_string();
            self.failure.get_or_insert(error);
            return Err(io::Error::other(message));
        }
        Ok(())
    }
}

/// Rejects malformed negative/overflowed SQL counters before arithmetic or writes.
fn checked_count(value: i64) -> Result<usize> {
    usize::try_from(value)
        .map_err(|_| MezError::invalid_state("invalid MMP acceptance storage counters"))
}

/// Uses fixed-width internal keys independent of envelope ID length or content.
fn chunk_key(prefix: &str, index: usize) -> String {
    format!("{prefix}chunk:{index:08x}")
}

/// Adds one exact absent immutable row within the generic64-record/256KiB cap.
fn append(
    store: &mut MmpCustodyStore,
    generation: &mut u64,
    key: &str,
    bytes: &[u8],
) -> Result<()> {
    let commit = store.commit(
        *generation,
        &[CustodyWrite {
            key,
            previous: None,
            value: Some(bytes),
        }],
    )?;
    *generation = commit.generation();
    Ok(())
}

/// Keeps serialization and I/O diagnostics contextual without classifying absence.
fn encoding_error(error: serde_json::Error) -> MezError {
    MezError::invalid_state(format!("MMP acceptance encoding/storage: {error}"))
}

#[cfg(test)]
mod test_fixture;
#[cfg(test)]
mod tests;
