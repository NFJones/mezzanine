//! Bounded custody of ordinary static rows from pre-install reservation through
//! exact worker settlement. A failed assignment is evidence only; this owner
//! never redispatches a row, including one for which no write was reported.

use std::collections::BTreeMap;
use std::path::PathBuf;

use mez_transcript_store::store::PresentationAppendFailure;

use super::RuntimePersistenceComponent;
use crate::error::{MezError, Result};
use crate::runtime::PresentationAppendFailureStage;
use crate::storage::transcript::{AgentPresentationEntry, AgentTranscriptStore};

const MAX_ROWS: usize = 1024;
const MAX_PAYLOAD_BYTES: usize = 32 * 1024 * 1024;

#[derive(Debug)]
struct RetainedWrite {
    store: AgentTranscriptStore,
    path: PathBuf,
    screen_owner: u64,
    row: AgentPresentationEntry,
    bytes: usize,
    failure: Option<PresentationAppendFailureStage>,
}

#[derive(Debug, Default)]
pub(super) struct StaticPresentationWrites {
    rows: BTreeMap<u64, RetainedWrite>,
    bytes: usize,
    #[cfg(test)]
    row_limit: Option<usize>,
}

impl StaticPresentationWrites {
    pub(super) fn settle(&mut self, attempt: u64, failure: Option<PresentationAppendFailureStage>) {
        if let Some(stage) = failure {
            if let Some(write) = self.rows.get_mut(&attempt) {
                write.failure = Some(stage);
            }
        } else if let Some(write) = self.rows.remove(&attempt) {
            self.bytes -= write.bytes;
        }
    }
}

impl RuntimePersistenceComponent {
    /// A failed static row makes its original log incomplete even if the
    /// screen that accepted it no longer exists. Compare the resolved path,
    /// not the store's configurable retention or compaction settings.
    pub(crate) fn has_failed_static_presentation_at(&self, path: &std::path::Path) -> bool {
        self.static_presentation_writes
            .rows
            .values()
            .any(|write| write.failure.is_some() && write.path == path)
    }

    /// Reserves capacity before visible installation; no I/O or dispatch yet.
    pub(crate) fn reserve_static_presentation(
        &mut self,
        store: AgentTranscriptStore,
        screen_owner: u64,
        row: AgentPresentationEntry,
    ) -> Result<u64> {
        let path = store.presentation_path(&row.conversation_id)?;
        let bytes = payload_bytes(&row).saturating_add(path.capacity());
        let retained = &self.static_presentation_writes;
        let row_limit = MAX_ROWS;
        #[cfg(test)]
        let row_limit = retained.row_limit.unwrap_or(row_limit);
        if retained.rows.len() >= row_limit || bytes > MAX_PAYLOAD_BYTES - retained.bytes {
            return Err(MezError::invalid_state(
                "ordinary presentation persistence capacity exhausted before installation",
            ));
        }
        let attempt = self.allocate_presentation_write_attempt()?;
        self.static_presentation_writes.bytes += bytes;
        self.static_presentation_writes.rows.insert(
            attempt,
            RetainedWrite {
                store,
                path,
                screen_owner,
                row,
                bytes,
                failure: None,
            },
        );
        Ok(attempt)
    }

    /// Releases an unpublished reservation when the corresponding install fails.
    pub(crate) fn cancel_static_presentation(&mut self, attempt: u64) {
        self.static_presentation_writes.settle(attempt, None);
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
                write.path.clone(),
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
            attempt,
            result
                .as_ref()
                .err()
                .map(PresentationAppendFailureStage::from),
        );
        result.map(|_| ())
    }

    #[cfg(test)]
    pub(crate) fn limit_static_presentation_rows_for_tests(&mut self, limit: usize) {
        self.static_presentation_writes.row_limit = Some(limit);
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
            .filter_map(|write| Some((&write.row, write.path.as_path(), write.failure?)))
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
