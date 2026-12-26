//! Private conversation transcript, prompt-history, and receipt storage.
//!
//! The store owns the on-disk conversation repository: append-only transcript
//! rows, the shared prompt-history database, the rebuildable discovery catalog,
//! archives, replay-epoch manifests and exact append receipts. Callers select
//! the authorized root, schedule persistence, and adopt acknowledged writes;
//! this crate never selects a root, starts a process, or renders live state.

mod active_metadata;
pub mod activity;
mod append_accounting;
mod append_batch;
pub mod archive;
pub mod catalog;
pub mod compaction_handoff;
pub mod compaction_records;
pub mod custody;
pub mod encoding;
mod error;
pub mod fallback;
mod history;
mod identity;
mod initial_accounting;
mod legacy_replay_cache;
mod permissions;
#[cfg(any(test, feature = "test-support"))]
mod prefix_projection;
#[cfg(any(test, feature = "test-support"))]
mod prefix_publication;
mod prefix_seal;
mod project_root;
pub mod receipts;
pub mod replay_epoch;
pub mod replay_position;
pub mod row_origins;
mod stable;
pub mod steering;
pub mod store;
mod transcript_row;
pub mod types;
mod values;
mod wrap;

#[cfg(test)]
mod tests;

pub use active_metadata::{NativeMetadataOrigin, NativeRegistrationGuard};
pub use append_accounting::TranscriptAppendAccounting;
pub use append_batch::TranscriptAppendBatch;
#[cfg(any(test, feature = "test-support"))]
pub use compaction_records::{CompactionSummary, prefix_summary_block};
pub use compaction_records::{
    CompactionSummaryRecords, compaction_epochs_match, selective_summary_block,
};
pub use error::{
    OrdinaryAppendFailureStage, Result, TranscriptStoreError, TranscriptStoreErrorKind,
};
pub use history::{
    DEFAULT_AGENT_PROMPT_HISTORY_LIMIT, HistoryScope, LEGACY_AGENT_HISTORY_FILE_NAME,
    LEGACY_COMMAND_HISTORY_FILE_NAME, append, database_path,
    decode_structured_prompt_history_entry, encode_structured_prompt_history_entry,
    export_tsv_read_only, read,
};
pub use identity::canonical_transcript_entry_identity;
pub use initial_accounting::InitialTranscriptRowAccounting;
pub use permissions::{set_private_dir_permissions, set_private_file_permissions};
#[cfg(any(test, feature = "test-support"))]
pub use prefix_projection::{project_compaction_prefix, validate_compaction_prefix_source};
pub use prefix_seal::{TranscriptPrefixExpectation, TranscriptPrefixSeal};
pub use project_root::saved_session_project_root;
pub use receipts::CustodyAppendReceipt;
pub use replay_position::ConversationReplaySnapshot;
pub use row_origins::{TranscriptRowOrigins, TranscriptRowRecords};
pub use stable::{StableRecordCapture, TranscriptStableSnapshot};
pub use store::{
    AgentModelProfileSelection, BudgetBindingLease, ConversationTranscriptRead,
    DEFAULT_SAVED_AGENT_SESSION_LIMIT, DEFAULT_SAVED_AGENT_SESSION_RETENTION_DAYS, ForkPublication,
    SubagentForkTargetLease,
};
pub use transcript_row::{decode_transcript_entry, encode_transcript_entry};
pub use types::{
    AgentCompactionEpoch, AgentCompactionRange, AgentPresentationEntry, AgentTranscriptStore,
};
pub use values::{
    SavedAgentSession, SavedSessionCursor, SavedSessionLifecycleFilter, SavedSessionPage,
    SavedSessionPageAnchor, SavedSessionQuery, SavedSessionRetentionFailure,
    SavedSessionRetentionPolicy, SavedSessionRetentionReport,
};
pub use wrap::{
    LEGACY_AGENT_ROW_WRAP_COLUMN_CAP, agent_log_wrap_width, wrap_agent_log_lines,
    wrap_agent_log_text,
};

/// Content type of a persisted peer-message presentation source. Its JSON
/// preserves the peer label and payload for replay separately from transcript
/// history. Ordinary index settlement leaves peer publication to its owner.
pub const PEER_PRESENTATION_CONTENT_TYPE: &str =
    "application/vnd.mezzanine.agent-presentation.peer-message+json; charset=utf-8";

#[cfg(any(test, feature = "test-support"))]
pub use encoding::{transcript_decode_count, transcript_decode_work};
#[cfg(any(test, feature = "test-support"))]
pub use receipts::custody::CustodyReceiptPublicationFault;

/// Result of one conflict-fenced transcript-entry content update.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CompareAndSwapTranscriptEntryResult {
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

impl mez_agent::TranscriptPersistence for AgentTranscriptStore {
    type Error = TranscriptStoreError;

    fn next_sequence(&self, conversation_id: &str) -> Result<Option<u64>> {
        match AgentTranscriptStore::next_sequence(self, conversation_id) {
            Ok(sequence) => Ok(Some(sequence)),
            Err(error) if error.kind() == TranscriptStoreErrorKind::NotFound => Ok(None),
            Err(error) => Err(error),
        }
    }

    fn append(&self, entry: &mez_agent::transcript::TranscriptEntry) -> Result<()> {
        AgentTranscriptStore::append(self, entry)
    }
}
