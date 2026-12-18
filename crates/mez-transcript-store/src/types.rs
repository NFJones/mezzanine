//! Transcript store data types.
//!
//! Presentation replay remains product-owned because validation depends on
//! terminal wrapping policy. The store handle owns configured filesystem state;
//! canonical transcript and session records live in `mez_agent::transcript`.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
#[cfg(any(test, feature = "test-support"))]
use std::sync::atomic::AtomicU8;
use std::sync::{Arc, Mutex, Weak};

pub(super) use crate::SavedSessionRetentionPolicy;
use serde::{Deserialize, Serialize};

/// Read-only health report for the saved-session discovery catalog.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SavedSessionCatalogStatus {
    /// Whether the SQLite database currently exists.
    pub database_exists: bool,
    /// Whether the durable schema-v1 migration marker exists.
    pub migration_complete: bool,
    /// Whether a previous database backup is retained.
    pub backup_exists: bool,
    /// Whether an interrupted rebuild temporary database exists.
    pub rebuild_temporary_exists: bool,
    /// SQLite schema version when the database could be read.
    pub schema_version: Option<i64>,
    /// Number of indexed saved conversations when readable.
    pub indexed_conversations: Option<u64>,
    /// Whether SQLite's bounded integrity check succeeded.
    pub integrity_ok: bool,
    /// Whether the migration/rebuild lock was immediately available.
    pub lock_available: bool,
    /// Number of indexed catalog queries observed by this process.
    pub indexed_queries: u64,
    /// Number of exact UUID repair attempts observed by this process.
    pub exact_repairs: u64,
    /// Number of full catalog rebuilds observed by this process.
    pub rebuilds: u64,
    /// Number of recovery-only full session-root scans observed by this process.
    pub full_scans: u64,
    /// Secret-safe actionable diagnostic for an unreadable catalog.
    pub diagnostic: Option<String>,
}

/// Durable user-assigned metadata for one agent conversation.
///
/// Names are independent of transcript-derived summaries so summary rebuilds
/// cannot discard them and named conversations can exist before their first
/// transcript entry is persisted.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NamedAgentSession {
    /// Durable conversation identity.
    pub conversation_id: String,
    /// User-assigned display name.
    pub name: String,
    /// Time at which the name was most recently assigned.
    pub named_at_unix_seconds: u64,
    /// Best known working directory when the name was assigned.
    pub directory: Option<String>,
    /// Whether this user-assigned name is ephemeral in the picker ranking.
    ///
    /// An ephemeral name is still a real name: it renders, resolves, matches
    /// lookups, and wins over a generated title exactly like a durable name.
    /// The flag only removes the row from the named-first partition of the
    /// saved-session picker. Records written before this field existed decode
    /// with the default, so every stored name stays durable and preferred.
    #[serde(default)]
    pub ephemeral: bool,
}

/// Bounded persisted mirror of one conversation's published agent objective.
///
/// The mirror is a display cache written only from the published objective so
/// archived and offline conversations can still resolve a policy-derived title.
/// The published discovery objective remains the source of truth, and a missing
/// mirror degrades to prompt-based rendering instead of failing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionObjectiveMirror {
    /// Durable conversation identity.
    pub conversation_id: String,
    /// Bounded single-line objective title.
    pub objective: String,
    /// Time at which the mirror was most recently refreshed.
    pub updated_at_unix_seconds: u64,
}

/// One write-path objective title mirror index read and its recovery outcome.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct SessionObjectiveMirrorWriteRead {
    /// Mirrors read from the index, empty when the index was unreadable.
    pub(super) records: BTreeMap<String, SessionObjectiveMirror>,
    /// Whether the unreadable index was quarantined and must be rewritten.
    pub(super) recovered: bool,
}

/// Bounded persisted mirror of one conversation's generated display title.
///
/// The mirror is stored in its own bounded sidecar rather than in the objective
/// mirror, so the objective mirror keeps its single-writer invariant of being
/// written only from the published objective. It is a display cache: a missing,
/// unreadable, or over-cap index degrades to the prompt-based rendering.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionTitleMirror {
    /// Durable conversation identity.
    pub conversation_id: String,
    /// Bounded single-line generated display title.
    pub title: String,
    /// Time at which the title was most recently refreshed.
    pub updated_at_unix_seconds: u64,
}

/// One write-path generated-title mirror index read and its recovery outcome.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct SessionTitleMirrorWriteRead {
    /// Mirrors read from the index, empty when the index was unreadable.
    pub(super) records: BTreeMap<String, SessionTitleMirror>,
    /// Whether the unreadable index was quarantined and must be rewritten.
    pub(super) recovered: bool,
}

/// One durable user-visible agent transcript presentation entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentPresentationEntry {
    /// Conversation identity.
    pub conversation_id: String,
    /// One-based presentation sequence number within the conversation.
    pub sequence: u64,
    /// Creation time as Unix seconds.
    pub created_at_unix_seconds: u64,
    /// Immutable semantic occurrence and entry boundary, separate from record
    /// creation/catalog time. Opaque legacy rows have no proven entry metadata.
    pub presentation: Option<mez_core::presentation::PresentationEntry>,
    /// Pane id that rendered the presentation entry.
    pub pane_id: String,
    /// Turn id associated with the rendered entry, if known.
    pub turn_id: Option<String>,
    /// Terminal width used when the entry was originally rendered.
    pub terminal_width: u16,
    /// One presentation style name per display line.
    pub style_names: Vec<String>,
    /// Lines injected into the pane buffer before ANSI styling.
    pub display_lines: Vec<String>,
    /// Copy-mode replacement lines for this presentation entry.
    pub copy_lines: Vec<String>,
    /// Exact ANSI terminal bytes encoded as UTF-8 text for replay, if captured.
    pub ansi_text: Option<String>,
    /// Original assistant payload used to reproduce this entry at another geometry.
    pub source_text: Option<String>,
    /// Media type that selects the assistant renderer for `source_text`.
    pub source_content_type: Option<String>,
}

/// Versioned durable summary and replay boundary for one compacted conversation.
///
/// The summary and sequence boundary are stored in one atomically replaced
/// sidecar so restart replay cannot observe one without the other.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentCompactionRange {
    /// First transcript row represented by this summary, inclusive.
    pub first_sequence: u64,
    /// Last transcript row represented by this summary, inclusive.
    pub through_sequence: u64,
    /// Model-authored replacement at the first row's original position.
    pub summary: String,
}

/// One versioned conversation-owned compaction projection.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentCompactionEpoch {
    /// Sidecar format version.
    pub version: u64,
    /// Conversation whose transcript prefix the summary replaces.
    pub conversation_id: String,
    /// Highest transcript sequence represented by the summary.
    pub through_sequence: u64,
    /// Complete model-visible summary block, including its explanatory framing.
    pub summary: String,
    /// Ordered selective replacements in a v2 epoch; absent for v1 prefixes.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ranges: Vec<AgentCompactionRange>,
    /// Structural summary occurrence/cost records in the v3 sidecar. Legacy
    /// epochs omit this until their explicit, atomically persisted import.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary_records: Option<super::compaction_records::CompactionSummaryRecords>,
}

/// One-shot notification scoped to the observed fork source conversation.
#[cfg(any(test, feature = "test-support"))]
type ForkLockContention = (String, std::sync::mpsc::Sender<()>);

/// Filesystem-backed transcript store.
#[derive(Debug, Clone)]
pub struct AgentTranscriptStore {
    /// In-process ownership shared only by clones of this store handle.
    pub(super) handle_identity: Arc<()>,
    /// Cold verification is scoped to this handle and the exact committed cut.
    pub(super) raw_frontiers: super::store::raw_frontier::Frontiers,
    /// Stores the root value for this data structure.
    ///
    /// The field is part of the structured state exchanged across this module
    /// boundary and should remain aligned with the owning type invariant.
    pub(super) root: PathBuf,
    /// Time-and-count policy applied to active saved conversations.
    pub(super) saved_session_retention: SavedSessionRetentionPolicy,
    /// Cleartext presentation bytes retained before compaction.
    pub(super) presentation_compaction_threshold: u64,
    /// Bounded decoded legacy prefix shared by clones of this store handle.
    pub(super) legacy_replay_cache: super::legacy_replay_cache::LegacyReplayCache,
    /// Bounded typed metadata, checked against fresh bytes before each reuse.
    pub(super) replay_header_cache: super::replay_epoch::ReplayHeaderCache,
    /// Bounded decoded typed tail, with fresh archive and index checks on reuse.
    pub(super) replay_tail_cache: super::replay_epoch::ReplayTailCache,
    /// Shared objective title mirror throttle and diagnostics for this handle.
    ///
    /// Store clones share this state so the unchanged-value throttle and its
    /// bounded diagnostics follow one logical store. It is deliberately not part
    /// of store equality: it holds only transient mirror index state.
    pub(super) session_objective_mirrors: Arc<Mutex<SessionObjectiveMirrorHandleState>>,
    /// Shared generated-title mirror throttle and diagnostics for this handle.
    ///
    /// This mirrors the objective mirror state shape, but it tracks the separate
    /// generated-title sidecar and additionally retains the bounded tombstones
    /// that keep a late settle from re-inserting a deleted conversation. Like the
    /// objective mirror it is deliberately not part of store equality.
    pub(super) session_title_mirrors: Arc<Mutex<SessionTitleMirrorHandleState>>,
    /// Maximum generated-title mirror entries retained before compaction.
    ///
    /// Production stores use `SESSION_TITLE_MIRRORS_MAX_ENTRIES`; focused tests
    /// lower it so bounded compaction is observable without thousands of writes.
    pub(super) session_title_mirror_max_entries: usize,
    /// One-shot failure injection immediately after legacy payload promotion.
    ///
    /// This is test-only because production failures come from the filesystem;
    /// focused storage tests use it to verify promotion rollback keeps legacy
    /// lifecycle operations safe when metadata persistence cannot proceed.
    #[cfg(any(test, feature = "test-support"))]
    pub(super) fail_metadata_write_after_promotion: Arc<AtomicBool>,
    #[cfg(any(test, feature = "test-support"))]
    pub(super) fail_legacy_promotion_permissions_after_rename: Arc<AtomicBool>,
    /// Test-only one-shot failure for recovery-journal cleanup after commit.
    #[cfg(any(test, feature = "test-support"))]
    pub(super) fail_archive_recovery_journal_removal: Arc<AtomicBool>,
    /// Test-only one-shot failure before compensating a newly created fork.
    #[cfg(any(test, feature = "test-support"))]
    pub(super) fail_fork_cleanup: Arc<AtomicBool>,
    /// One-shot deterministic handshake after recovery reads a journal, before locking.
    #[cfg(any(test, feature = "test-support"))]
    pub(super) archive_recovery_read_barrier: Arc<Mutex<Option<ArchiveRecoveryReadBarrier>>>,
    /// One actual intervening writer row after adoption, before restart diagnostics.
    #[cfg(any(test, feature = "test-support"))]
    pub(super) restart_intervening_append: Arc<Mutex<Option<mez_agent::TranscriptEntry>>>,
    /// Enables a competing nonblocking writer probe at restart replay adoption.
    #[cfg(any(test, feature = "test-support"))]
    pub(super) check_restart_replay_lease: Arc<AtomicBool>,
    /// One-shot observation of actual fork lock contention for this store's clones.
    #[cfg(any(test, feature = "test-support"))]
    pub(super) fork_lock_contention: Arc<Mutex<Option<ForkLockContention>>>,
    /// One-shot fixture handshake immediately before presentation ownership acquisition.
    #[cfg(any(test, feature = "test-support"))]
    pub(super) presentation_lock_barrier: Arc<Mutex<Option<ArchiveRecoveryReadBarrier>>>,
    /// One-shot receipt enumeration handshake shared only by this store's clones.
    #[cfg(any(test, feature = "test-support"))]
    pub(super) receipt_enumeration_barrier:
        Arc<Mutex<Option<super::receipts::ReceiptEnumerationBarrier>>>,
    /// One-shot pause between raw reconciliation and matched-row durability repair.
    #[cfg(test)]
    pub(super) matched_raw_repair_barrier: Arc<Mutex<Option<ArchiveRecoveryReadBarrier>>>,
    /// One-shot pause before the final receipt overlap scan.
    #[cfg(test)]
    pub(super) receipt_settlement_scan_barrier: Arc<Mutex<Option<ArchiveRecoveryReadBarrier>>>,
    /// One-shot pause immediately after creating the receipt directory.
    #[cfg(test)]
    pub(super) receipt_directory_creation_barrier: Arc<Mutex<Option<ArchiveRecoveryReadBarrier>>>,
    /// One-shot pause after syncing a staged ordinary receipt, before publication.
    #[cfg(test)]
    pub(super) receipt_publication_barrier: Arc<Mutex<Option<ArchiveRecoveryReadBarrier>>>,
    /// One-shot pause after validating raw history, before extending it.
    #[cfg(test)]
    pub(super) raw_extension_barrier: Arc<Mutex<Option<ArchiveRecoveryReadBarrier>>>,
    /// One-shot pause with the catalog writer lock held, before opening SQLite.
    #[cfg(test)]
    pub(super) catalog_upsert_barrier: Arc<Mutex<Option<ArchiveRecoveryReadBarrier>>>,
    /// One-shot pause after legacy raw rename, before repairing its mode.
    #[cfg(test)]
    pub(super) legacy_promotion_barrier: Arc<Mutex<Option<ArchiveRecoveryReadBarrier>>>,
    /// One-shot pause after staging row origins, before publishing their name.
    #[cfg(test)]
    pub(super) row_origins_publication_barrier: Arc<Mutex<Option<ArchiveRecoveryReadBarrier>>>,
    /// One-shot pause after staging cleanup, before exclusive creation.
    #[cfg(test)]
    pub(super) row_origins_creation_barrier: Arc<Mutex<Option<ArchiveRecoveryReadBarrier>>>,
    /// Test-only one-shot failure immediately before replacing session metadata.
    #[cfg(any(test, feature = "test-support"))]
    pub(super) fail_agent_session_metadata_write: Arc<AtomicBool>,
    /// One-shot active binding publication/recovery phase fault.
    #[cfg(any(test, feature = "test-support"))]
    pub(super) active_metadata_fault: Arc<AtomicU8>,
    #[cfg(any(test, feature = "test-support"))]
    pub(super) fail_compaction_epoch_write: Arc<AtomicBool>,
    /// Per-store actor-worker fault at an actual replay publication phase.
    #[cfg(any(test, feature = "test-support"))]
    pub(super) replay_epoch_fault: Arc<Mutex<Option<(super::replay_epoch::Phase, u8, bool)>>>,
    /// One-shot failure at the first-epoch rename boundary.
    #[cfg(any(test, feature = "test-support"))]
    pub(super) fail_compaction_epoch_before_rename: Arc<AtomicBool>,
    /// One-shot interruption after the epoch directory sync and before its metadata marker.
    #[cfg(any(test, feature = "test-support"))]
    pub(super) fail_compaction_epoch_before_marker: Arc<AtomicBool>,
    /// One-shot failure before any transcript row is appended.
    #[cfg(any(test, feature = "test-support"))]
    pub(super) fail_next_transcript_append: Arc<AtomicBool>,
    /// One-shot actual native canonical receipt publication boundary fault.
    #[cfg(any(test, feature = "test-support"))]
    pub(super) custody_receipt_publication_fault: Arc<AtomicU8>,
    /// Number of consecutive precommit batch faults for worker recovery tests.
    #[cfg(any(test, feature = "test-support"))]
    pub(super) fail_transcript_append_attempts: Arc<AtomicU8>,
    /// One-shot failure after the first row of a transcript batch commits.
    #[cfg(any(test, feature = "test-support"))]
    pub(super) fail_transcript_append_after_first: Arc<AtomicBool>,
    /// One-shot failure after a row is written but before its file sync.
    #[cfg(any(test, feature = "test-support"))]
    pub(super) fail_transcript_append_before_sync: Arc<AtomicBool>,
    /// Fixed at store installation, before ordinary presentation admission.
    pub(super) recorded_presentation: bool,
    pub(super) presentation_root: Option<[u8; 16]>,
    /// Only set on a private physical writer clone, never a reusable handle.
    pub(super) presentation_attempt: Option<super::store::PresentationAttempt>,
    /// One-shot short presentation batch write in an owned test store.
    #[cfg(any(test, feature = "test-support"))]
    pub(super) tear_next_presentation_batch: Arc<AtomicBool>,
    /// One-shot interruption after syncing only the first complete batch row.
    #[cfg(test)]
    pub(super) stop_presentation_batch_after_first_row: Arc<AtomicBool>,
    /// One-shot worker unwind after a successful presentation batch append.
    #[cfg(any(test, feature = "test-support"))]
    pub(super) panic_after_presentation_append: Arc<AtomicBool>,
    /// One-shot failure after a row sync but before summary metadata.
    #[cfg(any(test, feature = "test-support"))]
    pub(super) fail_transcript_append_before_summary: Arc<AtomicBool>,
    /// One-shot failure after summary metadata but before catalog publication.
    #[cfg(any(test, feature = "test-support"))]
    pub(super) fail_transcript_append_before_catalog: Arc<AtomicBool>,
    /// Test-only one-shot failure after a child contract sidecar commits.
    #[cfg(any(test, feature = "test-support"))]
    pub(super) fail_subagent_contract_catalog_upsert: Arc<AtomicBool>,
    /// Test-only countdown that fails the second subsequent objective read.
    #[cfg(any(test, feature = "test-support"))]
    pub(super) fail_user_objective_read_countdown: Arc<AtomicU8>,
}

impl PartialEq for AgentTranscriptStore {
    fn eq(&self, other: &Self) -> bool {
        self.root == other.root
            && self.saved_session_retention == other.saved_session_retention
            && self.recorded_presentation == other.recorded_presentation
            && self.presentation_root == other.presentation_root
            && self.presentation_compaction_threshold == other.presentation_compaction_threshold
    }
}

impl Eq for AgentTranscriptStore {}

/// Focused test handshake for recovery waiting behind live fork publication.
#[cfg(any(test, feature = "test-support"))]
#[derive(Debug)]
pub(super) struct ArchiveRecoveryReadBarrier {
    /// Announces that recovery captured a pre-lock journal snapshot.
    pub(super) observed: std::sync::mpsc::Sender<()>,
    /// Allows recovery to continue after the test completes live publication.
    pub(super) resume: std::sync::mpsc::Receiver<()>,
}

/// Transient mirror throttle and bounded diagnostics for one store handle.
///
/// The last persisted `(conversation_id, objective)` pair lets an unchanged
/// refresh skip reading the bounded index, and the counters make mirror index
/// reads, writes, and recoveries observable without exposing mirror content.
#[derive(Debug, Default)]
pub(super) struct SessionObjectiveMirrorHandleState {
    /// Last `(conversation_id, bounded objective)` this handle persisted.
    pub(super) last_mirrored: Option<(String, String)>,
    /// Bounded weak registrations for pending/physical optional jobs. Deletion
    /// revokes these under the index write lock; no tombstones or I/O live here.
    pub(super) registrations: Vec<(String, Weak<AtomicBool>)>,
    /// Count of mirror index reads performed by this handle.
    pub(super) index_reads: u64,
    /// Count of mirror index writes performed by this handle.
    pub(super) index_writes: u64,
    /// Count of unreadable mirror indices quarantined and rebuilt.
    pub(super) recoveries: u64,
    /// Bounded reason recorded for the most recent quarantine.
    pub(super) last_recovery_reason: Option<String>,
}

/// Bounded diagnostics for one handle's persisted objective title mirror index.
///
/// The report carries counts and one bounded reason only: it never contains
/// mirror content or conversation identifiers. The counters are per-process,
/// while `quarantined_index` reports the durable artifact an operator can find.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct SessionObjectiveMirrorStatus {
    /// Mirror index reads performed by this store handle.
    pub index_reads: u64,
    /// Mirror index writes performed by this store handle.
    pub index_writes: u64,
    /// Unreadable mirror indices quarantined and rebuilt by this handle.
    pub recoveries: u64,
    /// Bounded reason recorded for the most recent quarantine.
    pub last_recovery_reason: Option<String>,
    /// Whether one quarantined unreadable index file is retained on disk.
    pub quarantined_index: bool,
}

/// Transient mirror throttle, delete tombstones, and diagnostics for one store handle.
///
/// The last persisted `(conversation_id, title)` pair lets an unchanged refresh
/// skip reading the bounded index, `deleted_conversations` keeps a late settle
/// from re-inserting a conversation that was deleted, and the counters make index
/// reads, writes, and recoveries observable without exposing mirror content.
#[derive(Debug, Default)]
pub(super) struct SessionTitleMirrorHandleState {
    /// Last `(conversation_id, bounded title)` this handle persisted.
    pub(super) last_mirrored: Option<(String, String)>,
    /// Count of title index reads performed by this handle.
    pub(super) index_reads: u64,
    /// Count of title index writes performed by this handle.
    pub(super) index_writes: u64,
    /// Count of unreadable title indices quarantined and rebuilt.
    pub(super) recoveries: u64,
    /// Bounded reason recorded for the most recent quarantine.
    pub(super) last_recovery_reason: Option<String>,
    /// Conversations deleted through this handle, newest last and bounded.
    ///
    /// A worker that started before a conversation was deleted can still settle
    /// afterwards. Remembering the deletion keeps that late settle from writing a
    /// title row for a conversation that no longer exists.
    pub(super) deleted_conversations: Vec<String>,
}

/// Bounded diagnostics for one handle's persisted generated-title mirror index.
///
/// The report carries counts and one bounded reason only: it never contains
/// mirror content or conversation identifiers. The counters are per-process,
/// while `quarantined_index` reports the durable artifact an operator can find.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct SessionTitleMirrorStatus {
    /// Title index reads performed by this store handle.
    pub index_reads: u64,
    /// Title index writes performed by this store handle.
    pub index_writes: u64,
    /// Unreadable title indices quarantined and rebuilt by this handle.
    pub recoveries: u64,
    /// Bounded reason recorded for the most recent quarantine.
    pub last_recovery_reason: Option<String>,
    /// Whether one quarantined unreadable index file is retained on disk.
    pub quarantined_index: bool,
}

/// Bounded answer to whether one conversation still needs a generated title.
///
/// The probe reports only the two stored reasons a request is pointless. A failed
/// probe is an error instead, so a read failure can never be mistaken for a manual
/// name.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SessionTitleGenerationProbe {
    /// Whether a durable user-assigned name already wins over any title.
    pub has_manual_name: bool,
    /// Whether a generated title is already stored for this conversation.
    pub has_stored_generated_title: bool,
}
