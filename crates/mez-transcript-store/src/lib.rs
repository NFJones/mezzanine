//! Private conversation transcript, prompt-history, and receipt storage.
//!
//! The store owns the on-disk conversation repository: append-only transcript
//! rows, the shared prompt-history database, the rebuildable discovery catalog,
//! archives, replay-epoch manifests and exact append receipts. Callers select
//! the authorized root, schedule persistence, and adopt acknowledged writes;
//! this crate never selects a root, starts a process, or renders live state.

pub mod activity;

mod error;
pub mod fallback;
mod history;
mod identity;
mod permissions;
mod project_root;
mod stable;
pub mod steering;
mod transcript_row;
mod values;
mod wrap;

pub use error::{Result, TranscriptStoreError, TranscriptStoreErrorKind};
pub use history::{
    DEFAULT_AGENT_PROMPT_HISTORY_LIMIT, HistoryScope, LEGACY_AGENT_HISTORY_FILE_NAME,
    LEGACY_COMMAND_HISTORY_FILE_NAME, append, database_path,
    decode_structured_prompt_history_entry, encode_structured_prompt_history_entry,
    export_tsv_read_only, read,
};
pub use identity::canonical_transcript_entry_identity;
pub use permissions::{set_private_dir_permissions, set_private_file_permissions};
pub use project_root::saved_session_project_root;
pub use stable::{StableRecordCapture, TranscriptStableSnapshot};
pub use transcript_row::{decode_transcript_entry, encode_transcript_entry};
pub use values::{
    SavedAgentSession, SavedSessionCursor, SavedSessionLifecycleFilter, SavedSessionPage,
    SavedSessionPageAnchor, SavedSessionQuery, SavedSessionRetentionFailure,
    SavedSessionRetentionPolicy, SavedSessionRetentionReport,
};
pub use wrap::{
    DEFAULT_AGENT_WRAP_COLUMN_CAP, agent_log_wrap_width, wrap_agent_log_lines, wrap_agent_log_text,
};
