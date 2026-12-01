//! Durable agent conversation sessions and their product adapters.
//!
//! Each agent session is stored in a private directory under the configured
//! session root. The repository that owns the on-disk rows, discovery catalog,
//! archives, replay-epoch manifests and exact append receipts now lives in
//! `mez-transcript-store`; this module keeps the product call surface so root
//! selection, persistence scheduling, actor adoption and presentation
//! reconstruction stay with Mezzanine.

#[cfg(test)]
pub(crate) use mez_transcript_store::{CustodyReceiptPublicationFault, transcript_decode_count};
pub(crate) use mez_transcript_store::{
    activity, compaction_handoff, custody, fallback, replay_epoch, steering,
};

#[cfg(test)]
pub use mez_transcript_store::SavedSessionRetentionFailure;
pub(crate) use mez_transcript_store::{
    AgentCompactionEpoch, AgentCompactionRange, AgentModelProfileSelection, BudgetBindingLease,
    CompareAndSwapTranscriptEntryResult, ConversationReplaySnapshot, ConversationTranscriptRead,
    CustodyAppendReceipt, DEFAULT_SAVED_AGENT_SESSION_LIMIT,
    DEFAULT_SAVED_AGENT_SESSION_RETENTION_DAYS, ForkPublication, InitialTranscriptRowAccounting,
    NativeMetadataOrigin, TranscriptAppendBatch, TranscriptPrefixExpectation, TranscriptPrefixSeal,
    TranscriptRowOrigins, TranscriptRowRecords, TranscriptStableSnapshot,
    canonical_transcript_entry_identity, saved_session_project_root,
};
pub use mez_transcript_store::{
    AgentPresentationEntry, AgentTranscriptStore, SavedAgentSession, SavedSessionCursor,
    SavedSessionLifecycleFilter, SavedSessionPageAnchor, SavedSessionQuery,
    SavedSessionRetentionPolicy, SavedSessionRetentionReport,
};
