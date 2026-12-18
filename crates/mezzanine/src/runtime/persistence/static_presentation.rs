//! Bounded custody of ordinary static rows from pre-install reservation through
//! exact worker settlement. Only store-issued evidence can authorize a first
//! publication or repair of a proven missing suffix, never an error stage.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, Weak};

use mez_transcript_store::store::{
    PresentationAppendFailure, PresentationRecoveryEvidence, PresentationRetentionClaim,
};

use super::RuntimePersistenceComponent;
use crate::error::{MezError, Result};
use crate::runtime::PresentationAppendFailureStage;
use crate::storage::transcript::{AgentPresentationEntry, AgentTranscriptStore};

const MAX_ROWS: usize = 1024;
const MAX_PAYLOAD_BYTES: usize = 32 * 1024 * 1024;

#[derive(Debug)]
struct RetainedWrite {
    store: AgentTranscriptStore,
    destination: PresentationRetentionClaim,
    screen_owner: u64,
    row: AgentPresentationEntry,
    bytes: usize,
    failure: Option<PresentationAppendFailureStage>,
    /// Shared physical order, absent if any member has a separate owner.
    failed_batch: Option<Arc<[u64]>>,
    /// Shared writer evidence, only for a wholly retained physical batch.
    recovery_evidence: Option<PresentationRecoveryEvidence>,
    /// Resize can expedite the first claim. Later recorded attempts belong
    /// to the paced persistence poll, never repeated resize notifications.
    index_recovery_issued: bool,
    recovery_count: u8,
    next_recovery: Option<std::time::Instant>,
    /// At most one resize worker waits for this batch's first attempt.
    index_recovery_waiter: Weak<()>,
    /// Only unpublished preview reservations expire with the preview owner.
    preview: Option<Weak<()>>,
}

type RecoverySlot = tokio::sync::watch::Sender<()>;

/// One eligible batch either owns the slot or waits for its current owner to drop.
pub(crate) enum PresentationIndexRecoveryClaim {
    Ready(Box<PresentationIndexRecovery>),
    Busy(PresentationIndexRecoveryWait),
}

pub(crate) struct PresentationIndexRecoveryWait {
    slot: tokio::sync::watch::Receiver<()>,
    _registration: Arc<()>,
}

impl PresentationIndexRecoveryWait {
    /// No values are sent; closing the channel signals actual slot retirement.
    pub(crate) async fn wait_for_release(mut self) {
        let _ = self.slot.changed().await;
    }
}

/// Exact settlement work captured from the retained physical batch. Keeping
/// the ticket alive also reserves the sole recovery slot, even during blocking I/O.
pub(crate) struct PresentationIndexRecovery {
    ticket: Arc<RecoverySlot>,
    store: AgentTranscriptStore,
    path: PathBuf,
    attempts: Arc<[u64]>,
    evidence: PresentationRecoveryEvidence,
    entries: Vec<AgentPresentationEntry>,
}

/// Only the worker can construct a positive result after store settlement.
pub(crate) struct PresentationIndexRecoveryCompletion {
    ticket: Arc<RecoverySlot>,
    path: PathBuf,
    attempts: Arc<[u64]>,
    evidence: PresentationRecoveryEvidence,
}

impl PresentationIndexRecovery {
    pub(crate) fn execute(self) -> Option<PresentationIndexRecoveryCompletion> {
        if !matches!(self.evidence.settle(&self.store, &self.entries), Ok(true)) {
            return None;
        }
        Some(PresentationIndexRecoveryCompletion {
            ticket: self.ticket,
            path: self.path,
            attempts: self.attempts,
            evidence: self.evidence,
        })
    }
}

pub(super) struct StaticPresentationFailure {
    pub stage: PresentationAppendFailureStage,
    pub evidence: Option<PresentationRecoveryEvidence>,
}

#[derive(Debug, Default)]
pub(super) struct StaticPresentationWrites {
    rows: BTreeMap<u64, RetainedWrite>,
    bytes: usize,
    index_recovery_ticket: Weak<RecoverySlot>,
    #[cfg(test)]
    row_limit: Option<usize>,
}

impl StaticPresentationWrites {
    pub(super) fn retains_attempt(&self, attempt: u64) -> bool {
        self.rows.contains_key(&attempt)
    }

    fn reclaim_abandoned_previews(&mut self) {
        self.rows.retain(|_, write| {
            if write
                .preview
                .as_ref()
                .is_some_and(|owner| owner.strong_count() == 0)
            {
                self.bytes -= write.bytes;
                false
            } else {
                true
            }
        });
    }

    /// Called only after the caller validates all attempt IDs and counts.
    pub(super) fn settle(&mut self, attempts: &[u64], failure: Option<StaticPresentationFailure>) {
        if let Some(failure) = failure {
            // Each admitted row belongs to one physical attempt. Share the
            // list so total membership storage stays linear in retained rows.
            let batch: Option<Arc<[u64]>> = attempts
                .iter()
                .all(|attempt| self.rows.contains_key(attempt))
                .then(|| Arc::from(attempts));
            for attempt in attempts {
                if let Some(write) = self.rows.get_mut(attempt) {
                    write.failure = Some(failure.stage);
                    write.next_recovery =
                        Some(std::time::Instant::now() + std::time::Duration::from_millis(100));
                    write.recovery_evidence =
                        batch.as_ref().and(failure.evidence.as_ref()).cloned();
                    write.failed_batch = batch.clone();
                }
            }
        } else {
            for attempt in attempts {
                if let Some(write) = self.rows.remove(attempt) {
                    self.bytes -= write.bytes;
                }
            }
        }
    }
}

impl RuntimePersistenceComponent {
    /// One outstanding physical operation across resize and background work.
    /// Use the retained store, not a possibly rebound pane. A dropped worker
    /// releases the ticket but consumes a try, just like an I/O refusal.
    pub(crate) fn poll_recorded_presentation_recovery(
        &mut self,
    ) -> Option<PresentationIndexRecoveryClaim> {
        let retained = &self.static_presentation_writes;
        if retained.index_recovery_ticket.strong_count() != 0 {
            return None;
        }
        let now = std::time::Instant::now();
        let mut seen = std::collections::BTreeSet::new();
        let (&leader, write) = retained.rows.iter().find(|&(attempt, write)| {
            write.failure.is_some()
                && seen.insert(write.destination.path())
                && matches!(
                    write.recovery_evidence,
                    Some(
                        PresentationRecoveryEvidence::Recorded(_)
                            | PresentationRecoveryEvidence::Unpublished(_)
                    )
                )
                && write
                    .failed_batch
                    .as_deref()
                    .and_then(|batch| batch.first())
                    == Some(attempt)
                && write.recovery_count < 6
                && write.next_recovery.is_some_and(|due| due <= now)
                && !self.presentation_write_pending(&write.row.conversation_id)
        })?;
        let cid = write.row.conversation_id.clone();
        let path = write.destination.path().to_owned();
        self.static_presentation_writes
            .rows
            .get_mut(&leader)?
            .index_recovery_issued = false;
        self.claim_presentation_index_recovery(&cid, &path)
    }

    /// Checks for retained, unissued metadata settlement evidence. Pending
    /// writes can block a claim without erasing the need for a later wake.
    pub(crate) fn has_unissued_presentation_index_recovery(
        &self,
        conversation_id: &str,
        path: &std::path::Path,
    ) -> bool {
        self.presentation_index_recovery_leader(conversation_id, path)
            .is_some()
    }

    fn presentation_index_recovery_leader(
        &self,
        conversation_id: &str,
        path: &std::path::Path,
    ) -> Option<u64> {
        self.static_presentation_writes
            .rows
            .iter()
            .find(|&(_, write)| {
                write.failure.is_some()
                    && write.row.conversation_id == conversation_id
                    && write.destination.path() == path
            })
            .filter(|&(attempt, write)| {
                !write.index_recovery_issued
                    && write.recovery_evidence.is_some()
                    && write
                        .failed_batch
                        .as_deref()
                        .and_then(|batch| batch.first())
                        == Some(attempt)
            })
            .map(|(&attempt, _)| attempt)
    }

    /// Identifies a newly failed synchronous write eligible for index recovery.
    pub(crate) fn synchronous_presentation_recovery_target(
        &self,
        attempt: u64,
    ) -> Option<(&str, &std::path::Path)> {
        let write = self.static_presentation_writes.rows.get(&attempt)?;
        if write.index_recovery_issued
            || write.failed_batch.as_deref() != Some(&[attempt])
            || self.presentation_write_pending(&write.row.conversation_id)
        {
            return None;
        }
        write.recovery_evidence.as_ref()?;
        Some((&write.row.conversation_id, write.destination.path()))
    }

    /// Captures at most one batch and one bounded copy of its rows. A refusal
    /// never changes existing fences or authorizes a fresh append.
    pub(crate) fn claim_presentation_index_recovery(
        &mut self,
        conversation_id: &str,
        path: &std::path::Path,
    ) -> Option<PresentationIndexRecoveryClaim> {
        // A later steering receipt may itself be waiting for this record.
        // Keep its reconstruction fence, but do not block the physical owner.
        if self.presentation_write_pending(conversation_id) {
            return None;
        }
        let leader = self.presentation_index_recovery_leader(conversation_id, path)?;
        let retained = &mut self.static_presentation_writes;
        let write = retained.rows.get(&leader)?;
        if let Some(owner) = retained.index_recovery_ticket.upgrade() {
            let leader = retained.rows.get_mut(&leader)?;
            if leader.index_recovery_waiter.strong_count() != 0 {
                return None;
            }
            let registration = Arc::new(());
            leader.index_recovery_waiter = Arc::downgrade(&registration);
            return Some(PresentationIndexRecoveryClaim::Busy(
                PresentationIndexRecoveryWait {
                    slot: owner.subscribe(),
                    _registration: registration,
                },
            ));
        }
        let attempts = write.failed_batch.clone()?;
        let evidence = write.recovery_evidence.clone()?;
        let entries = attempts
            .iter()
            .map(|attempt| {
                let member = retained.rows.get(attempt)?;
                (member
                    .failed_batch
                    .as_ref()
                    .is_some_and(|batch| Arc::ptr_eq(batch, &attempts))
                    && member.recovery_evidence.as_ref() == Some(&evidence)
                    && member.destination.path() == path
                    && member.row.conversation_id == conversation_id)
                    .then(|| member.row.clone())
            })
            .collect::<Option<Vec<_>>>()?;
        let ticket = Arc::new(tokio::sync::watch::channel(()).0);
        let work = PresentationIndexRecovery {
            ticket: ticket.clone(),
            store: write.store.clone(),
            path: path.to_path_buf(),
            attempts,
            evidence,
            entries,
        };
        let write = retained.rows.get_mut(&leader)?;
        write.index_recovery_issued = true;
        write.recovery_count += 1;
        write.next_recovery = Some(
            std::time::Instant::now()
                + std::time::Duration::from_millis(100 << write.recovery_count),
        );
        retained.index_recovery_ticket = Arc::downgrade(&ticket);
        Some(PresentationIndexRecoveryClaim::Ready(Box::new(work)))
    }

    /// Retires only the original batch after the worker has published metadata.
    /// Never clears the separate sticky screen flag or a peer/steering owner.
    pub(crate) fn adopt_presentation_index_recovery(
        &mut self,
        completion: PresentationIndexRecoveryCompletion,
    ) -> Option<(String, PathBuf)> {
        let retained = &mut self.static_presentation_writes;
        if !retained
            .index_recovery_ticket
            .ptr_eq(&Arc::downgrade(&completion.ticket))
        {
            return None;
        }
        let leader = retained.rows.get(completion.attempts.first()?)?;
        if !leader.index_recovery_issued
            || !completion.attempts.iter().all(|attempt| {
                retained.rows.get(attempt).is_some_and(|write| {
                    write
                        .failed_batch
                        .as_ref()
                        .is_some_and(|batch| Arc::ptr_eq(batch, &completion.attempts))
                        && write.recovery_evidence.as_ref() == Some(&completion.evidence)
                        && write.destination.path() == completion.path
                        && write.row.conversation_id == leader.row.conversation_id
                })
            })
        {
            return None;
        }
        let conversation_id = leader.row.conversation_id.clone();
        retained.settle(&completion.attempts, None);
        Some((conversation_id, completion.path))
    }

    /// A failed static row makes its original log incomplete even if the
    /// screen that accepted it no longer exists. Compare the resolved path,
    /// not the store's configurable retention or compaction settings.
    pub(crate) fn has_failed_static_presentation_at(&self, path: &std::path::Path) -> bool {
        self.static_presentation_writes
            .rows
            .values()
            .any(|write| write.failure.is_some() && write.destination.path() == path)
    }

    /// Includes retained writes independently of the pane's current binding.
    /// Match the destination root, not configurable retention or compaction policy.
    pub(crate) fn retained_presentation_conversations<'a>(
        &'a self,
        store: &'a AgentTranscriptStore,
    ) -> impl Iterator<Item = &'a str> {
        self.static_presentation_writes
            .rows
            .values()
            .filter(move |write| write.preview.is_none() && write.store.root() == store.root())
            .map(|write| write.row.conversation_id.as_str())
    }

    /// A retained failure fences precisely the screen incarnation that accepted
    /// it, independent of the store currently configured for that screen.
    pub(crate) fn has_failed_static_presentation_for_screen(
        &self,
        conversation_id: &str,
        screen_owner: u64,
    ) -> bool {
        self.static_presentation_writes.rows.values().any(|write| {
            write.failure.is_some()
                && write.screen_owner == screen_owner
                && write.row.conversation_id == conversation_id
        })
    }

    /// Reserves capacity before visible installation; no I/O or dispatch yet.
    pub(crate) fn reserve_static_presentation(
        &mut self,
        store: AgentTranscriptStore,
        screen_owner: u64,
        row: AgentPresentationEntry,
    ) -> Result<u64> {
        self.reserve_presentation(store, screen_owner, row, None)?
            .ok_or_else(|| {
                MezError::invalid_state(
                    "ordinary presentation persistence capacity exhausted before installation",
                )
            })
    }

    /// Reserves an unpublished row for one exact provisional preview group.
    pub(crate) fn reserve_preview_presentation(
        &mut self,
        store: AgentTranscriptStore,
        screen_owner: u64,
        row: AgentPresentationEntry,
        preview: &Arc<()>,
    ) -> Result<Option<u64>> {
        self.reserve_presentation(store, screen_owner, row, Some(Arc::downgrade(preview)))
    }

    fn reserve_presentation(
        &mut self,
        store: AgentTranscriptStore,
        screen_owner: u64,
        row: AgentPresentationEntry,
        preview: Option<Weak<()>>,
    ) -> Result<Option<u64>> {
        self.static_presentation_writes.reclaim_abandoned_previews();
        let encoded = store.presentation_record_charge(&row)?;
        let destination =
            store.claim_presentation_retention(&row.conversation_id, preview.clone())?;
        if encoded != 0 && self.has_failed_static_presentation_at(destination.path()) {
            return Ok(None);
        }
        let bytes = payload_bytes(&row)
            .max(encoded)
            .saturating_add(destination.path_capacity());
        let retained = &self.static_presentation_writes;
        let row_limit = MAX_ROWS;
        #[cfg(test)]
        let row_limit = retained.row_limit.unwrap_or(row_limit);
        if retained.rows.len() >= row_limit || bytes > MAX_PAYLOAD_BYTES - retained.bytes {
            return Ok(None);
        }
        let attempt = self.allocate_presentation_write_attempt()?;
        self.static_presentation_writes.bytes += bytes;
        self.static_presentation_writes.rows.insert(
            attempt,
            RetainedWrite {
                store,
                destination,
                screen_owner,
                row,
                bytes,
                failure: None,
                failed_batch: None,
                recovery_evidence: None,
                index_recovery_issued: false,
                recovery_count: 0,
                next_recovery: None,
                index_recovery_waiter: Weak::new(),
                preview,
            },
        );
        Ok(Some(attempt))
    }

    /// Releases an unpublished reservation when the corresponding install fails.
    pub(crate) fn cancel_static_presentation(&mut self, attempt: u64) {
        self.static_presentation_writes.settle(&[attempt], None);
    }

    /// Transfers an exact reservation once from preview lifetime to ordinary
    /// settlement lifetime. A restored snapshot cannot redispatch the row.
    pub(crate) fn publish_preview_presentation(
        &mut self,
        preview: &Arc<()>,
        attempt: u64,
    ) -> std::result::Result<(), PresentationAppendFailure> {
        let Some(write) = self.static_presentation_writes.rows.get_mut(&attempt) else {
            return Ok(());
        };
        if !write
            .preview
            .as_ref()
            .is_some_and(|owner| owner.ptr_eq(&Arc::downgrade(preview)))
        {
            return Ok(());
        }
        write.destination.promote_preview(preview)?;
        write.preview = None;
        self.publish_static_presentation(attempt)
    }

    /// Starts physical persistence only after the matching screen was installed.
    /// The runtime keeps the original until a positive completion is accepted.
    pub(crate) fn publish_static_presentation(
        &mut self,
        attempt: u64,
    ) -> std::result::Result<(), PresentationAppendFailure> {
        let write = &self.static_presentation_writes.rows[&attempt];
        if self.transcript_uses_adapter() {
            self.enqueue_presentation_write(
                write.store.clone(),
                write.destination.path().to_path_buf(),
                attempt,
                Some(write.screen_owner),
                write.row.clone(),
            );
            return Ok(());
        }
        let result = write
            .store
            .append_presentation_many_observed(std::slice::from_ref(&write.row));
        self.static_presentation_writes.settle(
            &[attempt],
            result
                .as_ref()
                .err()
                .map(|failure| StaticPresentationFailure {
                    stage: PresentationAppendFailureStage::from(failure),
                    evidence: failure.recovery_evidence(),
                }),
        );
        result.map(|_| ())
    }

    #[cfg(test)]
    pub(crate) fn limit_static_presentation_rows_for_tests(&mut self, limit: usize) {
        self.static_presentation_writes.row_limit = Some(limit);
    }

    #[cfg(test)]
    pub(crate) fn retains_in_flight_static_presentation_for_tests(
        &self,
        attempt: u64,
        row: &AgentPresentationEntry,
        path: &std::path::Path,
    ) -> bool {
        self.in_flight_presentation_writes
            .get(&attempt)
            .is_some_and(|owner| {
                owner.conversation_id == row.conversation_id
                    && owner.path == path
                    && owner.entries == 1
            })
            && self
                .static_presentation_writes
                .rows
                .get(&attempt)
                .is_some_and(|write| {
                    &write.row == row
                        && write.destination.path() == path
                        && write.failure.is_none()
                        && write.recovery_evidence.is_none()
                })
    }

    #[cfg(test)]
    pub(crate) fn failed_static_presentation_rows_for_tests(
        &self,
    ) -> impl Iterator<
        Item = (
            &AgentPresentationEntry,
            &std::path::Path,
            PresentationAppendFailureStage,
        ),
    > {
        self.static_presentation_writes
            .rows
            .values()
            .filter_map(|write| Some((&write.row, write.destination.path(), write.failure?)))
    }

    #[cfg(test)]
    pub(crate) fn failed_static_presentation_index_for_tests(
        &self,
        attempt: u64,
    ) -> Option<&mez_transcript_store::store::PendingPresentationIndex> {
        match self
            .static_presentation_writes
            .rows
            .get(&attempt)?
            .recovery_evidence
            .as_ref()?
        {
            PresentationRecoveryEvidence::Index(index) => Some(index),
            PresentationRecoveryEvidence::Recorded(_)
            | PresentationRecoveryEvidence::Unpublished(_) => None,
        }
    }

    #[cfg(test)]
    pub(crate) fn failed_static_presentation_batches_for_tests(
        &self,
    ) -> impl Iterator<Item = (u64, Option<&[u64]>)> {
        self.static_presentation_writes
            .rows
            .iter()
            .filter_map(|(&attempt, write)| {
                write
                    .failure
                    .map(|_| (attempt, write.failed_batch.as_deref()))
            })
    }
}

/// Accounts for owned buffers, including capacity of the retained vectors and
/// strings. Fixed row/owner metadata is separately bounded by MAX_ROWS.
fn payload_bytes(row: &AgentPresentationEntry) -> usize {
    let mut bytes = row
        .conversation_id
        .capacity()
        .saturating_add(row.pane_id.capacity());
    for text in [
        &row.turn_id,
        &row.ansi_text,
        &row.source_text,
        &row.source_content_type,
    ]
    .into_iter()
    .flatten()
    {
        bytes = bytes.saturating_add(text.capacity());
    }
    if let Some(entry) = &row.presentation {
        bytes = bytes.saturating_add(entry.id.capacity());
    }
    for lines in [&row.style_names, &row.display_lines, &row.copy_lines] {
        bytes = bytes.saturating_add(
            lines
                .capacity()
                .saturating_mul(std::mem::size_of::<String>()),
        );
        for line in lines {
            bytes = bytes.saturating_add(line.capacity());
        }
    }
    bytes
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn presentation_byte_capacity_is_released_only_by_exact_acknowledgment() {
        let store =
            AgentTranscriptStore::new(std::env::temp_dir().join("mez-presentation-byte-limit"));
        let conversation = "conversation";
        let path = store.presentation_path(conversation).unwrap();
        let row = AgentPresentationEntry {
            conversation_id: conversation.into(),
            sequence: 0,
            created_at_unix_seconds: 1,
            presentation: None,
            pane_id: "%1".into(),
            turn_id: None,
            terminal_width: 40,
            style_names: vec!["assistant".into()],
            display_lines: vec!["original".into()],
            copy_lines: Vec::new(),
            ansi_text: None,
            source_text: None,
            source_content_type: None,
        };
        let mut full = row.clone();
        // Charge the owned allocation, even when the visible text is short.
        let mut source =
            String::with_capacity(MAX_PAYLOAD_BYTES - payload_bytes(&full) - path.capacity());
        source.push_str("original");
        full.source_text = Some(source);
        let mut component = RuntimePersistenceComponent::default();
        component.enable_transcript_adapter();
        let attempt = component
            .reserve_static_presentation(store.clone(), 1, full)
            .unwrap();
        assert_eq!(
            component.static_presentation_writes.bytes,
            MAX_PAYLOAD_BYTES
        );
        component.publish_static_presentation(attempt).unwrap();
        assert_eq!(component.take_transcript_effects().len(), 1);

        assert!(
            component
                .reserve_static_presentation(store.clone(), 1, row.clone())
                .is_err()
        );
        assert_eq!(
            component.finish_presentation_write(conversation, &path, &[attempt], 2, None, None),
            None
        );
        assert!(
            component
                .reserve_static_presentation(store.clone(), 1, row.clone())
                .is_err()
        );
        assert_eq!(
            component.static_presentation_writes.bytes,
            MAX_PAYLOAD_BYTES
        );
        assert!(component.take_transcript_effects().is_empty());

        assert_eq!(
            component.finish_presentation_write(conversation, &path, &[attempt], 1, None, None),
            Some((true, Vec::new()))
        );
        assert_eq!(component.static_presentation_writes.bytes, 0);
        let survivor = component
            .reserve_static_presentation(store.clone(), 1, row.clone())
            .unwrap();
        assert!(survivor > attempt);
        component.publish_static_presentation(survivor).unwrap();
        assert_eq!(component.take_transcript_effects().len(), 1);
        let survivor_bytes = component.static_presentation_writes.bytes;
        assert!(survivor_bytes > 0);

        let cancelled = component
            .reserve_static_presentation(store, 1, row.clone())
            .unwrap();
        assert!(component.static_presentation_writes.bytes > survivor_bytes);
        component.cancel_static_presentation(cancelled);
        assert_eq!(component.static_presentation_writes.bytes, survivor_bytes);
        assert!(component.retains_in_flight_static_presentation_for_tests(survivor, &row, &path));
        assert!(
            !component
                .static_presentation_writes
                .retains_attempt(cancelled)
        );
        assert!(component.take_transcript_effects().is_empty());
        assert_eq!(
            component.finish_presentation_write(conversation, &path, &[cancelled], 1, None, None),
            None
        );
        assert_eq!(component.static_presentation_writes.bytes, survivor_bytes);
        assert_eq!(
            component.finish_presentation_write(conversation, &path, &[survivor], 1, None, None),
            Some((true, Vec::new()))
        );
        assert_eq!(component.static_presentation_writes.bytes, 0);
    }
}
