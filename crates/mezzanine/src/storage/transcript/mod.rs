//! Durable agent conversation sessions.
//!
//! Each agent session is stored in a private directory under the configured
//! session root. The directory contains an append-only transcript, while the
//! session root contains one bounded SQLite prompt-history database shared by
//! agent and primary command prompts; its legacy TSV files are imported once and
//! then left untouched. A rebuildable SQLite catalog indexes saved-session
//! discovery metadata without moving transcript or presentation payloads out
//! of their inspectable per-session files.

/// Exposes the catalog module boundary.
///
/// The catalog owns only rebuildable discovery metadata; transcript and
/// presentation payloads remain filesystem-backed and authoritative.
mod catalog;

/// Crash-safe tar+zstd lifecycle storage for saved conversations.
mod archive;

/// Isolated, cross-process serialized active bindings and checked legacy import.
mod active_metadata;
pub(crate) use active_metadata::NativeMetadataOrigin;
pub(crate) use store::BudgetBindingLease;

/// Versioned identity-bearing presentation source, owned by the repository.
pub(crate) use mez_transcript_store::activity;
/// Exact settled steering occurrences, owned by the repository.
pub(crate) use mez_transcript_store::steering;

/// Immutable transcript-only fallback evidence in the existing presentation log.
pub(crate) use mez_transcript_store::fallback;

mod append_accounting;
/// Immutable transcript rows and optional initial fork authority.
mod append_batch;
pub(crate) use append_accounting::TranscriptAppendAccounting;
/// Receipt-owned inherited raw identity/cost publication, separate from epochs.
mod initial_accounting;
pub(crate) use initial_accounting::InitialTranscriptRowAccounting;
/// Source-proven terminal handoffs for accepted turn-local model summaries.
pub(crate) mod compaction_handoff;
/// Versioned summary occurrence records and qualified legacy epoch imports.
mod compaction_records;
#[cfg(test)]
pub(crate) use compaction_records::{CompactionSummary, prefix_summary_block};
pub(crate) use compaction_records::{
    CompactionSummaryRecords, compaction_epochs_match, selective_summary_block,
};
/// Exposes the encoding module boundary.
///
/// The nested module keeps its implementation details isolated while this
/// declaration makes the boundary available to the crate.
mod encoding;
#[cfg(test)]
pub(crate) use encoding::transcript_decode_count;
pub(crate) use mez_transcript_store::canonical_transcript_entry_identity;
/// Exposes the fs module boundary.
///
/// The nested module keeps its implementation details isolated while this
/// declaration makes the boundary available to the crate.
mod fs;
/// Exposes the history module boundary.
///
/// Both prompt histories share one SQLite database; the legacy TSV files are
/// imported once and then left untouched.
mod history;
#[cfg(test)]
mod prefix_projection;
/// Atomic manual-prefix publication against frozen epoch and physical rows.
#[cfg(test)]
mod prefix_publication;
mod prefix_seal;
#[cfg(test)]
pub(crate) use prefix_projection::{project_compaction_prefix, validate_compaction_prefix_source};
pub(crate) use prefix_seal::{TranscriptPrefixExpectation, TranscriptPrefixSeal};
pub(crate) mod custody;
/// Durable, exact-batch acceptance receipts for uncertain transcript writes.
mod receipts;
pub(crate) use append_batch::TranscriptAppendBatch;
pub(crate) use receipts::CustodyAppendReceipt;
#[cfg(test)]
pub(crate) use receipts::custody::CustodyReceiptPublicationFault;
#[allow(
    dead_code,
    reason = "single-head publication is qualified before the active aec1b788 loader and actor cutover phase"
)]
pub(crate) mod replay_epoch;
/// Leased, validated sequence frontiers and raw replay counts.
mod replay_position;
pub(crate) use mez_transcript_store::TranscriptStableSnapshot;
/// Original legacy row placement, retained as conversation state across copies.
mod row_origins;
pub(crate) use replay_position::ConversationReplaySnapshot;
pub(crate) use row_origins::{TranscriptRowOrigins, TranscriptRowRecords};
/// Exposes the store module boundary.
///
/// The nested module keeps its implementation details isolated while this
/// declaration makes the boundary available to the crate.
mod store;
/// Exposes the types module boundary.
///
/// The nested module keeps its implementation details isolated while this
/// declaration makes the boundary available to the crate.
mod types;

/// Result of one conflict-fenced transcript-entry content update.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum CompareAndSwapTranscriptEntryResult {
    /// The exact entry revision matched and only its content was replaced.
    Updated(mez_agent::transcript::TranscriptEntry),
    /// The sequence still exists but the entry changed since inspection.
    Stale {
        /// Current full-entry revision for bounded conflict diagnostics.
        current_revision: String,
    },
    /// No entry currently has the requested sequence.
    Deleted,
    /// The sequence belongs to a different pane than the edit target.
    WrongPane,
}

#[cfg(test)]
pub use mez_transcript_store::SavedSessionRetentionFailure;
pub use mez_transcript_store::{
    SavedAgentSession, SavedSessionCursor, SavedSessionLifecycleFilter, SavedSessionPageAnchor,
    SavedSessionQuery, SavedSessionRetentionPolicy, SavedSessionRetentionReport,
};
pub(crate) use types::{AgentCompactionEpoch, AgentCompactionRange};
pub use types::{AgentPresentationEntry, AgentTranscriptStore};
/// Exposes the tests module boundary.
///
/// The nested module keeps its implementation details isolated while this
/// declaration makes the boundary available to the crate.
#[cfg(test)]
mod tests;

pub(crate) use store::AgentModelProfileSelection;
pub(crate) use store::ConversationTranscriptRead;
pub(crate) use store::ForkPublication;
pub(crate) use store::saved_session_project_root;
pub use store::{DEFAULT_SAVED_AGENT_SESSION_LIMIT, DEFAULT_SAVED_AGENT_SESSION_RETENTION_DAYS};

impl mez_agent::TranscriptPersistence for AgentTranscriptStore {
    type Error = crate::error::MezError;

    fn next_sequence(&self, conversation_id: &str) -> Result<Option<u64>, Self::Error> {
        match AgentTranscriptStore::next_sequence(self, conversation_id) {
            Ok(sequence) => Ok(Some(sequence)),
            Err(error) if error.kind() == crate::error::MezErrorKind::NotFound => Ok(None),
            Err(error) => Err(error),
        }
    }

    fn append(&self, entry: &mez_agent::transcript::TranscriptEntry) -> Result<(), Self::Error> {
        AgentTranscriptStore::append(self, entry)
    }
}
